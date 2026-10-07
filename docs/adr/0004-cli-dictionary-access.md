# 0004: CLI dictionary access for agents and scripts

Status: accepted 2026-10-07 (revised).

## Context
The user wants coding agents to inspect and curate the dictionary. The release exe uses the
Windows GUI subsystem. The running app holds a SQLite connection in WAL mode with a 2 s busy
timeout. Core reads the dictionary when each dictation starts, so it needs no notification.
The Dictionary page, however, used to save its whole list, which could undo a CLI change made
while it was open.

## Decision
- `dictap dict list [--json] | add | remove | set [--expect-rev N] [--allow-empty] (words | -)`
  is dispatched first in `main()`, before install handling and the single-instance mutex. It
  never opens UI.
- Writes run in one transaction and bump `meta.dict_rev`. `set` reads stdin only with `-`,
  refuses an empty result unless `--allow-empty` is given, keeps the metadata of retained
  words, and prints what it removed.
- Exit codes: 0 ok, 1 usage, 2 database, 3 revision conflict. Errors go to stderr. Output is
  UTF-8. JSON output gives each word's `source`, `added_ms` and whether it's `active`.
- When stdout is a pipe or file, the CLI writes to it directly. Otherwise it attaches to the
  parent console. Interactive shells don't wait for GUI-subsystem exes; this is documented,
  and a console shim is deferred.
- The Dictionary page saves only its own adds and removes. After a CLI write,
  `WM_APP_DICTIONARY_CHANGED` refreshes the page if it isn't dirty. That message is best
  effort and not needed for correctness.

## Consequences
Agents get a pipe-safe, scriptable interface. CLI and UI edits merge rather than overwrite
each other.
