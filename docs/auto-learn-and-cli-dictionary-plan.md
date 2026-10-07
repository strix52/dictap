# Plan: Dictionary Priority, Agent CLI, Correction Suggestions, and Escape to Cancel

Revised 2026-10-07 after two adversarial reviews (Claude and Codex; Codex's report is
`docs/auto-learn-and-cli-plan-adversarial-review.md`). This replaces the first draft, which
learned words automatically from target-app edits.

## What changed from the first draft, and why

| First draft | Now | Reason |
|---|---|---|
| Auto-learn writes words straight into the dictionary, default on | Edits only produce **suggestions**; nothing reaches Gemini until accepted. Observation is opt-in and comes last, after a feasibility spike | An edit can't be told apart from a change of mind ("tea → coffee"), a typo ("Ayushh"), or autocorrect. Learned junk biases every later dictation until someone cleans it up |
| Watcher stops at the first change | Evaluates only a settled value | The first sample is usually mid-word ("Ayu") |
| Active vocabulary = 100 most recent | Words you added first, then learned words, newest first within each | Recency lets a week of pickups push out day-one terms, and nobody sees it happen |
| "Gemini accepts 100 words" | Gemini Live accepts up to 1,000 and recommends about 100. `MAX_VOCAB = 100` is our own budget | Google's Live transcription docs |
| CLI notifies the GUI over IPC | IPC only refreshes an open Dictionary page. The real fix is that the page saves only its own adds and removes | Core already reads the dictionary at the start of each dictation. The page's whole-list save could silently undo CLI changes |
| — | **Escape cancels a dictation and keeps nothing** | Requested 2026-10-07; this pass |

ADRs: [0001](adr/0001-post-paste-uia-observation.md) ·
[0002](adr/0002-correction-suggestions.md) ·
[0003](adr/0003-active-vocabulary-priority.md) ·
[0004](adr/0004-cli-dictionary-access.md) ·
[0005](adr/0005-escape-discards-dictation.md). Glossary: [`CONTEXT.md`](../CONTEXT.md).

## Order of work

1. **Escape to cancel** (this pass).
2. **Dictionary priority and safe saving.**
3. **`dictap dict` CLI.**
4. **Add a word by hand, quickly.**
5. **Suggestions plus the UIA spike.** Opt-in. Whether it ships depends on the measurements.

Each phase is shippable on its own. After phase 3 we use it for a while and then decide on
phases 4 and 5.

---

## Phase 1: Escape to cancel

**Behaviour.** While a dictation is starting, recording or transcribing, pressing Escape
(with no Ctrl, Alt or Win held) ends it:

- the microphone stops and the Live or batch requests are cancelled;
- nothing is pasted and nothing is put on the clipboard;
- no history row is written;
- the spool WAV is deleted once the capture thread and any fallback batch request have let
  go of it;
- the HUD shows "Cancelled" briefly.

When dictap is idle, Escape passes through untouched. While a dictation is active, the
Escape press (down and up) is swallowed so it doesn't also close a dialog in the app being
dictated into. Ctrl+Shift+Esc and other modified Escapes always pass through.

The existing press-twice-while-transcribing gesture stays. It still saves the audio to
history for Retry; Escape is the "throw it away" path.

**Implementation.**
- `event.rs`: `Event::Cancel`.
- `win/hook.rs`: an `ESCAPE` `AtomicBool` the core sets. When it's set and an unmodified
  physical `VK_ESCAPE` goes down, post `WM_APP_CANCEL` and swallow the down and its
  matching up. The callback stays allocation-free.
- `win/ipc.rs`: `WM_APP_CANCEL` → `Event::Cancel`.
- `core.rs`:
  - `Effect::EscapeArmed(bool)`, synced like the tray (on when state ≠ Idle).
  - `discard()` handles Starting (existing `cancel_start`), Recording (stop capture, cancel
    workers, revoke delivery, mark for deletion), and Finishing (revoke and cancel; delete
    now if the capture is terminal and no fallback batch request is reading the WAV,
    otherwise mark).
  - The deletion of a session marked in `discard` happens in `capture_finished` and in
    `batch_done` (fallback), whichever comes last.
- **Known gap:** if dictap crashes between cancel and deletion, startup recovery turns the
  leftover WAV into a history row. That's acceptable; a crash already falls back to "keep".

