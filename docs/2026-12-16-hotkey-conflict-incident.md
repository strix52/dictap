# Dictap incident on 2026-12-16: hotkey taken by Wispr Flow

Wispr Flow took Dictap's hotkeys. Ctrl+Win needed about three presses to start a dictation. A second Ctrl+Win did not stop it, and Escape did not discard it. Uninstalling Wispr Flow fixed both. Dictap's code and installed binary had not changed.

## Cause

Wispr Flow 1.6.1834 was installed on 2026-12-15 at 14:33 IST and started from a Startup shortcut. It was never set up, but its defaults in `%APPDATA%\Wispr Flow\config.json` still bound the same keys:

```json
"shortcuts": {"27": "dismiss", "162+91": "ptt", ...}
```

`162+91` is Left Ctrl + Left Win (push-to-talk). `27` is Escape. Dictap uses the same chord to toggle and the same key to discard.

Both apps read keys through a `WH_KEYBOARD_LL` hook. Windows calls the most recently installed hook first, and that hook can swallow a key. On 2026-12-16 Dictap started at 09:32:43 and Wispr Flow at 09:33:03, so Wispr Flow saw each key first. Dictap got only some presses. The startup order changes between boots, so the symptom came and went.

## Evidence

- The installed `dictap.exe` was unchanged since 2026-10-07 13:44, and the repo had no commits after `a620b69` (2026-10-07).
- The system was not slow: CPU was about 13%, 5 GB RAM was free, and the Dictap process responded.
- The log showed no discards today until Wispr Flow was removed. At 09:52:58 Escape logged `dictation discarded` again.
- PowerToys Keyboard Manager remaps Ctrl+Alt+Left/Right/D. Those remaps date from July and were not the cause.

## Fix

1. Quit every `Wispr Flow` process.
2. Run `%LOCALAPPDATA%\WisprFlow\Update.exe --uninstall`.
3. Delete `Wispr Flow.lnk` from `%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup`. The uninstaller left it behind.

Dictap did not need a restart.

## If the hotkey misbehaves again

1. Check whether any other dictation, launcher or hotkey app is running. Look for Wispr Flow, PowerToys, AutoHotkey, or any app installed recently.
2. Read that app's config for Ctrl+Win (`162+91`, `LCtrl+LWin`) or Escape (`27`). An app can claim keys by default before you set it up.
3. Test by quitting the suspect app. If that fixes it, change the app's binding or remove it.
4. Restarting Dictap after the other app puts Dictap's hook first again. This is only a stopgap.

## Not related: same-day silent recordings

Some dictations on 2026-12-16 failed with `unrecognized response (missing steps)`. Those WAV files held near-silence (peak 8 of 32,767). Gemini returned a completed interaction with zero output tokens, which matched that input. The hotkey fault and this audio fault are separate problems. The user confirmed transcription worked after the fix.

The 2026-12-15 failures before 14:28 were also separate. The microphone failed with `RPC_E_CHANGED_MODE` (see [2026-12-15-live-transcription-incident.md](2026-12-15-live-transcription-incident.md)). The hotkey worked then.
