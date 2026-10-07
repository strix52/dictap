<p align="center">
  <img src="docs/images/banner.png" alt="dictap: Tap a key. Talk. Text lands at your cursor." width="100%">
</p>

<p align="center">
  <a href="https://github.com/strix52/dictap/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/strix52/dictap?style=flat-square&color=6366f1"></a>
  <img alt="Windows 10 and 11" src="https://img.shields.io/badge/Windows-10%20%7C%2011-0f172a?style=flat-square&logo=windows">
  <img alt="2.2 MB" src="https://img.shields.io/badge/download-2.2%20MB-ef4444?style=flat-square">
  <img alt="Written in Rust" src="https://img.shields.io/badge/Rust-plain%20Win32-f97316?style=flat-square&logo=rust">
  <a href="LICENSE"><img alt="MIT license" src="https://img.shields.io/badge/license-MIT-22c55e?style=flat-square"></a>
</p>

<p align="center">
  Press <kbd>Ctrl</kbd> + <kbd>Win</kbd>, talk, press it again. The text is pasted wherever your cursor is.<br>
  Transcription runs on a cloud API with your own key. The app itself is one 2.2 MB exe.
</p>

<p align="center">
  <a href="https://github.com/strix52/dictap/releases/latest/download/dictap.exe"><b>⬇ Download dictap.exe</b></a>
  &nbsp;·&nbsp;
  <a href="#quick-start">Quick start</a>
  &nbsp;·&nbsp;
  <a href="#scope">Scope</a>
  &nbsp;·&nbsp;
  <a href="#privacy">Privacy</a>
</p>

<p align="center">
  <a href="docs/media/dictap-promo.mp4"><img src="docs/images/promo.webp" alt="36-second dictap film: press Ctrl + Win, talk, and the text is pasted at your cursor" width="800"></a><br>
  <sub><a href="docs/media/dictap-promo.mp4">▶ Full 36 s film with sound (MP4, 6.4 MB)</a></sub>
</p>

<p align="center">
  <img src="docs/images/demo.gif" alt="The dictap overlay showing a live transcript while someone speaks" width="760">
</p>

## Scope

dictap does one job: send your voice to a speech-to-text API and type the result. It has no local models and won't get them. Future versions may add other API providers, but the design assumes transcription happens online.

That narrow scope is why it's small. With no model runtime or browser engine to ship, it uses about 15 MB of RAM and no CPU while it waits for the hotkey.