**Tests (core state machine):** Escape during starting, recording, transcribing with the
capture still running, transcribing after the capture finished, and transcribing with a
fallback batch running. Each must leave no row, no WAV, and no paste. Plus: late Live and
batch results for a discarded session are ignored, and Escape while idle does nothing.

---

## Phase 2: Dictionary priority and safe saving

**Schema v2** (`store.rs`, migrated in one transaction under `user_version`):
- `dictionary.source TEXT NOT NULL DEFAULT 'manual'`: `manual` | `import` | `learned`.
  Existing rows become `manual`, or `import` where the OpenWhispr importer added them, if
  that can be told apart; otherwise `manual`.
- `dictionary.added_ms INTEGER` (nullable; existing rows stay NULL, with no invented
  times). Every new insert sets it explicitly.
- Insertion order is the existing `rowid`, which already preserves the order words were
  added in. Ordering uses `rowid`, so no backfill is needed.
- `meta.dict_rev`: an integer bumped in the same transaction as every dictionary write
  (UI, CLI, importer, learning).

**Active vocabulary** (`store.active_vocabulary(MAX_VOCAB)`):
```sql
SELECT word FROM dictionary
ORDER BY (source = 'learned'), rowid DESC
LIMIT ?1
```
Manual and imported words come first, newest first; learned words fill what's left.
`core.rs` uses this instead of the alphabetical `dictionary()` when building a
`Dictation`. Keep `MAX_VOCAB = 100` and fix its comment and the ADR to say it's our budget,
not Gemini's limit.

**Safe saving from the Dictionary page:**
- Replace `Action::SetDictionary(Vec<String>)` with
  `Action::EditDictionary { added, removed }`, computed in `win/app.rs` against the list as
  it was loaded. Untouched words keep their source, timestamp and position. Concurrent CLI
  changes merge instead of being overwritten.
- Remove `set_dictionary` from the UI path. Keep a revision-checked `replace_dictionary`
  for the CLI.
- The page subtitle shows "N words · 100 sent to Gemini" once N > 100. Words outside the
  active set appear dimmed or are listed separately; pick whichever is simpler in the
  existing edit-box UI.
- The page reloads on `WM_APP_DICTIONARY_CHANGED` only when the edit box isn't dirty.

**Tests:**
- Migration from a v1 database keeps every word and its order.
- Active order with mixed sources.
- A stale page save after a concurrent add keeps the add.
- `dict_rev` increments on every write.

---

## Phase 3: `dictap dict` CLI

Dispatched at the top of `main()`, **before** `install::handle_args()`, `install::offer()`
and the single-instance mutex. It never opens UI.

| Command | Effect |
|---|---|
| `dictap dict list [--json]` | Plain text: one word per line, in active order. JSON: `{"rev":N,"words":[{"word","source","added_ms","active"}]}` |
| `dictap dict add <word>...` | Inserts as `manual`; existing words are left as they are (no reordering). Prints what was added |
| `dictap dict remove <word>...` | Deletes; prints what was removed and which weren't found |
| `dictap dict set [--expect-rev N] [--allow-empty] (<word>... \| -)` | Replaces the whole list. Reads stdin only with an explicit `-`. Refuses an empty result without `--allow-empty`. With `--expect-rev`, fails with exit 3 if the list changed. Kept words keep their metadata. Prints removed words so the transcript has a backup |

No `clear` (use `set --allow-empty`).

- Exit codes: 0 ok, 1 usage, 2 database error or busy, 3 revision conflict.
- Errors go to stderr. Output is UTF-8.
- Output: if stdout is already a pipe or file (an agent subprocess), write to it directly.
  Otherwise `AttachConsole(ATTACH_PARENT_PROCESS)`. Document that from an interactive
  cmd/PowerShell prompt, a GUI-subsystem exe doesn't make the shell wait. Agents capture
  pipes, so they're unaffected. Add a console shim exe later only if needed.
- Database: same `Store::open` path and migration, `busy_timeout(2s)`, one transaction per
  command. A missing DB is created, since the migration already handles that.
- After a successful write, post `WM_APP_DICTIONARY_CHANGED` to `dictap.ipc` if the window
  exists. This is best effort.
