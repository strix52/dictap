# Dictap incident on 2026-12-15

Dictap 0.1.2 hit a Windows microphone initialization error, then recovered after a restart. Gemini Live remained intermittent after capture recovered. In one run, Dictap pasted an unconfirmed result about 27 seconds after the user stopped speaking.

## Environment and evidence

- Installed executable `%LOCALAPPDATA%\Programs\dictap\dictap.exe`. Startup logged version `0.1.2`. The executable SHA-256 was `6E9DBE6EC9AC5FF4192C9910CE9CFD8483018617BB6C839FAF52BEA451FB7D38`.
- Source checkout `D:\hobby\gemdict` for `strix52/dictap`. The `v0.1.2` tag is `0faefa4`. The local branch was at `a620b69`, with changes since that tag. The installed binary was identified by its startup version and hash.
- Local evidence lives in `%LOCALAPPDATA%\dictap\dictap.log`. Search by the session IDs below if line numbers shift. Check `dictap.log.old` if the log rotates.
- Windows listed `Microphone (Audiocular D07)` and `Microphone Array (Intel® Smart Sound Technology for Digital Microphones)` as present with status `OK`. The capture log shows format and duration, but does not identify which microphone Dictap used.

## Timeline

Times are local IST (UTC+05:30). Post-stop timings use the wall-clock timestamps on the stop, result, and paste records.

| Time | Session or row | Evidence |
| --- | --- | --- |
| Before 14:28 | Sessions `1797324889839`, `1797324893225`, `1797324901439`, `1797324907653`, `1797325044828` | Capture recorded 0 ms with `audio Absent`. Exact error appears below. |
| 14:28:14 | Startup | Restarted the installed executable. The new process responded, and the user confirmed dictation worked again. |
| 14:28:34 | `1797325110964`, row 3248 | Live failed after a reported 3,000 ms with `Can't reach Gemini. Check your connection.` Capture finalized 3,660 ms with zero drops. Batch returned 35 chars about 6.5 s after Stop. |
| 14:28–14:29 | Rows 3249 and 3250 | Capture finalized with zero drops. Live returned unconfirmed text about 0.46 s and 1.95 s after Stop, respectively. Both rows were provisional. |
| 14:29:31–14:29:58 | `1797325156985`, row 3251 | Capture finalized 13,760 ms with zero drops and `problem None`. Live returned 67 chars with `Live transcript not confirmed complete` 26.73 s after capture finalized. Dictap saved a provisional row and logged a paste attempt 27.35 s after Stop. The log has no batch fallback for this session. |
| 14:30:14–14:30:47 | `1797325203556` | Live failed after a reported 10,461 ms with `Gemini error: handshake: WebSocket protocol error: Handshake not finished`. Capture finalized 22,930 ms with zero drops. Dictap started batch fallback, logged a discard, then the batch worker logged `Offline`. |
| 14:33 | Rows 3252–3254 | Dictap resumed returning text. It finalized capture with zero drops and attempted each paste about 0.99–1.78 s after Stop. All three results remained provisional. |

Exact microphone error:

```text
Microphone config: Failed to get audio client: Cannot change thread mode after it is set. (os error -2147417850)
```

## Findings and limits

- The microphone error is Windows COM `RPC_E_CHANGED_MODE`. The restart restored capture at 48 kHz, mono, F32. The logs do not show which call or thread first set the incompatible COM mode. [Microsoft COM reference](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-coinitializeex) · [CPAL report with matching error](https://github.com/RustAudio/cpal/issues/1402)
- The Live timeout, failed WebSocket handshake, and batch `Offline` result establish intermittent trouble reaching or using Gemini. The logs do not identify the failing network hop or establish a Google-side outage.
- The user reported delayed overlay text and missing last words. Row 3251 is the strongest log match. Its local capture finished without reported drops, and Dictap attempted to paste a short, unconfirmed transcript. The logs do not record the spoken words, first overlay update, or which frames reached Gemini.
- The provisional result is an existing policy. In `v0.1.2`, `Failure::Unconfirmed` skips the warning and does not request batch fallback when Live returns text. The core test `unconfirmed_live_text_is_saved_provisionally_pasted_and_keeps_audio` checks that Dictap pastes and retains audio for Retry. Earlier sessions also logged provisional results. That label alone cannot identify a truncated transcript.

## Next steps

1. Compare `v0.1.2` with the current checkout before changing behavior. Start with [capture.rs](../src/capture.rs), [live.rs](../src/gemini/live.rs), [protocol.rs](../src/gemini/protocol.rs), [outcome.rs](../src/outcome.rs), and [core.rs](../src/core.rs).
2. Trace Live setup, first transcript, queue drain, end-of-audio flush, final wait, and socket close. Compare these timings with the 26.73 s gap in row 3251. The release source starts its 3 s final wait after the end marker is accepted and pending output clears.
3. Reproduce with a known phrase and a distinct ending. Check whether that ending reaches the local recording, the Live result, and a batch Retry of the same audio. If row 3251 remains in history, verify its audio is still retained before attempting Retry.
4. Test slow setup, a stalled socket, and a missing final fragment. Evaluate when Dictap should attempt batch fallback or warn before pasting an unconfirmed result.
5. Investigate the microphone failure separately. Record the capture thread's COM setup and check the CPAL issue against the installed build's dependency version before applying a fix.
