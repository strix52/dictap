//! WH_KEYBOARD_LL hook on its own thread, which does nothing else: Windows silently removes
//! a low-level hook whose thread is slow to answer, so it must never share a message loop
//! with windows that paint. The callback runs the pure chord machine and, on a toggle,
//! posts one message to the IPC window. It never allocates, locks, logs or blocks.

use crate::hotkey::{self, Chord, ChordMachine};
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT,
    LLKHF_INJECTED, MSG, PostMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_QUIT, WM_SYSKEYDOWN,
};

use super::ipc::{WM_APP_ADD_WORD, WM_APP_CANCEL, WM_APP_TOGGLE};

/// The active chord, packed. Written by the core on settings change, read by the callback.
static CHORD: AtomicU64 = AtomicU64::new(0);

/// The add-word chord, packed, plus one so that 0 means off. Always names a key.
static ADD_CHORD: AtomicU64 = AtomicU64::new(0);

/// Set by the core while a dictation is active: an unmodified Escape then cancels it.
static ESCAPE: AtomicBool = AtomicBool::new(false);

/// An Escape press we swallowed, so its key-up is swallowed too.
static ESCAPE_HELD: AtomicBool = AtomicBool::new(false);

const VK_ESCAPE: u16 = 0x1B;

/// Ctrl, Alt and Win (either side) in `PHYSICAL`; Shift doesn't stop Escape cancelling.
const NO_ESCAPE_MODS: u8 = 0b1111_0011;

/// Marks input we inject so it's recognisable in other tools; our hook ignores all injected input.
pub const INJECT_TAG: usize = 0x6765_6D64; // "gemd"

/// An unassigned VK: injecting it while Win is held stops the Start menu opening on release.
const VK_MASK: u16 = 0xE8;

/// Thread message: reinstall the hook (after resume or unlock).
const WM_APP_REINSTALL: u32 = WM_APP + 1;

/// The hook thread's id, for posting to it.
static THREAD: AtomicU32 = AtomicU32::new(0);

/// Sided modifier VKs, one bit each in `PHYSICAL`.
const SIDED: [u16; 8] = [0xA2, 0xA3, 0xA0, 0xA1, 0xA4, 0xA5, 0x5B, 0x5C];

/// Modifiers the user is physically holding, as seen by the hook (injected input excluded,
/// unlike GetAsyncKeyState).
static PHYSICAL: AtomicU8 = AtomicU8::new(0);

/// Whether the user is physically holding this sided modifier.
pub fn physically_down(vk: u16) -> bool {
    SIDED
        .iter()
        .position(|&k| k == vk)
        .is_some_and(|i| PHYSICAL.load(Ordering::Relaxed) & (1 << i) != 0)
}

/// Non-modifier key presses seen so far (injected input excluded). The correction
/// watcher compares two readings to learn that the user typed something in between.
static KEYS: AtomicU32 = AtomicU32::new(0);

pub fn key_count() -> u32 {
    KEYS.load(Ordering::Relaxed)
}

/// Injected keys are ignored by the hook, so the hand-test probe stands in for typing.
#[cfg(debug_assertions)]
pub fn bump_keys_for_probe() {
    KEYS.fetch_add(1, Ordering::Relaxed);
}

thread_local! {
    static HOOK: Cell<Option<HHOOK>> = const { Cell::new(None) };
    static TARGET: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static MACHINE: RefCell<ChordMachine> = RefCell::new(ChordMachine::default());
    static ADD_MACHINE: RefCell<ChordMachine> = RefCell::new(ChordMachine::default());
}

pub fn set_chord(chord: Chord) {
    CHORD.store(chord.pack(), Ordering::Relaxed);
}

/// Sets or clears the add-word chord. A chord without a key is ignored.
pub fn set_add_chord(chord: Option<Chord>) {
    let packed = chord
        .filter(|c| c.key != 0)
        .map_or(0, |c| c.pack().wrapping_add(1));
    ADD_CHORD.store(packed, Ordering::Relaxed);
}

/// Whether Escape cancels right now (a dictation is active).
pub fn set_escape(on: bool) {
    ESCAPE.store(on, Ordering::Relaxed);
}

/// Escape handling: whether to swallow this event, and whether it should cancel.
fn escape(down: bool) -> (bool, bool) {
    if down {
        let modified = PHYSICAL.load(Ordering::Relaxed) & NO_ESCAPE_MODS != 0;
        if ESCAPE.load(Ordering::Relaxed) && !modified {
            // Repeats while held are swallowed but cancel only once.
            let repeat = ESCAPE_HELD.swap(true, Ordering::Relaxed);
            return (true, !repeat);
        }
        (ESCAPE_HELD.load(Ordering::Relaxed), false)
    } else {
        (ESCAPE_HELD.swap(false, Ordering::Relaxed), false)
    }
}

