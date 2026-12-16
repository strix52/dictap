//! What a finished dictation leaves behind, and how it is made durable.
//!
//! `decide_commit` is the only place that turns a provider outcome plus the capture's terminal
//! state into a status, a stored model/error and an audio rule. `persist_dictation` applies
//! that decision to the database and the WAV in a crash-safe order, and `recover` checks
//! whatever a crash left between those steps. File operations go through `AudioFs` so tests
//! can fail them one at a time against a real temporary SQLite database.

use crate::capture::{AudioState, CaptureReport};
use crate::event::SessionId;
use crate::outcome::{Failure, TranscriptOutcome};
use crate::store::{self, NewRow, Store};
use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Whether the result may be delivered (pasted) or is history-only.
#[derive(Clone, Debug, PartialEq)]
pub enum FinishDisposition {
    Deliver,
    /// Cancel, timeout, lock, sleep or quit: never auto-paste, always keep audio.
    SaveOnly(Failure),
}

#[derive(Debug, PartialEq)]
pub struct CommitDecision {
    pub status: &'static str,
    pub text: String,
    pub model: Option<&'static str>,
    pub error: Option<String>,
    /// Move the WAV to the kept folder (otherwise it may be deleted once the row is stored).
    pub keep_audio: bool,
    /// Paste with the "may be cut off" warning.
    pub incomplete_paste: bool,
    pub may_deliver: bool,
    /// A recognized, clean silence: no row, the recording is deleted.
    pub nothing_heard: bool,
}

fn capture_note(c: &CaptureReport) -> Option<String> {
    if let Some(p) = &c.problem {
        return Some(p.clone());
    }
    if c.dropped_chunks > 0 {
        return Some(format!("{} audio chunks dropped", c.dropped_chunks));
    }
    (c.audio == AudioState::Recoverable).then(|| "recording was not finalized".to_string())
}

fn join(reason: &Failure, note: Option<String>) -> String {
    match note {
        Some(n) => format!("{reason}; {n}"),
        None => reason.to_string(),
    }
}

/// The truth table for a new dictation (Retry has its own guarded update).
pub fn decide_commit(
    provider: &TranscriptOutcome,
    capture: &CaptureReport,
    disposition: &FinishDisposition,
) -> CommitDecision {
    let clean = capture.clean();
    let note = capture_note(capture);
    let save_only = match disposition {
        FinishDisposition::Deliver => None,
        FinishDisposition::SaveOnly(r) => Some(r),
    };
    let failed = |error| CommitDecision {
        status: store::FAILED,
        text: String::new(),
        model: None,
        error: Some(error),
        keep_audio: true,
        incomplete_paste: false,
        may_deliver: false,
        nothing_heard: false,
    };
    if capture.silent() {
        let device = capture.device_name.as_deref().unwrap_or("your microphone");
        return failed(format!("Microphone is silent. Check {device}."));
    }
    let failure_message = |reason: &Failure| match save_only {
        Some(r) => r.to_string(),
        None => join(reason, note.clone()),
    };
    match provider {
        TranscriptOutcome::Complete { text, model } => CommitDecision {
            status: if clean && save_only.is_none() {
                store::OK
            } else {
                store::PROVISIONAL
            },
            text: text.as_str().to_string(),
            model: Some(model),
            error: if clean { None } else { note },
            keep_audio: !clean || save_only.is_some(),
            incomplete_paste: !clean,
            may_deliver: save_only.is_none(),
            nothing_heard: false,
        },
        TranscriptOutcome::Incomplete {
            text,
            model,
            reason,
        } if !text.is_empty() => CommitDecision {
            status: store::PROVISIONAL,
            text: text.clone(),
            model: Some(model),
            error: Some(join(reason, note)),
            keep_audio: true,
            incomplete_paste: true,
            may_deliver: save_only.is_none(),
            nothing_heard: false,
        },
        TranscriptOutcome::Incomplete { reason, .. } | TranscriptOutcome::Failed { reason } => {
            failed(failure_message(reason))
        }
        TranscriptOutcome::Empty { .. } => {
            if clean && save_only.is_none() {
                CommitDecision {
                    status: store::OK,
                    text: String::new(),
                    model: None,
                    error: None,
                    keep_audio: false,
                    incomplete_paste: false,
                    may_deliver: false,
                    nothing_heard: true,
                }
            } else {
                // Silence we cannot vouch for (capture trouble, or the user bailed out).
                failed(failure_message(&Failure::Capture(
                    "no speech confirmed".into(),
                )))
            }
        }
    }
}

/// The narrow file operations persistence depends on.
pub trait AudioFs {
    fn exists(&self, p: &Path) -> io::Result<bool>;
    /// Never replaces an existing destination.
    fn link(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove(&self, p: &Path) -> io::Result<()>;
    fn len(&self, p: &Path) -> u64;
}

pub struct RealFs;

impl AudioFs for RealFs {
    fn exists(&self, p: &Path) -> io::Result<bool> {
        p.try_exists()
    }

    fn link(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::hard_link(from, to)
    }

    fn remove(&self, p: &Path) -> io::Result<()> {
        std::fs::remove_file(p)
    }

