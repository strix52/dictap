//! SQLite history, dictionary and meta. The core owns the only write connection;
//! the UI opens its own read-only one.

use crate::event::SessionId;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use std::path::Path;

pub const OK: &str = "ok";
pub const PROVISIONAL: &str = "provisional";
pub const FAILED: &str = "failed";
/// `source` of rows this app created itself; `source_id` is then the session id.
pub const NATIVE: &str = "dictap";
const TOMB: &str = "tomb:";

const SCHEMA_V1: &str = "
CREATE TABLE transcriptions (
  id          INTEGER PRIMARY KEY,
  created_ms  INTEGER NOT NULL,
  text        TEXT    NOT NULL DEFAULT '',
  duration_ms INTEGER,
  model       TEXT,
  status      TEXT    NOT NULL,
  error       TEXT,
  paste       TEXT,
  audio_path  TEXT,
  source      TEXT    NOT NULL DEFAULT 'dictap',
  source_id   INTEGER,
  UNIQUE(source, source_id)
);
CREATE INDEX transcriptions_created ON transcriptions(created_ms DESC);
CREATE TABLE dictionary (word TEXT PRIMARY KEY COLLATE NOCASE);
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
";

/// Adds where a dictionary word came from and when, and the revision counter.
/// Rows that predate it are `manual` with no time.
const MIGRATE_V2: &str = "
ALTER TABLE dictionary ADD COLUMN source TEXT NOT NULL DEFAULT 'manual';
ALTER TABLE dictionary ADD COLUMN added_ms INTEGER;
INSERT OR IGNORE INTO meta (key, value) VALUES ('dict_rev', '0');
PRAGMA user_version = 2;
";

/// Words dictap may suggest. `pending` ones are offered; `rejected` ones are remembered so
/// they are never offered again. Nothing in this table is sent to Gemini.
const MIGRATE_V3: &str = "
CREATE TABLE suggestions (
  word     TEXT PRIMARY KEY COLLATE NOCASE,
  heard    TEXT,
  count    INTEGER NOT NULL DEFAULT 1,
  first_ms INTEGER NOT NULL,
  last_ms  INTEGER NOT NULL,
  status   TEXT NOT NULL DEFAULT 'pending'
);
PRAGMA user_version = 3;
";

/// Longest dictionary word, in characters.
pub const MAX_WORD_CHARS: usize = 100;

/// A word as it will be stored: trimmed, 1 to `MAX_WORD_CHARS` characters, no control
/// characters. `None` if it can't be stored.
pub fn clean_word(w: &str) -> Option<&str> {
    let w = w.trim();
    let n = w.chars().count();
    ((1..=MAX_WORD_CHARS).contains(&n) && !w.chars().any(char::is_control)).then_some(w)
}

/// Whether two words are the same entry. The table folds ASCII case only (`COLLATE NOCASE`),
/// so this must too: "Élan" and "élan" are different words there.
pub fn same_word(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// One dictionary word with its metadata, in active order.
#[derive(Clone, Debug, PartialEq)]
pub struct DictEntry {
    pub word: String,
    pub source: String,
    pub added_ms: Option<i64>,
    /// Whether the word is within the vocabulary budget and so goes to Gemini.
    pub active: bool,
}

/// What a dictionary write actually changed.
#[derive(Debug, Default, PartialEq)]
pub struct DictChange {
    pub added: Vec<String>,
    /// Removed words as they were stored.
    pub removed: Vec<String>,
    /// The dictionary revision right after this write, read inside its transaction.
    pub rev: i64,
}

/// A word dictap thinks belongs in the dictionary, waiting for a yes or a no.
#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    pub word: String,
    /// What the transcript said instead, if known.
    pub heard: Option<String>,
    pub count: i64,
    pub first_ms: i64,
    pub last_ms: i64,
}

/// What `accept_suggestions` and `reject_suggestions` did, word by word.
#[derive(Debug, Default, PartialEq)]
pub struct SuggestionChange {
    /// Moved into the dictionary.
    pub accepted: Vec<String>,
    /// Already in the dictionary; the suggestion is cleared.
    pub exists: Vec<String>,
    /// Marked so it is never suggested again.
    pub rejected: Vec<String>,
    /// Not a pending suggestion.
    pub not_found: Vec<String>,
    /// The dictionary revision right after this write.
    pub rev: i64,
}

#[derive(Debug)]
pub enum DictError {
    /// The dictionary changed since the revision the caller expected.
    Conflict {
        current: i64,
    },
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for DictError {
    fn from(e: rusqlite::Error) -> Self {
        DictError::Db(e)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: i64,
    pub created_ms: i64,
    pub text: String,
    pub duration_ms: Option<i64>,
    pub model: Option<String>,
    pub status: String,
    pub error: Option<String>,
    pub paste: Option<String>,
    pub audio_path: Option<String>,
}

impl Row {
    /// Ordinary unconfirmed Live output is retained for Retry, not a failure warning.
    pub fn warning(&self) -> Option<&str> {
        self.error.as_deref().filter(|e| {
            !(self.status == PROVISIONAL
                && !self.text.trim().is_empty()
                && *e == crate::outcome::UNCONFIRMED_MESSAGE)
        })
    }
}

/// A row to insert.
#[derive(Default)]
pub struct NewRow<'a> {
    pub created_ms: i64,
    pub text: &'a str,
    pub duration_ms: Option<i64>,
    pub model: Option<&'a str>,
    pub status: &'a str,
    pub error: Option<&'a str>,
    pub audio_path: Option<&'a str>,
}

const COLS: &str = "id, created_ms, text, duration_ms, model, status, error, paste, audio_path";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        created_ms: r.get(1)?,
        text: r.get(2)?,
        duration_ms: r.get(3)?,
        model: r.get(4)?,
        status: r.get(5)?,
        error: r.get(6)?,
        paste: r.get(7)?,
        audio_path: r.get(8)?,
    })
}

