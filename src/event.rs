//! The cross-thread vocabulary. Everything the core reacts to arrives as an `Event`.

use crate::capture::CaptureReport;
use crate::gemini::GeminiError;
use crate::outcome::{BatchText, TranscriptOutcome};
use std::sync::atomic::{AtomicU64, Ordering};

/// One dictation, from hotkey press to its stored result. Also its spool file name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(pub u64);

/// One batch request (fallback, Retry or key check). Disjoint from `SessionId` so a Retry
/// result can never be mistaken for the active dictation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct JobId(pub u64);

/// One UI request or core-originated notice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RequestId(pub u64);

impl RequestId {
    /// Process-wide unique ids: the UI thread and the core both allocate from this.
    pub fn next() -> RequestId {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        RequestId(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

pub enum Event {
    /// Hotkey or tray: start or stop dictation.
    Toggle,
    /// The add-word chord: copy the selected text and add it to the dictionary.
    AddWord,
    /// What the paste worker found selected.
    Selection(crate::paste::Selection),
    /// Escape during a dictation: end it and keep nothing.
    Cancel,
    Power(PowerEvent),
    Ui(ActionRequest),
    /// The UI saved `settings.json`; reload settings and update hotkeys and pruning.
    SettingsChanged,
    /// The UI deleted one or more history rows; cancel any Retry on them and sweep audio.
    HistoryDeleted,
    /// A short HUD notice from the UI or tray, shown only while idle.
    Notice {
        text: String,
        tone: crate::win::overlay::Tone,
    },
    Capture {
        session: SessionId,
        ev: CaptureEvent,
    },
    /// The transcript so far while Live is streaming: settled text and the interim tail.
    LiveText {
        session: SessionId,
        finals: String,
        interim: String,
    },
    /// The Live worker's terminal result. Always the last thing the worker does.
    Live {
        session: SessionId,
        outcome: TranscriptOutcome,
    },
    /// A batch worker's terminal result.
    Batch {
        job: JobId,
        result: Result<BatchText, GeminiError>,
    },
    Pasted(crate::paste::Pasted),
    /// A key check's terminal result.
    KeyTest {
        job: JobId,
        result: Result<(), GeminiError>,
    },
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerEvent {
    Suspend,
    Resume,
    Lock,
    Unlock,
}

pub enum CaptureEvent {
    /// The microphone is running.
    Opened,
    /// The capture thread is done and reports what it left behind. Always sent exactly once.
    Finished(CaptureReport),
}

/// A request from the UI that needs the core to act and answer.
pub struct ActionRequest {
    pub id: RequestId,
    pub action: Action,
}

pub enum Action {
    Retry(i64),
    SetApiKey(String),
    TestKey,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ActionResult {
    pub id: RequestId,
    pub result: Result<ActionSuccess, ActionFailure>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ActionSuccess {
    Done,
    /// The key is stored. `test_started` says whether a check is running; if not, the key
    /// is saved but unchecked.
    KeySaved {
        test_started: bool,
    },
    KeyChecked,
}

/// A short, scrubbed reason. Never carries a transcript or a key.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionFailure(pub String);