    fn len(&self, p: &Path) -> u64 {
        std::fs::metadata(p).map_or(0, |m| m.len())
    }
}

/// Removal that treats "already gone" as done.
pub(crate) fn gone(fs: &dyn AudioFs, p: &Path) -> io::Result<()> {
    match fs.remove(p) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Current spool and the legacy failed-recording folder.
#[derive(Clone, Debug)]
pub struct Dirs {
    pub spool: PathBuf,
    pub failed: PathBuf,
}

impl Dirs {
    pub fn spool_path(&self, id: SessionId) -> PathBuf {
        self.spool.join(format!("{}.wav", id.0))
    }

    pub fn failed_path(&self, id: SessionId) -> PathBuf {
        self.failed.join(format!("{}.wav", id.0))
    }

    /// Whether `p` is a file directly inside an audio folder (no `..`, no other location).
    pub fn owns(&self, p: &Path) -> bool {
        !p.components().any(|c| matches!(c, Component::ParentDir))
            && [&self.spool, &self.failed]
                .iter()
                .any(|d| p.parent() == Some(d.as_path()))
    }
}

pub struct Commit<'a> {
    pub session: SessionId,
    pub created_ms: i64,
    pub duration_ms: u64,
    pub decision: &'a CommitDecision,
    pub audio: AudioState,
}

#[derive(Debug, PartialEq)]
pub struct Persisted {
    pub row_id: Option<i64>,
    /// False when this session was already stored: nothing was changed or delivered again.
    pub fresh: bool,
    /// Where the audio is now, if any survives.
    pub audio: Option<PathBuf>,
}

/// Commit history before removing successful audio. Failed recordings keep their spool path.
pub fn persist_dictation(
    store: &Store,
    fs: &dyn AudioFs,
    dirs: &Dirs,
    c: &Commit<'_>,
) -> rusqlite::Result<Persisted> {
    let spool = dirs.spool_path(c.session);
    let d = c.decision;
    let has_audio = c.audio != AudioState::Absent && fs.exists(&spool).unwrap_or(true);
    if d.nothing_heard {
        let audio = has_audio.then_some(spool).filter(|path| {
            if let Err(e) = gone(fs, path) {
                log::warn!("session {}: removing silent recording: {e}", c.session.0);
                return true;
            }
            false
        });
        return Ok(Persisted {
            row_id: None,
            fresh: true,
            audio,
        });
    }
    let spool_str = spool.to_string_lossy();
    let new = NewRow {
        created_ms: c.created_ms,
        text: &d.text,
        duration_ms: i64::try_from(c.duration_ms).ok(),
        model: d.model,
        status: d.status,
        error: d.error.as_deref(),
        audio_path: has_audio.then_some(&*spool_str),
    };
    let (row, fresh) = store.insert_dictation_once(c.session, &new)?;
    if !fresh {
        return Ok(Persisted {
            row_id: Some(row),
            fresh: false,
            audio: None,
        });
    }
    let mut audio = has_audio.then(|| spool.clone());
    if has_audio && !d.keep_audio {
        match gone(fs, &spool) {
            Ok(()) => {
                audio = None;
                if !matches!(store.clear_audio_if_matches(row, &spool), Ok(true)) {
                    log::warn!("session {}: audio path clear failed", c.session.0);
                }
            }
            Err(e) => log::warn!("session {}: removing audio failed: {e}", c.session.0),
        }
    }
    Ok(Persisted {
        row_id: Some(row),
        fresh: true,
        audio,
    })
}

/// App-owned WAVs, including names left by older builds.
fn wavs(dir: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
        })
}

fn session_number(stem: &str) -> Option<i64> {
    let id = stem.parse::<i64>().ok()?;
    (id > 0 && id.to_string() == stem).then_some(id)
}

fn wav_session(path: &Path) -> Option<i64> {
    if path.extension()? != "wav" {
        return None;
    }
    session_number(path.file_stem()?.to_str()?)
}

/// The allocator's floor includes recordings whose rows may not exist yet.
pub fn highest_known_session(store: &Store, dirs: &Dirs) -> u64 {
    let rows = store.max_native_session().unwrap_or(0);
    let files = wavs(&dirs.spool)
        .chain(wavs(&dirs.failed))
        .filter_map(|path| wav_session(&path))
        .max()
        .unwrap_or(0);
    rows.max(files).max(0) as u64
}

pub fn recover(store: &Store, fs: &dyn AudioFs, dirs: &Dirs) {
    if let Err(e) = sweep_audio(store, fs, dirs) {
        log::error!("audio recovery: {e}");
    }
}