We built it after using [OpenWhispr](https://github.com/OpenWhispr/openwhispr) only for cloud transcription. OpenWhispr does much more: local Whisper models, many providers, macOS and Linux, AI features. If you need any of that, use OpenWhispr. If cloud dictation on Windows is all you use, dictap covers it in a fraction of the footprint.

## Features

- **Live transcript.** Words show in a small overlay as you speak. Audio streams to Gemini Live; if the stream fails, the recording is uploaded instead.
- **History with Retry.** Each dictation is saved locally before it's pasted. Failed recordings are kept and can be retried with one click.
- **Copy last transcription** from the tray menu if the text did not reach your text box.
- **Clipboard left alone.** dictap pastes via the clipboard, then restores what was there when it safely can (best effort; if the clipboard changed meanwhile, your newer copy wins). Dictated text is kept out of <kbd>Win</kbd> + <kbd>V</kbd> history and cloud clipboard.
- **Custom dictionary** for names and jargon (`Kubernetes`, `PostgreSQL`). dictap sends up to 100 words per dictation, newest first. Edit it in the app or with [`dictap dict`](#dictionary-from-the-command-line). To add a word you're looking at, select it in any app and press the [add-word shortcut](#add-a-word-from-a-selection).
- **Cancel** a slow transcription by pressing the hotkey twice. A countdown warns you before the 9:45 recording limit.
- **API key in Windows Credential Manager**, not in a file.
- **Per-user install, no admin.** Start menu entry (so Start search and Raycast find it), start with Windows, uninstall from Settings › Apps.
- **OpenWhispr import** of history, dictionary and API key, read-only.

<p align="center">
  <img src="docs/images/history.png" alt="History page: past dictations grouped by day, with the selected one shown in full and a Copy button" width="820">
</p>

<table>
<tr>
<td width="50%"><img src="docs/images/dictionary.png" alt="Dictionary page: one word per line"></td>
<td width="50%"><img src="docs/images/settings.png" alt="Settings page: shortcut, language, sounds, history retention, start with Windows and API key"></td>
</tr>
</table>

## Quick start

1. Download [`dictap.exe`](https://github.com/strix52/dictap/releases/latest/download/dictap.exe) and run it. The exe isn't code-signed yet, so SmartScreen may block it: click **More info › Run anyway**, or [build it yourself](#build-from-source).
2. Choose **Yes** to install. It goes to `%LOCALAPPDATA%\Programs\dictap` and starts.
3. In Settings, paste a Gemini API key from [Google AI Studio](https://aistudio.google.com/apikey) and click **Save**.
4. Click into a text box, press <kbd>Ctrl</kbd> + <kbd>Win</kbd>, talk, press it again.

dictap runs in the tray. Choose **No** at the install prompt, or pass `--portable`, to run it without installing.

**Update:** run the new `dictap.exe`; it replaces the installed copy and keeps your data.
**Uninstall:** Settings › Apps › Installed apps › dictap. It asks whether to keep your history and key.

## Add a word from a selection

Set a shortcut under Settings › Dictation › Add word shortcut, for example <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>D</kbd>. It is off until you set one, and it needs a key as well as modifiers.

Select a word or short phrase in any app and press the shortcut. dictap sends <kbd>Ctrl</kbd> + <kbd>C</kbd> to the window in front, reads the copied text, puts your previous clipboard back, and adds the text to the dictionary. The overlay says `Added to the dictionary: <word>`, or `Already in the dictionary: <word>`.

- It refuses a selection that is empty, longer than 100 characters, or spans lines.
- It does nothing during a dictation or a paste, in dictap's own windows, in terminals (where <kbd>Ctrl</kbd> + <kbd>C</kbd> would interrupt the running program), or in windows running as administrator.
- The copy is an ordinary <kbd>Ctrl</kbd> + <kbd>C</kbd>, so Windows clipboard history (<kbd>Win</kbd> + <kbd>V</kbd>) records the selected text. dictap never writes it to its log.

## Dictionary from the command line

`dictap dict` reads and edits the dictionary without opening a window, so scripts and coding agents can curate it. It talks to the same database as the app and works whether or not dictap is running; a running app refreshes its Dictionary page.

```powershell
dictap dict list [--json]
dictap dict add Kubernetes "Jane Doe"
dictap dict remove Kubernetes
dictap dict set --expect-rev 12 PostgreSQL Ayush     # replace the whole list
Get-Content words.txt | dictap dict set -             # one word per line from stdin
dictap dict suggestions [--json]                      # words dictap proposes
dictap dict accept Kubernetes
dictap dict reject Kubernetes
```

- `list` prints one word per line, in the order dictap sends them. `--json` returns `{"rev":N,"budget":100,"words":[{"word","source","added_ms","active"}]}`. `budget` is how many words dictap sends per dictation, and `active` is false for words past it.
- `add`, `remove` and `set` print one line per change (`added`, `exists`, `removed`, `not found`) and end with `rev N`, the revision after that write. A word repeated in one command is reported once. `set` also lists what it removed, so the output doubles as a backup.
- Add `--json` to `add`, `remove` or `set` for `{"rev":N,"added":[],"exists":[],"removed":[],"not_found":[]}`. `set` fills only `added` and `removed`.
- `suggestions` lists proposed words, most often seen first. `accept` adds them to the dictionary as `learned` words, which go after your own words when the 100-word budget is full. `reject` hides a word for good. `--json` returns `{"rev":N,"suggestions":[{"word","heard","count","first_ms","last_ms"}]}` for `suggestions`, `{"rev":N,"accepted":[],"exists":[],"not_found":[]}` for `accept` and `{"rev":N,"rejected":[],"not_found":[]}` for `reject`. Nothing proposes words yet, so the list is empty; the Dictionary page shows up to three suggestions with Add and Dismiss buttons once there are some. Suggestions are never sent to Gemini.
- `dictap dict help` (also `--help` and `-h`) prints usage and exits 0, as does `dictap help`. Neither opens the app.
- `set` reads stdin only when you pass `-`, and refuses an empty list unless you add `--allow-empty`. With `--expect-rev N` it fails if the dictionary changed since revision N.
- A word is 1 to 100 characters with no control characters. Quote a phrase to keep it as one word.
- Exit codes: 0 done, 1 bad usage, 2 database error or busy, 3 revision conflict. Errors go to stderr.

Windows PowerShell 5.1 pipes non-ASCII text as `?` unless you first run `$OutputEncoding = [Text.UTF8Encoding]::new()`. PowerShell 7 needs nothing.

Output goes to a pipe or file directly, which is how an agent's subprocess captures it. dictap.exe is a Windows GUI program, so at an interactive PowerShell or cmd prompt the shell doesn't wait for it and the prompt can reappear before the output. Piping it (`dictap dict list | more`) makes the shell wait.

## Privacy

- No dictap servers, accounts or telemetry.
- Audio goes from your PC to the provider (Google Gemini today) with your key, only while you're dictating. The microphone is closed otherwise.
- History is a local SQLite file in `%APPDATA%\dictap`. You can set it to expire after 7, 30 or 90 days.
- A recording is deleted once its transcript is confirmed complete. A live transcript is saved as *provisional* and its audio is kept (at most 20 files / 200 MiB) until you retry it. Failed recordings stay in `%LOCALAPPDATA%\dictap` until you retry or delete them.

The provider's terms apply to the audio you send. Google may use data sent on the Gemini free tier to improve its products; paid keys are excluded.

## Build from source

Needs Rust 1.88+ on Windows. The Windows SDK is optional; with it, the build embeds the icon and version info.

```powershell
git clone https://github.com/strix52/dictap
cd dictap
cargo build --release
.\target\release\dictap.exe
```

| Option | Effect |
|---|---|
| `--install [--no-launch]` | Install or update without asking |
| `--uninstall [--quiet]` | Uninstall; `--quiet` skips questions and keeps data |
| `--portable` | Run without offering to install |
| `--history`, `--dictionary`, `--settings` | Open the window on that page |

## Roadmap

- Other cloud speech-to-text providers, same bring-your-own-key model
- Signed releases and `winget install dictap`

Bugs and ideas: [Issues](https://github.com/strix52/dictap/issues).

## License

[MIT](LICENSE) © Ayush Raj
