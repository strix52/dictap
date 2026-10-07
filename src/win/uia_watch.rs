//! Reads the text field dictap just pasted into, so `learn` can turn the user's
//! corrections into dictionary suggestions.
//!
//! One worker thread (COM MTA) does every UI Automation call, each bounded by 1.5 s
//! connection and transaction timeouts, so a hung target costs the worker a few seconds and
//! nothing else. The worker is only created on the first dictation after the setting is
//! turned on. It reads once at the paste, then again only after the user has typed and gone
//! quiet (see `learn::Plan`). It never logs or stores field text.

use super::hook;
use crate::event::{Event, SessionId};
use crate::learn::{self, Pair, Step};
use std::io;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::core::Interface;

/// A field read straight from the focused control.
const FOCUSED_CAP: usize = 64 * 1024;
/// A document or terminal found by walking up from the focused control.
const DOCUMENT_CAP: usize = 256 * 1024;
const TIMEOUT_MS: u32 = 1500;
const MAX_LEVELS: usize = 12;
const CONTROL_DOCUMENT: i32 = 50030;

pub enum Cmd {
    Watch {
        session: SessionId,
        text: String,
        hwnd: isize,
        pid: u32,
    },
    /// Stop watching. With `flush`, report what the last read found first.
    Stop { flush: bool },
}

pub fn spawn(events: Sender<Event>) -> io::Result<Sender<Cmd>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("uia-watch".into())
        .spawn(move || worker(rx, events))?;
    Ok(tx)
}

fn worker(rx: Receiver<Cmd>, events: Sender<Event>) {
    // SAFETY: first COM call on this thread.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let uia: Option<IUIAutomation> =
        // SAFETY: in-process class from the OS.
        unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }
            .inspect_err(|e| log::warn!("correction watcher: UI Automation unavailable: {e}"))
            .ok();
    if let Some(u) = &uia
        && let Ok(u6) = u.cast::<IUIAutomation6>()
    {
        // SAFETY: plain setters.
        unsafe {
            let _ = u6.SetConnectionTimeout(TIMEOUT_MS);
            let _ = u6.SetTransactionTimeout(TIMEOUT_MS);
        }
    }
    let mut next = None;
    loop {
        let cmd = match next.take() {
            Some(c) => c,
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => return,
            },
        };
        if let (
            Cmd::Watch {
                session,
                text,
                hwnd,
                pid,
            },
            Some(uia),
        ) = (cmd, &uia)
        {
            next = watch(uia, &rx, &events, session, &text, hwnd, pid);
        }
    }
}

/// What the control's text is, or why it can't be read.
enum Text {
    Ok(String),
    TooBig,
}

fn has_pattern(el: &IUIAutomationElement, id: UIA_PATTERN_ID) -> bool {
    // SAFETY: plain pattern query on a live element.
    unsafe { el.GetCurrentPattern(id).is_ok() }
}

/// Reads at most `cap` UTF-16 units through the Text pattern, or the Value pattern.
fn read(el: &IUIAutomationElement, cap: usize) -> windows::core::Result<Text> {
    // SAFETY: COM calls on a live element; each failure goes back to the caller.
    unsafe {
        let s = if let Ok(unk) = el.GetCurrentPattern(UIA_TextPatternId) {
            let pat: IUIAutomationTextPattern = unk.cast()?;
            pat.DocumentRange()?.GetText(cap as i32 + 1)?
        } else {
            let pat: IUIAutomationValuePattern =
                el.GetCurrentPattern(UIA_ValuePatternId)?.cast()?;
            pat.CurrentValue()?
        };
        Ok(if s.len() > cap {
            Text::TooBig
        } else {
            Text::Ok(s.to_string())
        })
    }
}

struct Field {
    el: IUIAutomationElement,
    cap: usize,
}