fn sweep_audio(store: &Store, fs: &dyn AudioFs, dirs: &Dirs) -> rusqlite::Result<()> {
    let mut pending_legacy = Vec::new();
    for (stem, path) in store.legacy_audio_deletions()? {
        let mut candidates = vec![PathBuf::from(path)];
        if let Some(n) = session_number(&stem) {
            candidates.extend([
                dirs.spool_path(SessionId(n as u64)),
                dirs.failed_path(SessionId(n as u64)),
            ]);
        }
        let mut complete = true;
        for path in candidates {
            if dirs.owns(&path)
                && store.row_for_audio(&path)?.is_none()
                && !remove_for_sweep(fs, &path)
            {
                pending_legacy.push(path);
                complete = false;
            }
        }
        if complete {
            store.clear_legacy_audio_deletion(&stem)?;
        }
    }

    let mut by_session: BTreeMap<i64, [Option<PathBuf>; 2]> = BTreeMap::new();
    for (folder, dir) in [&dirs.spool, &dirs.failed].into_iter().enumerate() {
        for path in wavs(dir) {
            if pending_legacy.contains(&path) {
                continue;
            }
            if let Some(n) = wav_session(&path) {
                by_session.entry(n).or_default()[folder] = Some(path);
            } else if store.row_for_audio(&path)?.is_none() {
                remove_for_sweep(fs, &path);
            }
        }
    }
    for (n, files) in by_session {
        sweep_session(store, fs, dirs, SessionId(n as u64), files)?;
    }
    for (row, path) in store.kept_audio()? {
        let path = PathBuf::from(path);
        if matches!(fs.exists(&path), Ok(false)) {
            store.clear_audio_if_matches(row, &path)?;
        }
    }
    Ok(())
}

fn sweep_session(
    store: &Store,
    fs: &dyn AudioFs,
    dirs: &Dirs,
    id: SessionId,
    [current, legacy]: [Option<PathBuf>; 2],
) -> rusqlite::Result<()> {
    let canonical = dirs.spool_path(id);
    let current_row = match &current {
        Some(path) => store.row_for_audio(path)?,
        None => None,
    };
    let legacy_row = match &legacy {
        Some(path) => store.row_for_audio(path)?,
        None => None,
    };
    if current_row.is_none() && legacy_row.is_none() {
        match store.native_row(id)? {
            Some(row) => {
                // A crash during migration can leave the row pointing at the other location.
                if let Some(expected) = row.audio_path.as_deref().map(Path::new)
                    && (expected == canonical || expected == dirs.failed_path(id))
                    && matches!(fs.exists(expected), Ok(false))
                    && let Some(path) = current.as_ref().or(legacy.as_ref())
                {
                    store.set_audio_path(row.id, expected, path)?;
                }
            }
            None => {
                if let Some(path) = legacy.as_ref().or(current.as_ref()) {
                    recover_recording(store, id, path)?;
                }
            }
        }
    }

    for path in current.into_iter().chain(legacy) {
        match store.row_for_audio(&path)? {
            None => {
                remove_for_sweep(fs, &path);
            }
            Some(row) if row.status == store::OK => {
                if remove_for_sweep(fs, &path) {
                    store.clear_audio_if_matches(row.id, &path)?;
                }
            }
            Some(row) => {
                if row.error.as_deref() == Some("Recovered") && row.duration_ms.is_none() {
                    match crate::audio::repair(&path) {
                        Ok(ms) => store.set_audio_duration(row.id, &path, ms as i64)?,
                        Err(e) => log::warn!("recover {}: could not repair WAV: {e}", id.0),
                    }
                }
                if path != canonical && matches!(fs.exists(&canonical), Ok(false)) {
                    // Keep the old link until the row points at the new one.
                    match fs.link(&path, &canonical) {
                        Ok(()) => {
                            if store.set_audio_path(row.id, &path, &canonical)?
                                && store.row_for_audio(&path)?.is_none()
                            {
                                remove_for_sweep(fs, &path);
                            }
                        }
                        Err(e) => log::warn!(
                            "recover {}: keeping legacy audio at {}: {e}",
                            id.0,
                            path.display()
                        ),
                    }
                }
            }
        }
    }
    Ok(())
}

fn remove_for_sweep(fs: &dyn AudioFs, path: &Path) -> bool {
    if let Err(e) = gone(fs, path) {
        log::warn!("recovery: removing {}: {e}", path.display());
        return false;
    }
    true
}

fn recover_recording(store: &Store, id: SessionId, path: &Path) -> rusqlite::Result<()> {
    store.insert_dictation_once(
        id,
        &NewRow {
            created_ms: id.0 as i64,
            status: store::FAILED,
            error: Some("Recovered"),
            audio_path: Some(&path.to_string_lossy()),
            ..Default::default()
        },
    )?;
    Ok(())
}

#[derive(Debug, Default, PartialEq)]
pub struct Retention {
    pub removed: u32,
    /// Files skipped during trimming or still present after a removal error.
    pub excess: u32,
}