pub struct Store {
    conn: Connection,
}

impl Store {
    /// Opens (creating and migrating if needed) the write connection.
    pub fn open(path: &Path) -> rusqlite::Result<Store> {
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // A current database needs no write lock, so a read never waits on a writer.
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version < 3 {
            // Checked again inside the lock: the app and the CLI may both open a fresh database.
            let tx = Transaction::new(&mut conn, TransactionBehavior::Immediate)?;
            let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if version == 0 {
                tx.execute_batch(SCHEMA_V1)?;
            }
            if version < 2 {
                tx.execute_batch(MIGRATE_V2)?;
            }
            if version < 3 {
                tx.execute_batch(MIGRATE_V3)?;
            }
            tx.commit()?;
        }
        Ok(Store { conn })
    }

    /// Read-only connection for the UI thread.
    pub fn open_read(path: &Path) -> rusqlite::Result<Store> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        Ok(Store { conn })
    }

    /// A row with no native identity (tests only; production rows go through
    /// `insert_dictation_once`).
    #[cfg(test)]
    pub fn insert(&self, r: &NewRow<'_>) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO transcriptions (created_ms, text, duration_ms, model, status, error, audio_path)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![r.created_ms, r.text, r.duration_ms, r.model, r.status, r.error, r.audio_path],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Inserts the row for a dictation session exactly once. Returns the row id and whether
    /// this call created it; a duplicate completion finds the first row and changes nothing.
    pub fn insert_dictation_once(
        &self,
        session: SessionId,
        r: &NewRow<'_>,
    ) -> rusqlite::Result<(i64, bool)> {
        self.insert_dictation_with_audio_rule(session, r, false)
    }

    pub fn insert_dictation_with_audio_rule(
        &self,
        session: SessionId,
        r: &NewRow<'_>,
        keep_audio: bool,
    ) -> rusqlite::Result<(i64, bool)> {
        let tx = self.conn.unchecked_transaction()?;
        let sid = session_i64(session)?;
        let n = tx.execute(
            "INSERT INTO transcriptions (created_ms, text, duration_ms, model, status, error, audio_path, source, source_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(source, source_id) DO NOTHING",
            params![
                r.created_ms,
                r.text,
                r.duration_ms,
                r.model,
                r.status,
                r.error,
                r.audio_path,
                NATIVE,
                sid
            ],
        )?;
        if n == 1 {
            let row = tx.last_insert_rowid();
            if keep_audio {
                tx.execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, 'keep')",
                    [format!("audio-rule:{sid}")],
                )?;
            }
            tx.commit()?;
            return Ok((row, true));
        }
        let id = tx.query_row(
            "SELECT id FROM transcriptions WHERE source = ?1 AND source_id = ?2",
            params![NATIVE, sid],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok((id, false))
    }

    pub fn tombstone_audio(&self, path: &Path) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        write_tomb(&tx, path)?;
        tx.commit()
    }

    /// Imported row; returns false if it was already imported.
    pub fn insert_imported(
        &self,
        source: &str,
        source_id: i64,
        r: &NewRow<'_>,
    ) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO transcriptions (created_ms, text, duration_ms, model, status, error, source, source_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![r.created_ms, r.text, r.duration_ms, r.model, r.status, r.error, source, source_id],
        )?;
        Ok(n == 1)
    }

    pub fn native_row(&self, session: SessionId) -> rusqlite::Result<Option<Row>> {
        self.conn
            .query_row(
                &format!("SELECT {COLS} FROM transcriptions WHERE source = ?1 AND source_id = ?2"),
                params![NATIVE, session_i64(session)?],
                row,
            )
            .optional()
    }

    /// The highest native session id ever stored (0 if none): the allocator's floor.
    pub fn max_native_session(&self) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "SELECT COALESCE(MAX(source_id), 0) FROM transcriptions WHERE source = ?1",
            [NATIVE],
            |r| r.get(0),
        )
    }

    /// The row whose kept audio is exactly this path.
    pub fn row_for_audio(&self, path: &Path) -> rusqlite::Result<Option<Row>> {
        self.conn
            .query_row(
                &format!("SELECT {COLS} FROM transcriptions WHERE audio_path = ?1 LIMIT 1"),
                [path_str(path)],
                row,
            )
            .optional()
    }

    /// Points a row at the file's new location, only if it still points at `expected`.
    pub fn set_audio_path(
        &self,
        id: i64,
        expected: &Path,
        actual: &Path,
    ) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE transcriptions SET audio_path = ?3 WHERE id = ?1 AND audio_path = ?2",
            params![id, path_str(expected), path_str(actual)],
        )?;
        Ok(n == 1)
    }

    pub fn clear_audio_if_matches(&self, id: i64, expected: &Path) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE transcriptions SET audio_path = NULL WHERE id = ?1 AND audio_path = ?2",
            params![id, path_str(expected)],
        )?;
        Ok(n == 1)
    }

    /// Reattaches an existing file to a row that has lost its reference.
    pub fn link_audio_if_unset(&self, id: i64, path: &Path) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE transcriptions SET audio_path = ?2 WHERE id = ?1 AND audio_path IS NULL",
            params![id, path_str(path)],
        )?;
        Ok(n == 1)
    }

    pub fn set_paste(&self, id: i64, paste: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE transcriptions SET paste = ?2 WHERE id = ?1",
            params![id, paste],
        )?;
        Ok(())
    }

    /// A successful Retry: new text and model, audio released. Applies only while the row
    /// still holds the audio the Retry read, and leaves a tombstone for that file so a crash
    /// before its deletion cannot turn it back into a recovered dictation. Returns whether
    /// the row was updated.
    pub fn apply_retry(
        &mut self,
        id: i64,
        expected_audio: &Path,
        text: &str,
        model: &str,
    ) -> rusqlite::Result<bool> {
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "UPDATE transcriptions SET text = ?3, model = ?4, status = ?5, error = NULL, audio_path = NULL
             WHERE id = ?1 AND audio_path = ?2",
            params![id, path_str(expected_audio), text, model, OK],
        )?;
        if n == 1 {
            write_tomb(&tx, expected_audio)?;
        }
        tx.commit()?;
        Ok(n == 1)
    }

    /// A failed Retry: keep text, status and audio, record why.
    pub fn set_retry_error(
        &self,
        id: i64,
        expected_audio: &Path,
        error: &str,
    ) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE transcriptions SET error = ?3 WHERE id = ?1 AND audio_path = ?2",
            params![id, path_str(expected_audio), error],
        )?;
        Ok(n == 1)
    }

    /// Late text for a dictation that was already stored empty (cancelled or timed out).
    /// Never overwrites text; the row becomes provisional because nothing confirmed it.
    pub fn apply_late_text(
        &self,
        id: i64,
        text: &str,
        model: &str,
        error: Option<&str>,
    ) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE transcriptions SET text = ?2, model = ?3, status = ?4, error = ?5
             WHERE id = ?1 AND text = ''",
            params![id, text, model, PROVISIONAL, error],
        )?;
        Ok(n == 1)
    }

    pub fn get(&self, id: i64) -> rusqlite::Result<Option<Row>> {
        self.conn
            .query_row(
                &format!("SELECT {COLS} FROM transcriptions WHERE id = ?1"),
                [id],
                row,
            )
            .optional()
    }

    pub fn latest_text(&self) -> rusqlite::Result<Option<Row>> {
        self.conn.query_row(
            &format!("SELECT {COLS} FROM transcriptions WHERE trim(text) != '' ORDER BY created_ms DESC, id DESC LIMIT 1"),
            [], row,
        ).optional()
    }

    /// Newest first. An empty query lists everything.
    pub fn search(&self, query: &str, limit: usize) -> rusqlite::Result<Vec<Row>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {COLS} FROM transcriptions WHERE ?1 = '' OR text LIKE ?2 ESCAPE '\\'
             ORDER BY created_ms DESC, id DESC LIMIT ?3"
        ))?;
        let q = query.trim();
        let pattern = format!("%{}%", like_escape(q));
        stmt.query_map(params![q, pattern, limit as i64], row)?
            .collect()
    }

    /// Deletes a row and, in the same transaction, tombstones its kept audio so restart
    /// recovery cannot resurrect it. Returns the audio path (the caller deletes the file,
    /// then clears the tombstone).
    pub fn delete(&mut self, id: i64) -> rusqlite::Result<Option<String>> {
        let tx = self.conn.transaction()?;
        let path: Option<String> = tx
            .query_row(
                "SELECT audio_path FROM transcriptions WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        if let Some(p) = &path {
            write_tomb(&tx, Path::new(p))?;
        }
        tx.execute("DELETE FROM transcriptions WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(path)
    }

    /// How many rows were created before `cutoff_ms`.
    pub fn count_before(&self, cutoff_ms: i64) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM transcriptions WHERE created_ms < ?1",
            [cutoff_ms],
            |r| r.get(0),
        )
    }

    /// Deletes rows created before `cutoff_ms`, tombstoning their kept audio in the same
    /// transaction, and returns those paths (the caller deletes the files).
    pub fn delete_before(&mut self, cutoff_ms: i64) -> rusqlite::Result<Vec<String>> {
        let tx = self.conn.transaction()?;
        let paths = tx
            .prepare(
                "SELECT audio_path FROM transcriptions WHERE created_ms < ?1 AND audio_path IS NOT NULL",
            )?
            .query_map([cutoff_ms], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        for p in &paths {
            write_tomb(&tx, Path::new(p))?;
        }
        tx.execute(
            "DELETE FROM transcriptions WHERE created_ms < ?1",
            [cutoff_ms],
        )?;
        tx.commit()?;
        Ok(paths)
    }

    /// Files whose rows were deleted but whose removal hasn't been confirmed: (stem, path).
    pub fn tombstones(&self) -> rusqlite::Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM meta WHERE key LIKE 'tomb:%'")?;
        stmt.query_map([], |r| {
            let key: String = r.get(0)?;
            Ok((key[TOMB.len()..].to_string(), r.get(1)?))
        })?
        .collect()
    }

    pub fn clear_tombstone(&self, stem: &str) -> rusqlite::Result<()> {
        self.conn
            .execute("DELETE FROM meta WHERE key = ?1", [format!("{TOMB}{stem}")])?;
        Ok(())
    }

    /// Evict usable, unwarned text first, then recovery audio; oldest first within each group.
    pub fn kept_audio(&self) -> rusqlite::Result<Vec<(i64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, audio_path FROM transcriptions WHERE audio_path IS NOT NULL
             ORDER BY CASE WHEN trim(text) <> '' AND
               ((status = 'ok' AND error IS NULL) OR
                (status = 'provisional' AND (error IS NULL OR error = ?1)))
               THEN 0 ELSE 1 END, created_ms, id",
        )?;
        stmt.query_map([crate::outcome::UNCONFIRMED_MESSAGE], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect()
    }

    /// Every word, alphabetical. The Dictionary page shows this order.
    pub fn dictionary(&self) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT word FROM dictionary ORDER BY word")?;
        stmt.query_map([], |r| r.get(0))?.collect()
    }

    /// The dictionary revision: bumped by every write that changes a word.
    pub fn dict_rev(&self) -> rusqlite::Result<i64> {
        read_rev(&self.conn)
    }

    /// The words sent to Gemini: manual and imported words first, then learned ones, newest
    /// first within each group, at most `limit`.
    pub fn active_vocabulary(&self, limit: usize) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT word FROM dictionary ORDER BY (source = 'learned'), rowid DESC LIMIT ?1",
        )?;
        stmt.query_map([limit as i64], |r| r.get(0))?.collect()
    }

    /// The revision and every word in active order, read as one snapshot.
    pub fn dictionary_entries(&self, limit: usize) -> rusqlite::Result<(i64, Vec<DictEntry>)> {
        let tx = self.conn.unchecked_transaction()?;
        let rev = self.dict_rev()?;
        let mut stmt = tx.prepare(
            "SELECT word, source, added_ms FROM dictionary
             ORDER BY (source = 'learned'), rowid DESC",
        )?;
        let mut entries = stmt
            .query_map([], |r| {
                Ok(DictEntry {
                    word: r.get(0)?,
                    source: r.get(1)?,
                    added_ms: r.get(2)?,
                    active: false,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        tx.commit()?;
        for e in entries.iter_mut().take(limit) {
            e.active = true;
        }
        Ok((rev, entries))
    }

    /// Applies one batch of adds and removes. New words are `manual`; a word that exists is
    /// left alone (no reordering). Case-insensitive, like the table.
    pub fn edit_dictionary(
        &self,
        added: &[String],
        removed: &[String],
        now_ms: i64,
    ) -> rusqlite::Result<DictChange> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut change = DictChange::default();
        for w in removed.iter().filter_map(|w| clean_word(w)) {
            let stored: Option<String> = tx
                .query_row("SELECT word FROM dictionary WHERE word = ?1", [w], |r| {
                    r.get(0)
                })
                .optional()?;
            if let Some(stored) = stored {
                tx.execute("DELETE FROM dictionary WHERE word = ?1", [w])?;
                change.removed.push(stored);
            }
        }
        for w in added.iter().filter_map(|w| clean_word(w)) {
            if insert_word(&tx, w, "manual", now_ms)? {
                change.added.push(w.to_string());
            }
        }
        if !change.added.is_empty() || !change.removed.is_empty() {
            bump_rev(&tx)?;
        }
        change.rev = read_rev(&tx)?;
        tx.commit()?;
        Ok(change)
    }

    /// Makes the dictionary exactly `words`. Words already present keep their source, time
    /// and position; new ones are `manual`. With `expect_rev`, fails if the list has changed.
    pub fn replace_dictionary(
        &self,
        words: &[String],
        expect_rev: Option<i64>,
        now_ms: i64,
    ) -> Result<DictChange, DictError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if let Some(want) = expect_rev {
            let current = self.dict_rev()?;
            if current != want {
                return Err(DictError::Conflict { current });
            }
        }
        let wanted: Vec<&str> = words.iter().filter_map(|w| clean_word(w)).collect();
        let existing: Vec<String> = {
            let mut stmt = tx.prepare("SELECT word FROM dictionary ORDER BY rowid")?;
            stmt.query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut change = DictChange::default();
        for w in existing {
            if !wanted.iter().any(|k| same_word(k, &w)) {
                tx.execute("DELETE FROM dictionary WHERE word = ?1", [&w])?;
                change.removed.push(w);
            }
        }
        for w in wanted {
            if insert_word(&tx, w, "manual", now_ms)? {
                change.added.push(w.to_string());
            }
        }
        if !change.added.is_empty() || !change.removed.is_empty() {
            bump_rev(&tx)?;
        }
        change.rev = read_rev(&tx)?;
        tx.commit()?;
        Ok(change)
    }

    /// Pending suggestions, most often seen first, then most recent.
    pub fn suggestions(&self) -> rusqlite::Result<Vec<Suggestion>> {
        let mut stmt = self.conn.prepare(
            "SELECT word, heard, count, first_ms, last_ms FROM suggestions
             WHERE status = 'pending' ORDER BY count DESC, last_ms DESC, word",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Suggestion {
                word: r.get(0)?,
                heard: r.get(1)?,
                count: r.get(2)?,
                first_ms: r.get(3)?,
                last_ms: r.get(4)?,
            })
        })?;
        rows.collect()
    }

    /// Records that `word` looks worth adding. Ignored if it is already in the dictionary or
    /// was rejected; otherwise a new suggestion, or one more sighting of a pending one.
    /// Returns whether the word is now pending.
    // The watcher will call this; until then only tests do.
    #[allow(dead_code)]
    pub fn suggest(&self, word: &str, heard: Option<&str>, now_ms: i64) -> rusqlite::Result<bool> {
        let Some(word) = clean_word(word) else {
            return Ok(false);
        };
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let in_dictionary = tx
            .query_row("SELECT 1 FROM dictionary WHERE word = ?1", [word], |_| {
                Ok(())
            })
            .optional()?
            .is_some();
        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM suggestions WHERE word = ?1",
                [word],
                |r| r.get(0),
            )
            .optional()?;
        let pending = match status.as_deref() {
            _ if in_dictionary => false,
            Some("rejected") => false,
            Some(_) => {
                tx.execute(
                    "UPDATE suggestions SET count = count + 1, last_ms = ?2,
                     heard = COALESCE(?3, heard) WHERE word = ?1",
                    params![word, now_ms, heard],
                )?;
                true
            }
            None => {
                tx.execute(
                    "INSERT INTO suggestions (word, heard, count, first_ms, last_ms)
                     VALUES (?1, ?2, 1, ?3, ?3)",
                    params![word, heard, now_ms],
                )?;
                true
            }
        };
        tx.commit()?;
        Ok(pending)
    }

    /// Moves pending suggestions into the dictionary as `learned`.
    pub fn accept_suggestions(
        &self,
        words: &[String],
        now_ms: i64,
    ) -> rusqlite::Result<SuggestionChange> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut change = SuggestionChange::default();
        for w in words.iter().filter_map(|w| clean_word(w)) {
            let stored = pending_word(&tx, w)?;
            let Some(stored) = stored else {
                change.not_found.push(w.to_string());
                continue;
            };
            tx.execute("DELETE FROM suggestions WHERE word = ?1", [w])?;
            if insert_word(&tx, &stored, "learned", now_ms)? {
                change.accepted.push(stored);
            } else {
                change.exists.push(stored);
            }
        }
        if !change.accepted.is_empty() {
            bump_rev(&tx)?;
        }
        change.rev = read_rev(&tx)?;
        tx.commit()?;
        Ok(change)
    }

    /// Marks pending suggestions as rejected so they are not offered again.
    pub fn reject_suggestions(&self, words: &[String]) -> rusqlite::Result<SuggestionChange> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut change = SuggestionChange::default();
        for w in words.iter().filter_map(|w| clean_word(w)) {
            match pending_word(&tx, w)? {
                Some(stored) => {
                    tx.execute(
                        "UPDATE suggestions SET status = 'rejected' WHERE word = ?1",
                        [w],
                    )?;
                    change.rejected.push(stored);
                }
                None => change.not_found.push(w.to_string()),
            }
        }
        change.rev = read_rev(&tx)?;
        tx.commit()?;
        Ok(change)
    }

    /// Importer path: adds words as `import`. Runs inside the caller's transaction.
    pub fn add_words(&self, words: &[String], now_ms: i64) -> rusqlite::Result<usize> {
        let mut added = 0;
        for w in words.iter().filter_map(|w| clean_word(w)) {
            if insert_word(&self.conn, w, "import", now_ms)? {
                added += 1;
            }
        }
        if added > 0 {
            bump_rev(&self.conn)?;
        }
        Ok(added)
    }

    pub fn meta(&self, key: &str) -> rusqlite::Result<Option<String>> {
        self.conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()
    }

    pub fn set_meta(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            [key, value],
        )?;
        Ok(())
    }

    /// Runs `f` in a transaction (used by the importer).
    pub fn in_tx<T>(
        &mut self,
        f: impl FnOnce(&Store) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        self.conn.execute_batch("BEGIN")?;
        match f(self) {
            Ok(v) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(v)
            }
            Err(e) => {
                self.conn.execute_batch("ROLLBACK").ok();
                Err(e)
            }
        }
    }
}