/// The control to read, plus the first read of it. `None` abandons this dictation.
fn bind(uia: &IUIAutomation, hwnd: isize, pid: u32) -> Result<(Field, String), &'static str> {
    // SAFETY: plain queries.
    let fg = unsafe { GetForegroundWindow() };
    if fg.0 as isize != hwnd {
        return Err("target not in front");
    }
    // SAFETY: as above.
    let focused = unsafe { uia.GetFocusedElement() }.map_err(|_| "no focused element")?;
    // SAFETY: property reads on a live element.
    unsafe {
        if focused.CurrentIsPassword().is_ok_and(|b| b.as_bool()) {
            return Err("password field");
        }
        if focused.CurrentProcessId().map_err(|_| "no process id")? as u32 != pid {
            return Err("focus is in another process");
        }
    }
    let readable = |el: &IUIAutomationElement| {
        has_pattern(el, UIA_TextPatternId) || has_pattern(el, UIA_ValuePatternId)
    };
    if readable(&focused)
        && let Ok(Text::Ok(t)) = read(&focused, FOCUSED_CAP)
    {
        return Ok((
            Field {
                el: focused,
                cap: FOCUSED_CAP,
            },
            t,
        ));
    }
    // A page or terminal: the nearest Document or terminal control above the focus.
    // SAFETY: tree walk on live elements; any failure ends the search.
    let walker = unsafe { uia.ControlViewWalker() }.map_err(|_| "no tree walker")?;
    let mut el = focused;
    for _ in 0..MAX_LEVELS {
        // SAFETY: property reads on a live element.
        let (kind, class) = unsafe {
            (
                el.CurrentControlType().map_or(0, |c| c.0),
                el.CurrentClassName()
                    .map(|c| c.to_string())
                    .unwrap_or_default(),
            )
        };
        if (kind == CONTROL_DOCUMENT || class == "TermControl")
            && has_pattern(&el, UIA_TextPatternId)
        {
            return match read(&el, DOCUMENT_CAP) {
                Ok(Text::Ok(t)) => Ok((
                    Field {
                        el,
                        cap: DOCUMENT_CAP,
                    },
                    t,
                )),
                Ok(Text::TooBig) => Err("document over the size cap"),
                Err(_) => Err("document unreadable"),
            };
        }
        // SAFETY: as above.
        el = unsafe { walker.GetParentElement(&el) }.map_err(|_| "no document above the focus")?;
    }
    Err("no document above the focus")
}

fn milliseconds(since: Instant) -> u64 {
    since.elapsed().as_millis() as u64
}

fn finish(events: &Sender<Event>, session: SessionId, pairs: Vec<Pair>) {
    if !pairs.is_empty() {
        let _ = events.send(Event::Learned { session, pairs });
    }
}

/// Watches one dictation to the end of its window. Returns a command that arrived meanwhile.
fn watch(
    uia: &IUIAutomation,
    rx: &Receiver<Cmd>,
    events: &Sender<Event>,
    session: SessionId,
    transcript: &str,
    hwnd: isize,
    pid: u32,
) -> Option<Cmd> {
    let (field, snapshot) = match bind(uia, hwnd, pid) {
        Ok(b) => b,
        Err(why) => {
            log::debug!("correction watcher: not watching: {why}");
            return None;
        }
    };
    let Some(anchor) = learn::anchor(&snapshot, transcript) else {
        log::debug!(
            "correction watcher: transcript not found exactly once ({} chars read)",
            snapshot.len()
        );
        return None;
    };
    drop(snapshot);
    let clock = Instant::now();
    let mut plan = learn::Plan::new(0, hook::key_count());
    let mut latest: Vec<Pair> = Vec::new();
    loop {
        let wait = match plan.next(milliseconds(clock), hook::key_count()) {
            Step::Finish => {
                finish(events, session, latest);
                return None;
            }
            Step::Wait(ms) => ms,
            Step::Read => {
                // SAFETY: plain query.
                if unsafe { GetForegroundWindow() } != HWND(hwnd as *mut _) {
                    plan.unread();
                    learn::TICK_MS
                } else {
                    match read(&field.el, field.cap) {
                        Ok(Text::Ok(t)) => {
                            let region = learn::region(&anchor, &t);
                            latest = region
                                .as_ref()
                                .map(|r| learn::pairs(&anchor, r))
                                .unwrap_or_default();
                            log::debug!(
                                "correction watcher: read {} chars, region {}, {} pair(s)",
                                t.len(),
                                region.as_ref().map_or(0, Vec::len),
                                latest.len()
                            );
                            continue;
                        }
                        // The field grew past its cap, the target went away or hung: give up.
                        _ => {
                            log::debug!("correction watcher: read failed or field too big");
                            return None;
                        }
                    }
                }
            }
        };
        match rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(Cmd::Stop { flush }) => {
                if flush {
                    finish(events, session, latest);
                }
                return None;
            }
            Ok(other) => return Some(other),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}