- Words: trimmed, 1–100 characters, no control characters. Multi-word phrases are allowed
  as one quoted argument.
- Documented in the README via `tech-copy`.

**Tests:** argument parsing (pure), each command against a temp DB, the empty-stdin refusal,
the revision conflict, and running the release exe through a pipe while checking stdout and
the exit code.

---

## Phase 4: Add a word by hand, quickly

Two routes, both explicit, so precision isn't a concern:

- **Add-selection chord** (Settings, **unassigned by default**). It copies the current
  selection using the existing private clipboard lease and restore in `paste.rs` and
  `clipboard.rs`, trims it, validates it as a word, adds it as `manual`, and shows
  "Added: Ayush" on the HUD. Don't default to Ctrl+Win+D: Windows already uses it for a
  new virtual desktop.
- **History page:** a right-click on a history entry, then "Add word…", prefilled with the
  selected text.

Ship whichever takes less code first, then try it in real editors before adding the other.

---

## Phase 5: Correction suggestions plus the UIA spike (opt-in experiment)

### 5a. Suggestions storage and CLI
- Table `suggestions(word PRIMARY KEY COLLATE NOCASE, heard TEXT, count INTEGER,
  first_ms, last_ms, status TEXT)`. `status` is `pending` | `rejected`. Accepting a
  suggestion moves the word into `dictionary` with `source='learned'`.
- Suggestions are **never** sent to Gemini.
- CLI: `dictap dict suggestions [--json]`, `dictap dict accept <word>...`,
  `dictap dict reject <word>...`. Rejected words are never suggested again.
- Dictionary page: a short "Suggested" list with Add and Dismiss.

### 5b. UIA feasibility spike (separate, debug-only `--uia-probe` mode)
Before any of this goes into the dictation path, measure the following targets: Notepad,
Word, an Edge `<textarea>` and `contenteditable`, the user's Electron editor and chat app,
Windows Terminal (expected: skip), a password field (expected: skip), and an elevated
window (expected: skip).

Things to measure in each:
- whether the exact edit control and paste span can be pinned down;
- cold and warm read time;
- CPU and memory of the target app with and without the reads;
- focus side effects;
- behaviour when the control is destroyed;
- recovery when the target app is hung (with connection and transaction timeouts set);
- IME composition, undo, and large documents.

### 5c. The watcher (implemented in `src/learn.rs` and `src/win/uia_watch.rs`)
- Off by default (`learn_corrections`). The worker thread isn't created until the first
  dictation after the setting is turned on.
- One MTA worker thread, with 1.5 s UIA connection and transaction timeouts. It's handed
  (session, pasted text, window, process id). A new dictation flushes the previous watch (its
  latest findings are still reported once); lock, suspend, quit and turning the setting off
  abandon it. Stale results are dropped by session id.
- Bind when the paste has been sent: the target window must still be in front, and the focused
  element must belong to the target's process and not be a password field. Use the focused
  element if it has a Text or Value pattern and reads within 64 KB. Otherwise walk up at most
  12 levels to a Document or `TermControl` with a Text pattern (256 KB cap). Terminals are
  included.
- Anchor on the pasted text: its word tokens (whitespace-normalised) must occur exactly once in
  the first read. Otherwise skip. Three words of context on each side delimit the region later.
- Read again only after the user has typed (the keyboard hook counts non-injected key-downs
  without recording them) and 1.5 s of quiet: at most 10 reads in 20 s. If focus has left the
  target, wait instead of reading. A read failure or a field over its cap ends the watch.
- Diff the region against the pasted words: common prefix and suffix trimmed, then LCS when both
  middles are at most 200 tokens. Keep hunks of 1–3 words on both sides, at most 3 pairs per
  dictation. Tokens keep internal punctuation (`Node.js`, `C++`).
- Drop replacements that are all-lowercase common words (`src/learn_words.txt`, about 1k
  words), strings with no letters, and strings under 2 characters. This only filters; it
  doesn't decide what's correct.
- A pair becomes or bumps a pending suggestion; the HUD says "Suggested: X, Y". Nothing is added
  to the dictionary automatically.
- Never log or store field text. Only the suggested word and the heard word are kept; logs carry
  reasons and counts.

**Decision after a week of use:** if suggestion precision is low or target-app cost is
noticeable, remove the watcher and keep phases 1–4.
