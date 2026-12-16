# dictap

Small, cloud-only native Windows dictation tool that types speech at the cursor.

## Language

**Dictation**:
A single user speech session, from hotkey press to text insertion.
_Avoid_: Recording, voice note, transcription job

**Discard**:
Ending the active dictation with Escape so that nothing is pasted, saved to history, or kept on disk.
_Avoid_: Abort, abandon (abandon keeps the audio for Retry)

**Custom Dictionary**:
User-defined words (names, jargon, technical terms) sent to Gemini as vocabulary hints.
_Avoid_: Vocab list, glossary, user dictionary

**Source**:
Where a dictionary word came from: `manual` (typed in the app, added with the add-word shortcut, or added through the CLI). Older databases may also hold `import` (OpenWhispr) and `learned` rows from removed features; dictap still sends them.
_Avoid_: Origin, provenance flag

**Vocabulary Budget**:
The most dictionary words dictap sends per dictation (`MAX_VOCAB`, 100). It is dictap's choice; Gemini Live accepts up to 1,000.
_Avoid_: Gemini limit, API cap

**Active Vocabulary**:
The dictionary words actually sent: manual and imported words first, then any older learned words, newest first within each group, up to the vocabulary budget.
_Avoid_: Working set, vocabulary slice, prompt payload

**Dictionary Revision**:
A counter bumped by every dictionary write, used to detect that the list changed underneath a whole-list replace.
_Avoid_: Version, etag

**Pasted Transcript**:
The final recognized text injected into the foreground application.
_Avoid_: Pasted text, original text, dictation output

**CLI Dictionary Commands**:
`dictap dict list|add|remove|set`, for agents and scripts to inspect and curate the dictionary.
_Avoid_: Admin CLI, dictionary API, console mode
