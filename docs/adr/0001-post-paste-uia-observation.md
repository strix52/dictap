# 0001: Post-paste observation via Windows UI Automation (opt-in experiment)

Status: implemented, off by default. Cost on Chromium and Electron targets is being measured; it ships off regardless. Revised 2026-10-07.

dictap may read the text field it just pasted into, for up to 20 seconds, to notice when the
user corrects a misrecognized word. What it notices becomes a suggestion (ADR 0002), never a
dictionary entry. The setting is off by default.

## Context
Users fix misheard names in place in the target app. Seeing those fixes means reading another
app's text, which dictap otherwise never does. Global keylogging was rejected as invasive and
unreliable. An explicit add action (plan phase 4) covers the need without reading foreign
text, so observation is a convenience on top of it, not the main path.

UI Automation isn't free in the target process: the provider does work on every query, and
Chromium and Electron build accessibility state when asked for text. Calls are cross-process
COM and can block if the target's UI thread is busy.

## Decision
- Off by default, and the setting says what it reads.
- A debug-only probe measured support, cost and failure behaviour first. The feature stays
  only if those numbers hold up.
- One MTA worker with 1.5 s UIA connection and transaction timeouts, created on first use.
- Bind after the paste is sent, to the focused element of the target process. The pasted text
  must occur exactly once in it; that match is the anchor.
- Skipped: password fields, focus in another process, dictap's own windows, fields over the
  size caps (64 KB focused, 256 KB Document or terminal). Terminals are included.
- Re-read only after the user has typed and 1.5 s of quiet, at most 10 reads in 20 s. Compare
  the region around the anchor, never the whole field.
- Stale results are dropped by session id. Field text is never logged or stored.

## Consequences
dictap stays at zero idle cost in its own process. The target app's cost is measured rather
than assumed. If the spike fails, nothing ships.