/// Trims usable unwarned recordings first, oldest within each group. The caller can
/// exclude rows with an active Retry. Expired audio loses its reference.
pub fn enforce_retention(
    store: &Store,
    fs: &dyn AudioFs,
    max_files: usize,
    max_bytes: u64,
    dirs: &Dirs,
    can_remove: impl Fn(i64) -> bool,
) -> Retention {
    let mut out = Retention::default();
    let Ok(kept) = store.kept_audio() else {
        return out;
    };
    let mut total: u64 = kept.iter().map(|(_, p)| fs.len(Path::new(p))).sum();
    let mut count = kept.len();
    for (id, path) in kept {
        if count <= max_files && total <= max_bytes {
            break;
        }
        let path = PathBuf::from(path);
        if !dirs.owns(&path) || !can_remove(id) {
            out.excess += 1;
            continue;
        }
        let size = fs.len(&path);
        match gone(fs, &path) {
            Ok(()) => {
                let _ = store.clear_audio_if_matches(id, &path);
                total = total.saturating_sub(size);
                count -= 1;
                out.removed += 1;
            }
            Err(e) => {
                log::warn!("retention: removing audio failed: {e}");
                out.excess += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::WavSpool;
    use crate::outcome::NonEmptyText;
    use crate::store::tests::temp_store;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct FaultFs {
        fail_link: AtomicBool,
        fail_remove: AtomicBool,
    }

    impl AudioFs for FaultFs {
        fn exists(&self, p: &Path) -> io::Result<bool> {
            RealFs.exists(p)
        }
        fn link(&self, a: &Path, b: &Path) -> io::Result<()> {
            if self.fail_link.load(Ordering::SeqCst) {
                return Err(io::Error::other("injected link failure"));
            }
            RealFs.link(a, b)
        }
        fn remove(&self, p: &Path) -> io::Result<()> {
            if self.fail_remove.load(Ordering::SeqCst) {
                return Err(io::Error::other("injected remove failure"));
            }
            RealFs.remove(p)
        }
        fn len(&self, p: &Path) -> u64 {
            RealFs.len(p)
        }
    }

    struct Env {
        store: Store,
        dirs: Dirs,
    }

    fn env() -> Env {
        let (store, dir) = temp_store();
        let dirs = Dirs {
            spool: dir.join("spool"),
            failed: dir.join("failed"),
        };
        std::fs::create_dir_all(&dirs.spool).unwrap();
        std::fs::create_dir_all(&dirs.failed).unwrap();
        Env { store, dirs }
    }

    /// A finalized synthetic WAV of `ms` milliseconds.
    fn wav(path: &Path, ms: usize) {
        let mut w = WavSpool::create(path).unwrap();
        w.write(&vec![100i16; ms * 16]).unwrap();
        w.finish().unwrap();
    }

    fn rows(e: &Env) -> Vec<store::Row> {
        e.store.search("", 100).unwrap()
    }

    fn complete(text: &str) -> TranscriptOutcome {
        TranscriptOutcome::Complete {
            text: NonEmptyText::new(text).unwrap(),
            model: "m",
        }
    }

    fn clean() -> CaptureReport {
        CaptureReport {
            duration_ms: 1000,
            dropped_chunks: 0,
            problem: None,
            audio: AudioState::Finalized,
            peak: 1000,
            device_name: None,
        }
    }

    fn commit(e: &Env, id: u64, d: &CommitDecision, audio: AudioState) -> Persisted {
        persist_dictation(
            &e.store,
            &RealFs,
            &e.dirs,
            &Commit {
                session: SessionId(id),
                created_ms: id as i64,
                duration_ms: 1000,
                decision: d,
                audio,
            },
        )
        .unwrap()
    }

    fn keep_decision() -> CommitDecision {
        decide_commit(
            &TranscriptOutcome::Failed {
                reason: Failure::Timeout,
            },
            &clean(),
            &FinishDisposition::Deliver,
        )
    }

    // ---- decide_commit truth table ----

    #[test]
    fn complete_and_clean_is_ok_and_audio_is_disposable() {
        let d = decide_commit(&complete("hi"), &clean(), &FinishDisposition::Deliver);
        assert_eq!(
            (d.status, d.keep_audio, d.incomplete_paste),
            (store::OK, false, false)
        );
        assert!(d.may_deliver && d.error.is_none());
    }

    #[test]
    fn complete_with_capture_trouble_is_provisional_and_keeps_audio() {
        for report in [
            CaptureReport {
                dropped_chunks: 3,
                ..clean()
            },
            CaptureReport {
                problem: Some("device lost".into()),
                ..clean()
            },
            CaptureReport {
                audio: AudioState::Recoverable,
                ..clean()
            },
        ] {
            let d = decide_commit(&complete("hi"), &report, &FinishDisposition::Deliver);
            assert_eq!(d.status, store::PROVISIONAL);
            assert!(d.keep_audio && d.incomplete_paste && d.may_deliver);
            assert!(d.error.is_some());
        }
    }

    #[test]
    fn incomplete_text_is_provisional_and_warns() {
        let inc = |reason| TranscriptOutcome::Incomplete {
            text: "partial".into(),
            model: "live",
            reason,
        };
        let d = decide_commit(
            &inc(Failure::Timeout),
            &clean(),
            &FinishDisposition::Deliver,
        );
        assert_eq!(d.status, store::PROVISIONAL);
        assert!(d.keep_audio && d.incomplete_paste && d.may_deliver);
        assert_eq!(d.model, Some("live"));
    }

    #[test]
    fn failures_and_blank_partials_store_nothing_to_paste() {
        let d = keep_decision();
        assert_eq!(
            (d.status, d.keep_audio, d.may_deliver),
            (store::FAILED, true, false)
        );
        assert!(d.text.is_empty() && d.error.is_some());
        let blank = TranscriptOutcome::Incomplete {
            text: String::new(),
            model: "live",
            reason: Failure::Timeout,
        };
        let d = decide_commit(&blank, &clean(), &FinishDisposition::Deliver);
        assert_eq!((d.status, d.may_deliver), (store::FAILED, false));
    }

    #[test]
    fn recognized_empty_is_nothing_heard_only_when_capture_is_clean() {
        let empty = TranscriptOutcome::Empty { model: "b" };
        let d = decide_commit(&empty, &clean(), &FinishDisposition::Deliver);
        assert!(d.nothing_heard && !d.keep_audio);
        let bad = CaptureReport {
            dropped_chunks: 2,
            ..clean()
        };
        let d = decide_commit(&empty, &bad, &FinishDisposition::Deliver);
        assert!(!d.nothing_heard);
        assert_eq!((d.status, d.keep_audio), (store::FAILED, true));
        let d = decide_commit(
            &empty,
            &clean(),
            &FinishDisposition::SaveOnly(Failure::Cancelled),
        );
        assert!(!d.nothing_heard && d.keep_audio);
    }

    #[test]
    fn save_only_never_delivers_but_keeps_late_text_and_audio() {
        let s = FinishDisposition::SaveOnly(Failure::Interrupted);
        let d = decide_commit(&complete("late"), &clean(), &s);
        assert_eq!(d.text, "late");
        assert!(!d.may_deliver && d.keep_audio);
        let d = decide_commit(
            &TranscriptOutcome::Failed {
                reason: Failure::Timeout,
            },
            &clean(),
            &s,
        );
        assert!(!d.may_deliver && d.keep_audio);
        assert!(d.error.unwrap().contains("Interrupted"));
    }

    // ---- persistence ordering ----

    #[test]
    fn clean_result_is_stored_then_audio_deleted() {
        let e = env();
        let spool = e.dirs.spool_path(SessionId(10));
        wav(&spool, 500);
        let d = decide_commit(&complete("hello"), &clean(), &FinishDisposition::Deliver);
        let p = commit(&e, 10, &d, AudioState::Finalized);
        assert!(p.fresh && p.audio.is_none() && !spool.exists());
        let r = &rows(&e)[0];
        assert_eq!((r.text.as_str(), r.audio_path.clone()), ("hello", None));
    }

    #[test]
    fn failed_audio_stays_at_its_spool_path_across_startup() {
        let e = env();
        wav(&e.dirs.spool_path(SessionId(11)), 500);
        let p = commit(&e, 11, &keep_decision(), AudioState::Finalized);
        let dest = e.dirs.spool_path(SessionId(11));
        assert_eq!(p.audio.as_deref(), Some(dest.as_path()));
        recover(&e.store, &RealFs, &e.dirs);
        assert!(dest.exists() && !e.dirs.failed_path(SessionId(11)).exists());
        assert_eq!(
            rows(&e)[0].audio_path.as_deref(),
            Some(dest.to_str().unwrap())
        );
    }

    #[test]
    fn nothing_heard_deletes_audio_and_stores_no_row() {
        let e = env();
        wav(&e.dirs.spool_path(SessionId(12)), 500);
        let d = decide_commit(
            &TranscriptOutcome::Empty { model: "b" },
            &clean(),
            &FinishDisposition::Deliver,
        );
        let p = commit(&e, 12, &d, AudioState::Finalized);
        assert_eq!(p.row_id, None);
        assert!(!e.dirs.spool_path(SessionId(12)).exists());
        assert!(rows(&e).is_empty());
    }

    #[test]
    fn orphan_recovers_once_and_keeps_its_spool_path() {
        let e = env();
        let spool = e.dirs.spool_path(SessionId(1000));
        wav(&spool, 800);
        for _ in 0..2 {
            recover(&e.store, &RealFs, &e.dirs);
        }
        let rows = rows(&e);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, store::FAILED);
        assert_eq!(rows[0].error.as_deref(), Some("Recovered"));
        assert_eq!(rows[0].audio_path.as_deref(), spool.to_str());
        assert!(spool.exists());
    }

    #[test]
    fn restart_repairs_a_recording_after_its_recovered_row_was_saved() {
        let e = env();
        let id = SessionId(1100);
        let path = e.dirs.spool_path(id);
        wav(&path, 400);
        recover_recording(&e.store, id, &path).unwrap();
        assert_eq!(rows(&e)[0].duration_ms, None);
        recover(&e.store, &RealFs, &e.dirs);
        assert_eq!(rows(&e)[0].duration_ms, Some(400));
        assert!(path.exists());
    }

    #[test]
    fn old_rename_with_stale_row_path_is_recovered() {
        let e = env();
        let sid = SessionId(30);
        let spool = e.dirs.spool_path(sid);
        let legacy = e.dirs.failed_path(sid);
        wav(&legacy, 500);
        e.store
            .insert_dictation_once(
                sid,
                &NewRow {
                    status: store::FAILED,
                    audio_path: spool.to_str(),
                    ..Default::default()
                },
            )
            .unwrap();
        for _ in 0..2 {
            recover(&e.store, &RealFs, &e.dirs);
        }
        assert!(spool.exists());
        assert!(!legacy.exists());
        let rows = rows(&e);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].audio_path.as_deref(), spool.to_str());
    }

    #[test]
    fn legacy_link_failure_leaves_the_original_path_usable() {
        let e = env();
        let sid = SessionId(40);
        let legacy = e.dirs.failed_path(sid);
        let spool = e.dirs.spool_path(sid);
        wav(&legacy, 500);
        e.store
            .insert(&NewRow {
                status: store::FAILED,
                audio_path: legacy.to_str(),
                ..Default::default()
            })
            .unwrap();
        let fs = FaultFs::default();
        fs.fail_link.store(true, Ordering::SeqCst);
        recover(&e.store, &fs, &e.dirs);
        assert!(legacy.exists());
        assert_eq!(rows(&e)[0].audio_path.as_deref(), legacy.to_str());
        recover(&e.store, &RealFs, &e.dirs);
        assert!(!legacy.exists());
        assert!(spool.exists());
        assert_eq!(rows(&e)[0].audio_path.as_deref(), spool.to_str());
    }

    /// 5. A clean row exists but the delete never happened.
    #[test]
    fn clean_row_with_leftover_audio_is_cleaned_up_without_duplicates() {
        let e = env();
        let spool = e.dirs.spool_path(SessionId(50));
        wav(&spool, 500);
        let fs = FaultFs::default();
        fs.fail_remove.store(true, Ordering::SeqCst);
        let d = decide_commit(&complete("ok"), &clean(), &FinishDisposition::Deliver);
        let p = persist_dictation(
            &e.store,
            &fs,
            &e.dirs,
            &Commit {
                session: SessionId(50),
                created_ms: 50,
                duration_ms: 500,
                decision: &d,
                audio: AudioState::Finalized,
            },
        )
        .unwrap();
        assert!(spool.exists(), "failed delete leaves the file");
        assert_eq!(p.audio.as_deref(), Some(spool.as_path()));
        for _ in 0..2 {
            recover(&e.store, &RealFs, &e.dirs);
        }
        assert!(!spool.exists());
        let r = rows(&e);
        assert_eq!((r.len(), r[0].audio_path.clone()), (1, None));
    }

    /// 6. The file was deleted but the reference was not cleared.
    #[test]
    fn dangling_reference_is_cleared_without_a_recovery_row() {
        let e = env();
        let spool = e.dirs.spool_path(SessionId(60));
        let s = spool.to_string_lossy();
        e.store
            .insert_dictation_once(
                SessionId(60),
                &NewRow {
                    status: store::OK,
                    text: "t",
                    audio_path: Some(&s),
                    ..Default::default()
                },
            )
            .unwrap();
        for _ in 0..2 {
            recover(&e.store, &RealFs, &e.dirs);
        }
        let r = rows(&e);
        assert_eq!((r.len(), r[0].audio_path.clone()), (1, None));
    }

    /// 7. If the database insert fails the audio stays and nothing is reported durable.
    #[test]
    fn insert_failure_preserves_audio_and_reports_error() {
        let e = env();
        let spool = e.dirs.spool_path(SessionId(u64::MAX));
        wav(&spool, 500);
        let r = persist_dictation(
            &e.store,
            &RealFs,
            &e.dirs,
            &Commit {
                session: SessionId(u64::MAX),
                created_ms: 1,
                duration_ms: 500,
                decision: &keep_decision(),
                audio: AudioState::Finalized,
            },
        );
        assert!(r.is_err());
        assert!(spool.exists());
        assert!(rows(&e).is_empty());
    }

    #[test]
    fn orphan_in_legacy_folder_moves_to_spool() {
        let e = env();
        let id = SessionId(90);
        let legacy = e.dirs.failed_path(id);
        let spool = e.dirs.spool_path(id);
        wav(&legacy, 700);
        recover(&e.store, &RealFs, &e.dirs);
        assert_eq!(rows(&e)[0].audio_path.as_deref(), spool.to_str());
        assert!(!legacy.exists());
        assert!(spool.exists());
    }

    #[test]
    fn interrupted_migration_drops_the_extra_link() {
        let e = env();
        let id = SessionId(100);
        let spool = e.dirs.spool_path(id);
        let legacy = e.dirs.failed_path(id);
        wav(&legacy, 700);
        let original = std::fs::read(&legacy).unwrap();
        std::fs::hard_link(&legacy, &spool).unwrap();
        e.store
            .insert(&NewRow {
                status: store::FAILED,
                audio_path: legacy.to_str(),
                ..Default::default()
            })
            .unwrap();
        recover(&e.store, &RealFs, &e.dirs);
        assert!(!legacy.exists());
        assert_eq!(std::fs::read(&spool).unwrap(), original);
        let rows = rows(&e);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].audio_path.as_deref(), spool.to_str());
    }

    #[test]
    fn sweep_keeps_short_and_unrepairable_orphans_and_removes_unreferenced_wavs() {
        let e = env();
        let broken = e.dirs.spool_path(SessionId(110));
        let short = e.dirs.spool_path(SessionId(111));
        let stray = e.dirs.spool.join("stray.wav");
        std::fs::write(&broken, b"RIFF-truncated").unwrap();
        std::fs::write(&stray, b"stray").unwrap();
        wav(&short, 100);
        for _ in 0..2 {
            recover(&e.store, &RealFs, &e.dirs);
        }
        assert!(broken.exists() && short.exists() && !stray.exists());
        let rows = rows(&e);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].duration_ms, Some(100));
        assert_eq!(rows[1].duration_ms, None);
    }

    #[test]
    fn pending_legacy_delete_does_not_recover_the_recording() {
        let e = env();
        let legacy = e.dirs.failed_path(SessionId(130));
        let outside = e.dirs.spool.parent().unwrap().join("unowned.wav");
        wav(&legacy, 500);
        wav(&outside, 500);
        e.store
            .set_meta("tomb:130", legacy.to_str().unwrap())
            .unwrap();
        e.store
            .set_meta("tomb:outside", outside.to_str().unwrap())
            .unwrap();
        let fs = FaultFs::default();
        fs.fail_remove.store(true, Ordering::SeqCst);
        recover(&e.store, &fs, &e.dirs);
        assert!(rows(&e).is_empty());
        assert_eq!(e.store.legacy_audio_deletions().unwrap().len(), 1);
        recover(&e.store, &RealFs, &e.dirs);
        assert!(rows(&e).is_empty());
        assert!(e.store.legacy_audio_deletions().unwrap().is_empty());
        assert!(!legacy.exists() && outside.exists());
    }

    #[test]
    fn restart_finishes_audio_removal_after_successful_retry() {
        let e = env();
        let spool = e.dirs.spool_path(SessionId(142));
        wav(&spool, 500);
        let saved = commit(&e, 142, &keep_decision(), AudioState::Finalized);
        assert!(
            e.store
                .apply_retry(saved.row_id.unwrap(), &spool, "fixed", "batch")
                .unwrap()
        );
        assert!(spool.exists());
        recover(&e.store, &RealFs, &e.dirs);
        let rows = rows(&e);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "fixed");
        assert!(rows[0].audio_path.is_none() && !spool.exists());
    }

    /// Retention skips active Retry rows and leaves history text.
    #[test]
    fn retention_skips_active_retry_and_keeps_text() {
        let e = env();
        let mut paths = Vec::new();
        for n in 1..=4u64 {
            let p = e.dirs.failed_path(SessionId(1000 + n));
            wav(&p, 200);
            let s = p.to_string_lossy();
            e.store
                .insert_dictation_once(
                    SessionId(1000 + n),
                    &NewRow {
                        created_ms: n as i64,
                        text: "words",
                        status: store::PROVISIONAL,
                        audio_path: Some(&s),
                        ..Default::default()
                    },
                )
                .unwrap();
            paths.push(p);
        }
        let active = e.store.row_for_audio(&paths[0]).unwrap().unwrap().id;
        let r = enforce_retention(&e.store, &RealFs, 2, u64::MAX, &e.dirs, |row| row != active);
        assert_eq!(
            r,
            Retention {
                removed: 2,
                excess: 1
            }
        );
        assert!(paths[0].exists() && !paths[1].exists() && !paths[2].exists() && paths[3].exists());
        assert_eq!(rows(&e).len(), 4, "history text stays");
        assert_eq!(
            rows(&e).iter().filter(|r| r.audio_path.is_some()).count(),
            2
        );
        let r = enforce_retention(&e.store, &RealFs, 2, u64::MAX, &e.dirs, |_| true);
        assert_eq!(r.removed, 0);
        let r = enforce_retention(&e.store, &RealFs, 1, u64::MAX, &e.dirs, |_| true);
        assert_eq!(r.removed, 1);
        assert!(!paths[0].exists());
    }

    #[test]
    fn retention_prioritizes_recovery_audio_for_file_and_byte_caps() {
        for byte_cap in [false, true] {
            let e = env();
            let mut paths = Vec::new();
            for n in 0..27u64 {
                let p = e.dirs.failed_path(SessionId(2000 + n));
                wav(&p, 200);
                let name = p.to_string_lossy();
                let (status, text, error) = match n {
                    0 => (store::FAILED, "", Some("offline")),
                    1 => (store::PROVISIONAL, "partial", Some("timeout")),
                    _ => (
                        store::PROVISIONAL,
                        "words",
                        if n % 2 == 0 {
                            Some(crate::outcome::UNCONFIRMED_MESSAGE)
                        } else {
                            None
                        },
                    ),
                };
                e.store
                    .insert_dictation_once(
                        SessionId(2000 + n),
                        &NewRow {
                            created_ms: n as i64,
                            status,
                            text,
                            error,
                            audio_path: Some(&name),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                paths.push(p);
            }
            let size = RealFs.len(&paths[0]);
            let r = enforce_retention(
                &e.store,
                &RealFs,
                if byte_cap { usize::MAX } else { 20 },
                if byte_cap { size * 20 } else { u64::MAX },
                &e.dirs,
                |_| true,
            );
            assert_eq!(r.removed, 7);
            assert!(paths[0].exists() && paths[1].exists());
            assert!(paths[2..9].iter().all(|p| !p.exists()));
            assert!(paths[9..].iter().all(|p| p.exists()));
            assert_eq!(rows(&e).len(), 27);
        }
    }

    #[test]
    fn failed_audio_alone_stays_bounded_oldest_first() {
        let e = env();
        let mut paths = Vec::new();
        for n in 0..25u64 {
            let p = e.dirs.failed_path(SessionId(3000 + n));
            wav(&p, 200);
            let name = p.to_string_lossy();
            e.store
                .insert_dictation_once(
                    SessionId(3000 + n),
                    &NewRow {
                        created_ms: n as i64,
                        status: store::FAILED,
                        error: Some("offline"),
                        audio_path: Some(&name),
                        ..Default::default()
                    },
                )
                .unwrap();
            paths.push(p);
        }
        let r = enforce_retention(&e.store, &RealFs, 20, u64::MAX, &e.dirs, |_| true);
        assert_eq!(r.removed, 5);
        assert!(paths[..5].iter().all(|p| !p.exists()));
        assert!(paths[5..].iter().all(|p| p.exists()));
    }

    #[test]
    fn history_hides_only_exact_ordinary_legacy_warning() {
        let e = env();
        let message = crate::outcome::UNCONFIRMED_MESSAGE;
        let combined = format!("{message}; 1 audio chunks dropped");
        for (n, status, text, error, visible) in [
            (0, store::PROVISIONAL, "words", Some(message), false),
            (1, store::PROVISIONAL, "words", None, false),
            (
                2,
                store::PROVISIONAL,
                "words",
                Some(combined.as_str()),
                true,
            ),
            (3, store::FAILED, "", Some(message), true),
            (4, store::PROVISIONAL, "", Some(message), true),
            (
                5,
                store::PROVISIONAL,
                "words",
                Some("unknown failure"),
                true,
            ),
        ] {
            let (id, _) = e
                .store
                .insert_dictation_once(
                    SessionId(4000 + n),
                    &NewRow {
                        status,
                        text,
                        error,
                        ..Default::default()
                    },
                )
                .unwrap();
            let row = rows(&e).into_iter().find(|r| r.id == id).unwrap();
            assert_eq!(row.warning().is_some(), visible);
            assert_eq!(
                row.error.as_deref(),
                error,
                "view filtering does not rewrite history"
            );
        }
    }

    /// 15. Repeated terminal events: one row, one disposition.
    #[test]
    fn repeated_completion_is_a_no_op() {
        let e = env();
        wav(&e.dirs.spool_path(SessionId(150)), 500);
        let d = decide_commit(&complete("once"), &clean(), &FinishDisposition::Deliver);
        let a = commit(&e, 150, &d, AudioState::Finalized);
        let b = commit(&e, 150, &keep_decision(), AudioState::Finalized);
        assert!(a.fresh && !b.fresh);
        assert_eq!(a.row_id, b.row_id);
        let r = rows(&e);
        assert_eq!(
            (r.len(), r[0].text.as_str(), r[0].status.as_str()),
            (1, "once", store::OK)
        );
    }

    #[test]
    fn allocator_floor_covers_rows_and_recordings_in_both_folders() {
        let e = env();
        assert_eq!(highest_known_session(&e.store, &e.dirs), 0);
        e.store
            .insert_dictation_once(
                SessionId(500),
                &NewRow {
                    status: store::OK,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(highest_known_session(&e.store, &e.dirs), 500);
        wav(&e.dirs.spool_path(SessionId(900)), 100);
        assert_eq!(highest_known_session(&e.store, &e.dirs), 900);
        wav(&e.dirs.failed_path(SessionId(1200)), 100);
        assert_eq!(highest_known_session(&e.store, &e.dirs), 1200);
        std::fs::write(e.dirs.spool.join("abc.wav"), b"x").unwrap();
        std::fs::write(e.dirs.spool.join("007.wav"), b"x").unwrap();
        assert_eq!(
            highest_known_session(&e.store, &e.dirs),
            1200,
            "non-canonical names ignored"
        );
    }
    #[test]
    fn save_only_audio_survives_restart() {
        let e = env();
        let id = SessionId(900001);
        let spool = e.dirs.spool_path(id);
        wav(&spool, 1000);
        let d = decide_commit(
            &complete("saved text"),
            &clean(),
            &FinishDisposition::SaveOnly(Failure::Interrupted),
        );
        assert!(d.keep_audio);
        persist_dictation(
            &e.store,
            &RealFs,
            &e.dirs,
            &Commit {
                session: id,
                created_ms: id.0 as i64,
                duration_ms: 1000,
                decision: &d,
                audio: AudioState::Finalized,
            },
        )
        .unwrap();
        assert!(spool.exists());
        recover(&e.store, &RealFs, &e.dirs);
        assert!(spool.exists(), "SaveOnly audio must survive restart");
    }

    #[test]
    fn review_silent_remove_failure_reports_retained_audio() {
        let e = env();
        let id = SessionId(900002);
        let spool = e.dirs.spool_path(id);
        wav(&spool, 1000);
        let d = decide_commit(
            &TranscriptOutcome::Empty { model: "m" },
            &clean(),
            &FinishDisposition::Deliver,
        );
        let fs = FaultFs::default();
        fs.fail_remove.store(true, Ordering::SeqCst);
        let result = persist_dictation(
            &e.store,
            &fs,
            &e.dirs,
            &Commit {
                session: id,
                created_ms: id.0 as i64,
                duration_ms: 1000,
                decision: &d,
                audio: AudioState::Finalized,
            },
        )
        .unwrap();
        assert!(spool.exists());
        assert!(
            result.audio.is_some(),
            "Failed removal must not claim no retained audio"
        );
    }
}