/// Starts the hook thread; toggles are posted to `target`. Returns once the hook is in.
pub fn start(target: HWND) -> windows::core::Result<()> {
    let target = target.0 as isize;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("hook".into())
        .spawn(move || {
            let target = HWND(target as *mut _);
            // SAFETY: plain query.
            THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
            let installed = install(target);
            let ok = installed.is_ok();
            let _ = tx.send(installed);
            if !ok {
                return;
            }
            let mut msg = MSG::default();
            // SAFETY: standard message loop on the thread that owns the hook.
            loop {
                // SAFETY: as above.
                let got = unsafe { GetMessageW(&mut msg, None, 0, 0) }.0;
                match super::classify_get_message(got) {
                    super::Pump::Error => {
                        log::error!("hook message loop: GetMessageW failed");
                        break;
                    }
                    super::Pump::Quit => break,
                    super::Pump::Message => {}
                }
                if msg.hwnd.is_invalid() && msg.message == WM_APP_REINSTALL {
                    if let Err(e) = install(target) {
                        log::error!("keyboard hook reinstall failed: {e}");
                    }
                    continue;
                }
                // SAFETY: dispatching a message this thread received.
                unsafe { DispatchMessageW(&msg) };
            }
            uninstall();
        })
        .expect("spawn hook thread");
    rx.recv()
        .unwrap_or_else(|_| Err(windows::core::Error::empty()))
}

fn post_thread(msg: u32) {
    let tid = THREAD.load(Ordering::Acquire);
    if tid != 0 {
        // SAFETY: posting a plain thread message to our own hook thread.
        let _ = unsafe { PostThreadMessageW(tid, msg, WPARAM(0), LPARAM(0)) };
    }
}

/// Reinstalls the hook (from any thread).
pub fn reinstall() {
    post_thread(WM_APP_REINSTALL);
}

/// Ends the hook thread (from any thread).
pub fn stop() {
    post_thread(WM_QUIT);
}

/// Installs (or reinstalls) the hook on the calling thread, which must pump messages.
fn install(target: HWND) -> windows::core::Result<()> {
    uninstall();
    TARGET.with(|t| t.set(target));
    MACHINE.with(|m| m.borrow_mut().reset());
    ADD_MACHINE.with(|m| m.borrow_mut().reset());
    // SAFETY: `callback` matches HOOKPROC; a null module handle is allowed for WH_KEYBOARD_LL.
    let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(callback), None, 0)? };
    HOOK.with(|h| h.set(Some(hook)));
    Ok(())
}

fn uninstall() {
    if let Some(hook) = HOOK.with(|h| h.take()) {
        // SAFETY: `hook` came from SetWindowsHookExW on this thread.
        let _ = unsafe { UnhookWindowsHookEx(hook) };
    }
}

fn key_down(vk: u16) -> bool {
    // SAFETY: plain query.
    unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
}

fn key_input(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    Default::default()
                },
                dwExtraInfo: INJECT_TAG,
                ..Default::default()
            },
        },
    }
}

unsafe extern "system" fn callback(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to a KBDLLHOOKSTRUCT.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if (info.flags & LLKHF_INJECTED).0 == 0 && info.vkCode <= 0xFF {
            let vk = info.vkCode as u16;
            let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            if let Some(i) = SIDED.iter().position(|&k| k == vk) {
                let bit = 1u8 << i;
                if down {
                    PHYSICAL.fetch_or(bit, Ordering::Relaxed);
                } else {
                    PHYSICAL.fetch_and(!bit, Ordering::Relaxed);
                }
            } else if down {
                KEYS.fetch_add(1, Ordering::Relaxed);
            }
            if vk == VK_ESCAPE {
                let (swallow, cancel) = escape(down);
                if cancel {
                    let target = TARGET.with(Cell::get);
                    // SAFETY: posting to our own window; failure only loses one cancel.
                    let _ =
                        unsafe { PostMessageW(Some(target), WM_APP_CANCEL, WPARAM(0), LPARAM(0)) };
                }
                if swallow {
                    return LRESULT(1);
                }
            }
            let chord = Chord::unpack(CHORD.load(Ordering::Relaxed));
            let mods = hotkey::mods_after(vk, down, key_down);
            let out = MACHINE.with(|m| m.borrow_mut().feed(chord, vk, down, mods));
            if out.mask_win {
                let inputs = [key_input(VK_MASK, false), key_input(VK_MASK, true)];
                // SAFETY: valid INPUT array.
                unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
            }
            if out.toggle {
                let target = TARGET.with(Cell::get);
                // SAFETY: posting to our own window; failure only loses one toggle.
                let _ = unsafe { PostMessageW(Some(target), WM_APP_TOGGLE, WPARAM(0), LPARAM(0)) };
            }
            if out.swallow {
                return LRESULT(1);
            }
            let add = ADD_CHORD.load(Ordering::Relaxed);
            if add != 0 {
                let chord = Chord::unpack(add - 1);
                let out = ADD_MACHINE.with(|m| m.borrow_mut().feed(chord, vk, down, mods));
                if out.toggle {
                    let target = TARGET.with(Cell::get);
                    // SAFETY: posting to our own window; failure only loses one request.
                    let _ = unsafe {
                        PostMessageW(Some(target), WM_APP_ADD_WORD, WPARAM(0), LPARAM(0))
                    };
                }
                if out.swallow {
                    return LRESULT(1);
                }
            }
        }
    }
    // SAFETY: forwarding the unmodified hook arguments.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
