# 0002: Observed corrections become suggestions, not dictionary words

Status: removed 2026-12-16. Its only source, the correction watcher (ADR 0001), was off by
default and unused, so suggestions and `dictap dict suggestions|accept|reject` were deleted.
The `suggestions` table stays in existing databases, unread. Accepted 2026-10-07; replaced
"loose substitution filtering", which auto-learned any single-word substitution of 3+
characters that wasn't a common word.

## Context
From the before and after text alone, a recognition fix ("Irish" → "Ayush") looks the same
as a change of mind ("tea" → "coffee"), a typo in the fix ("Ayushh"), or the target app's
autocorrect. No edit-distance rule or stop list separates them. The previous rule also
rejected the most important case: a one-word dictation corrected is a 100 % change.

A wrong learned word is not harmless. It biases every later dictation until someone removes
it.

## Decision
- Observed substitutions (1→1, n→1, 1→n, up to 3 words) become **pending suggestions**,
  stored apart from the dictionary and never sent to Gemini.
- A suggestion becomes a dictionary word (`source = learned`) only when the user accepts it
  (Dictionary page or HUD) or an agent accepts it through `dictap dict accept`.
- Rejected words are never suggested again.
- Filters (common lowercase words dropped, internal punctuation kept, how often the same
  correction repeats) only rank and prune suggestions. They never decide on their own.

## Consequences
Learning takes one extra confirmation. In return, nothing reaches the active vocabulary
without a human or agent decision, and a bad heuristic costs a dismissed suggestion rather
than worse transcription.
