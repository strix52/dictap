# 0003: Active vocabulary priority: manual words first

Status: accepted 2026-10-07. Replaces "recency prioritization".

## Context
dictap sends at most `MAX_VOCAB = 100` dictionary words with each dictation. That number is
our budget, not Gemini's limit: Live accepts up to 1,000 terms and recommends about 100 for
best results. Until now the words were read alphabetically and cut at 100, so once there were
more than 100 words, those late in the alphabet were silently dropped. Ordering purely by
recency would instead let learned words push out the user's own long-standing terms, and the
alphabetical UI would hide that it had happened.

## Decision
- The dictionary records `source` (`manual`, `import`, `learned`) and `added_ms` (NULL for
  rows that predate the column; no times are invented).
- Active vocabulary: manual and imported words first, then learned words, newest first
  within each group (by `rowid`, which already reflects insertion order), limited to
  `MAX_VOCAB`.
- Adding a word that already exists changes nothing: no reordering.
- The Dictionary page shows how many words exist and how many are sent.

## Consequences
The user's own words are never displaced by learned ones. If manual words alone exceed the
budget, the oldest manual words drop out, and the page makes that visible. Raising the
budget toward Gemini's 1,000 is a separate, measurable decision.