fn insert_word(conn: &Connection, word: &str, source: &str, now_ms: i64) -> rusqlite::Result<bool> {
    Ok(conn.execute(
        "INSERT OR IGNORE INTO dictionary (word, source, added_ms) VALUES (?1, ?2, ?3)",
        params![word, source, now_ms],
    )? == 1)
}

/// The stored spelling of a pending suggestion, if there is one.
fn pending_word(conn: &Connection, word: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT word FROM suggestions WHERE word = ?1 AND status = 'pending'",
        [word],
        |r| r.get(0),
    )
    .optional()
}

fn read_rev(conn: &Connection) -> rusqlite::Result<i64> {
    let v: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = 'dict_rev'", [], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(v.and_then(|v| v.parse().ok()).unwrap_or(0))
}

fn bump_rev(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('dict_rev', '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1",
        [],
    )?;
    Ok(())
}

fn session_i64(session: SessionId) -> rusqlite::Result<i64> {
    i64::try_from(session.0).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Records that the file at `path` belongs to a deleted row, keyed by its file stem.
fn write_tomb(conn: &Connection, path: &Path) -> rusqlite::Result<()> {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return Ok(());
    };
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
        params![format!("{TOMB}{stem}"), path_str(path)],
    )?;
    Ok(())
}

/// Escapes `%`, `_` and `\` for `LIKE … ESCAPE '\'`.
pub fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh store in its own temp directory (returned so callers can put files beside it).
    pub fn temp_store() -> (Store, PathBuf) {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dictap-store-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (Store::open(&dir.join("t.db")).unwrap(), dir)
    }

    fn new(text: &str, created_ms: i64) -> NewRow<'_> {
        NewRow {
            created_ms,
            text,
            status: OK,
            ..Default::default()
        }
    }

    #[test]
    fn insert_search_delete() {
        let (mut s, dir) = temp_store();
        let a = s.insert(&new("hello world", 1)).unwrap();
        s.insert(&new("100% sure_thing", 2)).unwrap();
        let f = s
            .insert(&NewRow {
                status: FAILED,
                error: Some("offline"),
                audio_path: Some("x.wav"),
                ..new("", 3)
            })
            .unwrap();
        assert_eq!(
            s.search("", 10)
                .unwrap()
                .iter()
                .map(|r| r.created_ms)
                .collect::<Vec<_>>(),
            [3, 2, 1]
        );
        assert_eq!(s.search("WORLD", 10).unwrap()[0].id, a);
        assert_eq!(s.search("0%", 10).unwrap().len(), 1);
        assert_eq!(s.search("e_t", 10).unwrap().len(), 1);
        assert_eq!(s.search("o_w", 10).unwrap().len(), 0, "_ is literal");
        s.set_paste(a, "attempted").unwrap();
        assert_eq!(
            s.get(a).unwrap().unwrap().paste.as_deref(),
            Some("attempted")
        );
        assert_eq!(s.kept_audio().unwrap(), vec![(f, "x.wav".to_string())]);
        assert_eq!(s.delete(a).unwrap(), None);
        assert!(s.get(a).unwrap().is_none());
        let reader = Store::open_read(&dir.join("t.db")).unwrap();
        assert_eq!(reader.search("", 10).unwrap().len(), 2);
    }

    #[test]
    fn import_is_idempotent_and_dictionary_dedups() {
        let (mut s, _) = temp_store();
        assert!(s.insert_imported("openwhispr", 7, &new("a", 1)).unwrap());
        assert!(!s.insert_imported("openwhispr", 7, &new("a", 1)).unwrap());
        assert_eq!(
            s.add_words(
                &["Orca".into(), "orca".into(), " ".into(), "Gemini".into()],
                9
            )
            .unwrap(),
            2
        );
        s.replace_dictionary(&["B".into(), "a".into()], None, 9)
            .unwrap();
        assert_eq!(s.dictionary().unwrap(), ["a", "B"]);
        s.set_meta("k", "v").unwrap();
        assert_eq!(s.meta("k").unwrap().as_deref(), Some("v"));
        let r: rusqlite::Result<()> = s.in_tx(|s| {
            s.insert(&new("rolled back", 9))?;
            Err(rusqlite::Error::InvalidQuery)
        });
        assert!(r.is_err());
        assert_eq!(s.search("rolled", 10).unwrap().len(), 0);
    }

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn v1_database_migrates_keeping_words_and_order() {
        let dir = std::env::temp_dir().join(format!("dictap-mig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v1.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(&format!("{SCHEMA_V1} PRAGMA user_version = 1;"))
                .unwrap();
            for w in ["zebra", "Apple", "mango"] {
                c.execute("INSERT INTO dictionary (word) VALUES (?1)", [w])
                    .unwrap();
            }
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.dict_rev().unwrap(), 0);
        let (_, e) = s.dictionary_entries(100).unwrap();
        let got: Vec<_> = e.iter().map(|e| e.word.as_str()).collect();
        assert_eq!(
            got,
            ["mango", "Apple", "zebra"],
            "newest first, as inserted"
        );
        assert!(
            e.iter()
                .all(|e| e.source == "manual" && e.added_ms.is_none())
        );
        assert_eq!(s.active_vocabulary(2).unwrap(), ["mango", "Apple"]);
        // Opening again changes nothing.
        drop(s);
        assert_eq!(Store::open(&path).unwrap().dictionary().unwrap().len(), 3);
    }

    #[test]
    fn v2_database_gains_the_suggestions_table_and_keeps_its_words() {
        let dir = std::env::temp_dir().join(format!("dictap-mig3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v2.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(&format!("{SCHEMA_V1} {MIGRATE_V2}"))
                .unwrap();
            c.execute("INSERT INTO dictionary (word) VALUES ('Kubernetes')", [])
                .unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.dictionary().unwrap().len(), 1);
        assert!(s.suggestions().unwrap().is_empty());
        assert!(s.suggest("Orca", None, 5).unwrap());
    }

    #[test]
    fn a_suggestion_counts_sightings_and_skips_known_and_rejected_words() {
        let (s, _) = temp_store();
        assert!(s.suggest("Orca", Some("orka"), 10).unwrap());
        assert!(s.suggest("orca", None, 20).unwrap());
        assert!(s.suggest("Zed", None, 30).unwrap());
        let got = s.suggestions().unwrap();
        assert_eq!(got[0].word, "Orca");
        assert_eq!(got[0].count, 2);
        assert_eq!(got[0].heard.as_deref(), Some("orka"));
        assert_eq!((got[0].first_ms, got[0].last_ms), (10, 20));
        assert_eq!(got[1].word, "Zed");

        s.edit_dictionary(&words(&["Known"]), &[], 1).unwrap();
        assert!(
            !s.suggest("known", None, 40).unwrap(),
            "already in the dictionary"
        );
        s.reject_suggestions(&words(&["Zed"])).unwrap();
        assert!(
            !s.suggest("Zed", None, 50).unwrap(),
            "rejected stays rejected"
        );
        let left: Vec<_> = s
            .suggestions()
            .unwrap()
            .into_iter()
            .map(|g| g.word)
            .collect();
        assert_eq!(left, ["Orca"]);
    }

    #[test]
    fn accepting_adds_a_learned_word_and_bumps_the_revision() {
        let (s, _) = temp_store();
        s.edit_dictionary(&words(&["Manual"]), &[], 1).unwrap();
        s.suggest("Orca", None, 10).unwrap();
        let c = s.accept_suggestions(&words(&["orca", "Nope"]), 99).unwrap();
        assert_eq!(c.accepted, ["Orca"]);
        assert_eq!(c.not_found, ["Nope"]);
        assert_eq!(c.rev, 2);
        let (_, e) = s.dictionary_entries(100).unwrap();
        let orca = e.iter().find(|e| e.word == "Orca").unwrap();
        assert_eq!((orca.source.as_str(), orca.added_ms), ("learned", Some(99)));
        assert_eq!(
            e[0].word, "Manual",
            "manual words stay ahead of learned ones"
        );
        assert!(s.suggestions().unwrap().is_empty());
    }

    #[test]
    fn accepting_a_word_that_was_added_meanwhile_clears_it_without_a_new_revision() {
        let (s, _) = temp_store();
        s.suggest("Orca", None, 10).unwrap();
        s.edit_dictionary(&words(&["Orca"]), &[], 20).unwrap();
        let c = s.accept_suggestions(&words(&["Orca"]), 30).unwrap();
        assert_eq!((c.accepted.len(), c.exists.len(), c.rev), (0, 1, 1));
        assert!(s.suggestions().unwrap().is_empty());
    }

    #[test]
    fn rejecting_hides_a_word_without_touching_the_dictionary() {
        let (s, _) = temp_store();
        s.suggest("Orca", None, 10).unwrap();
        let c = s.reject_suggestions(&words(&["ORCA", "Nope"])).unwrap();
        assert_eq!(
            (c.rejected.as_slice(), c.not_found.as_slice()),
            (&["Orca".to_string()][..], &["Nope".to_string()][..])
        );
        assert_eq!(c.rev, 0);
        assert!(s.suggestions().unwrap().is_empty());
        assert!(s.dictionary().unwrap().is_empty());
        let again = s.reject_suggestions(&words(&["Orca"])).unwrap();
        assert_eq!(again.not_found, ["Orca"], "already rejected");
    }

    #[test]
    fn opening_a_current_database_does_not_wait_for_a_writer() {
        let (s, dir) = temp_store();
        s.edit_dictionary(&["Ayush".to_string()], &[], 1).unwrap();
        let writer = Connection::open(dir.join("t.db")).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let t = std::time::Instant::now();
        let reader = Store::open(&dir.join("t.db")).unwrap();
        assert_eq!(reader.dictionary().unwrap(), ["Ayush"]);
        assert!(t.elapsed() < std::time::Duration::from_millis(1500));
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn active_vocabulary_puts_learned_words_last_and_newest_first() {
        let (s, _) = temp_store();
        let c = &s.conn;
        for (w, src) in [
            ("m1", "manual"),
            ("l1", "learned"),
            ("i1", "import"),
            ("l2", "learned"),
            ("m2", "manual"),
        ] {
            c.execute(
                "INSERT INTO dictionary (word, source) VALUES (?1, ?2)",
                [w, src],
            )
            .unwrap();
        }
        assert_eq!(
            s.active_vocabulary(100).unwrap(),
            ["m2", "i1", "m1", "l2", "l1"]
        );
        assert_eq!(s.active_vocabulary(3).unwrap(), ["m2", "i1", "m1"]);
        let (_, e) = s.dictionary_entries(4).unwrap();
        assert_eq!(e.iter().filter(|e| e.active).count(), 4);
        assert!(!e[4].active);
    }

    #[test]
    fn a_stale_page_save_keeps_a_concurrent_add() {
        let (s, _) = temp_store();
        s.edit_dictionary(&words(&["a", "b"]), &[], 1).unwrap();
        // The page loaded [a, b]; the CLI then added c; the page now removes a and adds d.
        s.edit_dictionary(&words(&["c"]), &[], 2).unwrap();
        let ch = s
            .edit_dictionary(&words(&["d"]), &words(&["A"]), 3)
            .unwrap();
        assert_eq!(ch.removed, ["a"]);
        assert_eq!(ch.added, ["d"]);
        assert_eq!(s.dictionary().unwrap(), ["b", "c", "d"]);
        // Untouched words keep their time.
        let (_, e) = s.dictionary_entries(100).unwrap();
        assert_eq!(e.iter().find(|e| e.word == "b").unwrap().added_ms, Some(1));
    }

    #[test]
    fn dict_rev_bumps_on_every_change_and_only_then() {
        let (s, _) = temp_store();
        assert_eq!(s.dict_rev().unwrap(), 0);
        s.edit_dictionary(&words(&["a"]), &[], 1).unwrap();
        assert_eq!(s.dict_rev().unwrap(), 1);
        s.edit_dictionary(&words(&["A"]), &words(&["nope"]), 2)
            .unwrap();
        assert_eq!(s.dict_rev().unwrap(), 1, "nothing changed");
        s.edit_dictionary(&[], &words(&["a"]), 3).unwrap();
        assert_eq!(s.dict_rev().unwrap(), 2);
        s.replace_dictionary(&words(&["x", "y"]), Some(2), 4)
            .unwrap();
        assert_eq!(s.dict_rev().unwrap(), 3);
        s.add_words(&words(&["z"]), 5).unwrap();
        assert_eq!(s.dict_rev().unwrap(), 4);
        let (_, e) = s.dictionary_entries(100).unwrap();
        assert_eq!(e.iter().find(|e| e.word == "z").unwrap().source, "import");
    }

    #[test]
    fn replace_checks_the_revision_and_keeps_retained_words() {
        let (s, _) = temp_store();
        s.edit_dictionary(&words(&["keep", "drop"]), &[], 7)
            .unwrap();
        let err = s
            .replace_dictionary(&words(&["x"]), Some(0), 8)
            .unwrap_err();
        assert!(matches!(err, DictError::Conflict { current: 1 }));
        assert_eq!(s.dictionary().unwrap(), ["drop", "keep"]);
        let ch = s
            .replace_dictionary(&words(&["KEEP", "new"]), Some(1), 9)
            .unwrap();
        assert_eq!(ch.removed, ["drop"]);
        assert_eq!(ch.added, ["new"]);
        let (_, e) = s.dictionary_entries(100).unwrap();
        let keep = e.iter().find(|e| e.word == "keep").unwrap();
        assert_eq!(
            keep.added_ms,
            Some(7),
            "kept word keeps its casing and time"
        );
    }

    #[test]
    fn unusable_words_are_skipped() {
        assert_eq!(clean_word("  Ayush "), Some("Ayush"));
        assert_eq!(clean_word(""), None);
        assert_eq!(
            clean_word(
                "a
b"
            ),
            None
        );
        assert_eq!(clean_word(&"x".repeat(100)).map(str::len), Some(100));
        assert_eq!(clean_word(&"x".repeat(101)), None);
    }

    #[test]
    fn native_insert_is_once_and_never_overwrites() {
        let (s, _) = temp_store();
        let id = SessionId(1_700_000_000_000);
        let (a, fresh) = s.insert_dictation_once(id, &new("first", 5)).unwrap();
        assert!(fresh);
        let (b, fresh) = s.insert_dictation_once(id, &new("second", 5)).unwrap();
        assert!(!fresh);
        assert_eq!(a, b);
        assert_eq!(s.get(a).unwrap().unwrap().text, "first");
        assert_eq!(s.native_row(id).unwrap().unwrap().id, a);
        assert_eq!(s.max_native_session().unwrap(), 1_700_000_000_000);
        assert!(s.native_row(SessionId(3)).unwrap().is_none());
        assert!(
            s.insert_dictation_once(SessionId(u64::MAX), &new("x", 1))
                .is_err()
        );
    }

    #[test]
    fn audio_path_updates_are_guarded() {
        let (s, _) = temp_store();
        let (a, b) = (Path::new("a.wav"), Path::new("b.wav"));
        let (id, _) = s
            .insert_dictation_once(
                SessionId(9),
                &NewRow {
                    audio_path: Some("a.wav"),
                    ..new("t", 1)
                },
            )
            .unwrap();
        assert_eq!(s.row_for_audio(a).unwrap().unwrap().id, id);
        assert!(
            !s.set_audio_path(id, b, a).unwrap(),
            "expected path differs"
        );
        assert!(s.set_audio_path(id, a, b).unwrap());
        assert!(!s.clear_audio_if_matches(id, a).unwrap());
        assert!(s.clear_audio_if_matches(id, b).unwrap());
        assert!(s.link_audio_if_unset(id, a).unwrap());
        assert!(!s.link_audio_if_unset(id, b).unwrap(), "already linked");
    }

    #[test]
    fn delete_tombstones_audio_atomically() {
        let (mut s, _) = temp_store();
        let id = s
            .insert(&NewRow {
                audio_path: Some("failed/123.wav"),
                status: FAILED,
                ..new("", 1)
            })
            .unwrap();
        assert_eq!(s.delete(id).unwrap().as_deref(), Some("failed/123.wav"));
        assert_eq!(
            s.tombstones().unwrap(),
            [("123".to_string(), "failed/123.wav".to_string())]
        );
        s.clear_tombstone("123").unwrap();
        assert!(s.tombstones().unwrap().is_empty());
        let id = s
            .insert(&NewRow {
                audio_path: Some("failed/5.wav"),
                status: FAILED,
                ..new("", 1)
            })
            .unwrap();
        s.insert(&new("newer", 100)).unwrap();
        assert_eq!(s.delete_before(50).unwrap(), ["failed/5.wav"]);
        assert!(s.get(id).unwrap().is_none());
        assert_eq!(s.tombstones().unwrap().len(), 1);
    }

    #[test]
    fn retry_applies_only_to_the_audio_it_read() {
        let (mut s, _) = temp_store();
        let wav = Path::new("failed/7.wav");
        let id = s
            .insert(&NewRow {
                audio_path: Some("failed/7.wav"),
                status: FAILED,
                ..new("", 1)
            })
            .unwrap();
        assert!(!s.apply_retry(id, Path::new("other.wav"), "t", "m").unwrap());
        assert!(s.set_retry_error(id, wav, "offline").unwrap());
        assert!(s.apply_retry(id, wav, "hello", "m").unwrap());
        let r = s.get(id).unwrap().unwrap();
        assert_eq!(
            (r.text.as_str(), r.status.as_str(), r.model.as_deref()),
            ("hello", OK, Some("m"))
        );
        assert_eq!((r.error, r.audio_path), (None, None));
        assert_eq!(s.tombstones().unwrap().len(), 1, "file deletion is owed");
        assert!(!s.apply_retry(id, wav, "again", "m").unwrap());
        s.delete(id).unwrap();
        assert!(
            !s.apply_retry(id, wav, "late", "m").unwrap(),
            "no resurrection"
        );
    }

    #[test]
    fn late_text_never_overwrites() {
        let (s, _) = temp_store();
        let (id, _) = s
            .insert_dictation_once(
                SessionId(4),
                &NewRow {
                    status: FAILED,
                    error: Some("Cancelled"),
                    ..new("", 1)
                },
            )
            .unwrap();
        assert!(s.apply_late_text(id, "words", "m", None).unwrap());
        let r = s.get(id).unwrap().unwrap();
        assert_eq!((r.text.as_str(), r.status.as_str()), ("words", PROVISIONAL));
        assert!(!s.apply_late_text(id, "other", "m", None).unwrap());
        assert_eq!(s.get(id).unwrap().unwrap().text, "words");
    }
}
