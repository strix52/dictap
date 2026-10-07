# 0005: Escape discards the active dictation

Status: accepted 2026-10-07.

## Context
There was no way to throw away a dictation mid-sentence. Pressing the hotkey a second time
stops and transcribes; cancelling while transcribing took two more presses and still saved
the audio to history for Retry. A user who changes their mind wants it gone.

## Decision
While a dictation is starting, recording or transcribing, an unmodified physical Escape
press cancels it:
- capture and the provider requests stop;
- nothing is pasted or copied;
- no history row is written;
- the spool WAV is deleted once nothing still holds it.

The keyboard hook swallows that Escape (down and up) so it doesn't also act in the
foreground app. When dictap is idle, or a modifier is held, Escape passes through untouched.
The existing press-twice cancel keeps its save-for-Retry behaviour.

## Consequences
Escape during a dictation no longer reaches the foreground app. If dictap crashes between the
cancel and the deletion, startup recovery keeps the WAV as a history row, the same as after
any crash.
