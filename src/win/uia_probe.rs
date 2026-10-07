//! Debug builds only: `dictap --uia-probe` measures what UI Automation can tell us about a
//! text control, so the decision on a background watcher (plan 5c) rests on numbers. It never
//! prints the text it reads, only lengths and timings, and it is not part of release builds.
//!
//! ```text
//! dictap --uia-probe fg [--delay SECS]     the focused control in the window in front
//! dictap --uia-probe win <name-fragment>   a text control in the first window whose process
//!                                          name or title contains the fragment
//! dictap --uia-probe lifecycle             launches Notepad: destroyed and hung targets
//! ```

use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_ACCESS_RIGHTS, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SUSPEND_RESUME, PROCESS_TERMINATE,
};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GUITHREADINFO, GetForegroundWindow, GetGUIThreadInfo, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible,
};
use windows::core::{BOOL, Interface};

type Res<T> = windows::core::Result<T>;

pub fn run(args: &[String]) {
    let mode = args.first().map_or("fg", String::as_str);
    // SAFETY: first COM call on this thread.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let uia: IUIAutomation =
        // SAFETY: in-process class from the OS.
        match unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) } {
            Ok(u) => u,
            Err(e) => return println!("CoCreateInstance(CUIAutomation) failed: {e}"),
        };
    set_timeouts(&uia, 1500);
    match mode {
        "fg" => {
            let delay = flag_value(args, "--delay").unwrap_or(0);
            if delay > 0 {
                println!("click into the target text control now; probing in {delay} s");
                std::thread::sleep(Duration::from_secs(delay));
            }
            // SAFETY: plain query.
            let fg = unsafe { GetForegroundWindow() };
            probe_foreground(&uia, fg);
        }
        "win" => {
            let Some(frag) = args.get(1) else {
                return println!("usage: --uia-probe win <fragment>");
            };
            match find_window(frag) {
                Some(h) => probe_window(&uia, h),
                None => println!("no visible window matches \"{frag}\""),
            }
        }
        "lifecycle" => lifecycle(&uia),
        "watch" => watch(args),
        other => println!("unknown mode {other}"),
    }
}

fn flag_value(args: &[String], flag: &str) -> Option<u64> {
    let i = args.iter().position(|a| a == flag)?;
    args.get(i + 1)?.parse().ok()
}

/// IUIAutomation6 timeouts, so a hung target costs a bounded wait instead of the default 20 s.
fn set_timeouts(uia: &IUIAutomation, ms: u32) {
    match uia.cast::<IUIAutomation6>() {
        Ok(u6) => {
            // SAFETY: plain setters.
            let a = unsafe { u6.SetConnectionTimeout(ms) };
            let b = unsafe { u6.SetTransactionTimeout(ms) };
            println!("timeouts: connection {ms} ms {a:?}, transaction {ms} ms {b:?}");
        }
        Err(e) => println!("IUIAutomation6 unavailable ({e}); default timeouts apply"),
    }
}

// ---- finding the target --------------------------------------------------------------------

fn window_title(h: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: buffer outlives the call.
    let n = unsafe { GetWindowTextW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..usize::try_from(n).unwrap_or(0)])
}

fn window_pid(h: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: out-pointer is valid.
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

fn process_name(pid: u32) -> String {
    processes()
        .into_iter()
        .find(|(p, _)| *p == pid)
        .map_or_else(String::new, |(_, n)| n)
}

fn processes_with_parent() -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    // SAFETY: snapshot handle is closed below.
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return out;
    };
    let mut e = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: `e.dwSize` is set.
    let mut ok = unsafe { Process32FirstW(snap, &mut e) }.is_ok();
    while ok {
        out.push((e.th32ProcessID, e.th32ParentProcessID));
        // SAFETY: as above.
        ok = unsafe { Process32NextW(snap, &mut e) }.is_ok();
    }
    // SAFETY: handle came from the snapshot call.
    let _ = unsafe { CloseHandle(snap) };
    out
}

fn processes() -> Vec<(u32, String)> {
    let mut out = Vec::new();
    // SAFETY: snapshot handle is closed below.
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return out;
    };
    let mut e = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: `e.dwSize` is set.
    let mut ok = unsafe { Process32FirstW(snap, &mut e) }.is_ok();
    while ok {
        let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
        out.push((
            e.th32ProcessID,
            String::from_utf16_lossy(&e.szExeFile[..len]),
        ));
        // SAFETY: as above.
        ok = unsafe { Process32NextW(snap, &mut e) }.is_ok();
    }
    // SAFETY: handle came from the snapshot call.
    let _ = unsafe { CloseHandle(snap) };
    out
}

fn find_window(fragment: &str) -> Option<HWND> {
    struct Search {
        frag: String,
        names: Vec<(u32, String)>,
        found: Option<HWND>,
    }
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        // SAFETY: `lp` is the `Search` on the caller's stack for the whole enumeration.
        let s = unsafe { &mut *(lp.0 as *mut Search) };
        // SAFETY: plain query.
        if !unsafe { IsWindowVisible(h) }.as_bool() {
            return true.into();
        }
        let title = window_title(h);
        if title.is_empty() {
            return true.into();
        }
        let pid = window_pid(h);
        let name = s
            .names
            .iter()
            .find(|(p, _)| *p == pid)
            .map_or("", |(_, n)| n.as_str());
        let by_pid = s
            .frag
            .strip_prefix("pid:")
            .and_then(|p| p.parse::<u32>().ok())
            == Some(pid);
        if by_pid
            || (!s.frag.starts_with("pid:")
                && (name.to_lowercase().contains(&s.frag)
                    || title.to_lowercase().contains(&s.frag)))
        {
            s.found = Some(h);
            return false.into();
        }
        true.into()
    }
    let mut s = Search {
        frag: fragment.to_lowercase(),
        names: processes(),
        found: None,
    };
    // SAFETY: the callback only runs during this call.
    let _ = unsafe { EnumWindows(Some(each), LPARAM(std::ptr::addr_of_mut!(s) as isize)) };
    s.found
}

// ---- describing a control ------------------------------------------------------------------

#[derive(Default)]
struct Facts {
    control_type: i32,
    class: String,
    framework: String,
    pid: u32,
    password: bool,
    text: bool,
    text2: bool,
    value: bool,
    focusable: bool,
}

fn facts(el: &IUIAutomationElement) -> Facts {
    // SAFETY: plain property reads on a live element; failures leave the default.
    unsafe {
        let has = |id: UIA_PATTERN_ID| el.GetCurrentPattern(id).is_ok();
        Facts {
            control_type: el.CurrentControlType().map_or(0, |c| c.0),
            class: el
                .CurrentClassName()
                .map(|b| b.to_string())
                .unwrap_or_default(),
            framework: el
                .CurrentFrameworkId()
                .map(|b| b.to_string())
                .unwrap_or_default(),
            pid: el.CurrentProcessId().map_or(0, |p| p as u32),
            password: el.CurrentIsPassword().is_ok_and(|b| b.as_bool()),
            text: has(UIA_TextPatternId),
            text2: has(UIA_TextPattern2Id),
            value: has(UIA_ValuePatternId),
            focusable: el.CurrentIsKeyboardFocusable().is_ok_and(|b| b.as_bool()),
        }
    }
}

fn control_name(t: i32) -> &'static str {
    match t {
        50004 => "Edit",
        50030 => "Document",
        50033 => "Pane",
        50026 => "Group",
        50020 => "Text",
        50032 => "Window",
        50025 => "Custom",
        _ => "other",
    }
}

fn print_facts(f: &Facts) {
    println!(
        "control: {} ({}), class \"{}\", framework \"{}\", pid {} ({}), password {}, focusable {}",
        control_name(f.control_type),
        f.control_type,
        f.class,
        f.framework,
        f.pid,
        process_name(f.pid),
        f.password,
        f.focusable
    );
    println!(
        "patterns: Text {}, Text2 {}, Value {}",
        f.text, f.text2, f.value
    );
}

// ---- reading -------------------------------------------------------------------------------

/// What one read of the control learned. Lengths are UTF-16 units; the text is never kept.
#[derive(Debug, Default)]
struct Read {
    doc_len: Option<usize>,
    selection_len: Option<usize>,
    /// Offset of the selection's start from the document start: the caret, when nothing is
    /// selected. This is what pins a paste span.
    caret: Option<usize>,
    via: &'static str,
    /// Why no pattern could be used: the error from asking for TextPattern.
    err: Option<String>,
}

const CAP: i32 = 8_000_000;

fn read_control(el: &IUIAutomationElement) -> Res<Read> {
    let mut out = Read::default();
    // SAFETY: COM calls on a live element; each failure is returned to the caller.
    unsafe {
        let text = el.GetCurrentPattern(UIA_TextPatternId);
        if let Ok(unk) = text {
            let pat: IUIAutomationTextPattern = unk.cast()?;
            out.via = "TextPattern";
            let doc = pat.DocumentRange()?;
            out.doc_len = Some(doc.GetText(CAP)?.len());
            let sel = pat.GetSelection()?;
            if sel.Length()? > 0 {
                let r0 = sel.GetElement(0)?;
                out.selection_len = Some(r0.GetText(CAP)?.len());
                let upto = doc.Clone()?;
                upto.MoveEndpointByRange(
                    TextPatternRangeEndpoint_End,
                    &r0,
                    TextPatternRangeEndpoint_Start,
                )?;
                out.caret = Some(upto.GetText(CAP)?.len());
            }
        } else if let Ok(unk) = el.GetCurrentPattern(UIA_ValuePatternId) {
            let pat: IUIAutomationValuePattern = unk.cast()?;
            out.via = "ValuePattern";
            out.doc_len = Some(pat.CurrentValue()?.len());
        } else {
            out.via = "none";
            out.err = text.err().map(|e| e.to_string());
        }
    }
    Ok(out)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn timed<T>(f: impl FnOnce() -> T) -> (f64, T) {
    let t = Instant::now();
    let v = f();
    (ms(t.elapsed()), v)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    sorted
        .get(((sorted.len() as f64 - 1.0) * p).round() as usize)
        .copied()
        .unwrap_or(0.0)
}

fn probe_reads(el: &IUIAutomationElement) {
    let (cold, first) = timed(|| read_control(el));
    match &first {
        Ok(r) => println!("cold read: {cold:.1} ms via {} -> {r:?}", r.via),
        Err(e) => return println!("cold read failed after {cold:.1} ms: {e}"),
    }
    let mut warm: Vec<f64> = (0..30).map(|_| timed(|| read_control(el)).0).collect();
    warm.sort_by(f64::total_cmp);
    println!(
        "warm read x30: median {:.1} ms, p95 {:.1} ms, max {:.1} ms",
        percentile(&warm, 0.5),
        percentile(&warm, 0.95),
        warm[warm.len() - 1]
    );
}

// ---- cost to the target --------------------------------------------------------------------

fn cpu_ms(h: windows::Win32::Foundation::HANDLE) -> f64 {
    let (mut c, mut e, mut k, mut u) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: out-pointers are valid.
    if unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) }.is_err() {
        return 0.0;
    }
    let ticks =
        |f: FILETIME| (u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime)) as f64;
    (ticks(k) + ticks(u)) / 10_000.0
}

struct Family {
    handles: Vec<windows::Win32::Foundation::HANDLE>,
}

impl Family {
    /// The window's process and everything it started: Chromium and Electron split work
    /// across child processes, and other instances of the same app are left out.
    fn of(root_pid: u32) -> Family {
        let all = processes_with_parent();
        let mut pids = vec![root_pid];
        let mut i = 0;
        while i < pids.len() {
            let parent = pids[i];
            let kids: Vec<u32> = all
                .iter()
                .filter(|(p, pp)| *pp == parent && !pids.contains(p))
                .map(|(p, _)| *p)
                .collect();
            pids.extend(kids);
            i += 1;
        }
        let handles = pids
            .into_iter()
            // SAFETY: handles are closed in Drop.
            .filter_map(|pid| {
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()
            })
            .collect();
        Family { handles }
    }

    fn cpu(&self) -> f64 {
        self.handles.iter().map(|h| cpu_ms(*h)).sum()
    }

    fn private_mb(&self) -> f64 {
        let mut total = 0usize;
        for h in &self.handles {
            let mut m = PROCESS_MEMORY_COUNTERS_EX::default();
            // SAFETY: struct size is passed; the first field is the base counters struct.
            if unsafe {
                GetProcessMemoryInfo(*h, std::ptr::addr_of_mut!(m).cast(), size_of_val(&m) as u32)
            }
            .is_ok()
            {
                total += m.PrivateUsage;
            }
        }
        total as f64 / 1_048_576.0
    }
}

impl Drop for Family {
    fn drop(&mut self) {
        for h in &self.handles {
            // SAFETY: opened in `of`.
            let _ = unsafe { CloseHandle(*h) };
        }
    }
}

/// CPU and memory of the target's process family: three rounds of 3 s idle then 3 s of reads
/// at 20 Hz, then one round at 2 Hz, so background noise shows up in the idle numbers.
fn probe_cost(el: &IUIAutomationElement, root_pid: u32) {
    let fam = Family::of(root_pid);
    println!(
        "cost: {} process(es) under pid {root_pid}",
        fam.handles.len()
    );
    let window = Duration::from_secs(3);
    let run = |label: &str, hz: u32| {
        let (c0, t0) = (fam.cpu(), Instant::now());
        let mut n = 0;
        if let Some(gap) = 1000u32.checked_div(hz) {
            while t0.elapsed() < window {
                let _ = read_control(el);
                n += 1;
                std::thread::sleep(Duration::from_millis(u64::from(gap)));
            }
        } else {
            std::thread::sleep(window);
        }
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        let dc = fam.cpu() - c0;
        println!(
            "  {label}: target cpu {dc:.0} ms over {dt:.0} ms ({:.1}% of one core), {n} reads, private {:.0} MB",
            100.0 * dc / dt,
            fam.private_mb()
        );
    };
    for round in 1..=3 {
        println!(" round {round}");
        run("idle  ", 0);
        run("20 Hz ", 20);
    }
    run("2 Hz  ", 2);
    run("idle  ", 0);
}

// ---- focus side effects --------------------------------------------------------------------

fn focus_state(pid_hwnd: HWND) -> String {
    let mut t = 0;
    // SAFETY: plain queries with valid out-pointers.
    unsafe {
        let tid = GetWindowThreadProcessId(pid_hwnd, Some(&mut t));
        let mut g = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let _ = GetGUIThreadInfo(tid, &mut g);
        format!(
            "foreground {:?}, active {:?}, focus {:?}, caret {:?}",
            GetForegroundWindow().0,
            g.hwndActive.0,
            g.hwndFocus.0,
            g.hwndCaret.0
        )
    }
}

fn probe_focus_side_effects(el: &IUIAutomationElement, hwnd: HWND) {
    let before = focus_state(hwnd);
    for _ in 0..10 {
        let _ = read_control(el);
    }
    let after = focus_state(hwnd);
    println!("focus before: {before}");
    println!("focus after : {after}");
    println!("focus unchanged: {}", before == after);
}

// ---- entry points --------------------------------------------------------------------------

fn run_all(uia: &IUIAutomation, el: &IUIAutomationElement, top: HWND) {
    let f = facts(el);
    print_facts(&f);
    if f.password {
        return println!("password field: stop here, nothing is read");
    }
    probe_reads(el);
    probe_focus_side_effects(el, top);
    probe_cost(el, window_pid(top));
    let _ = uia;
}

fn probe_foreground(uia: &IUIAutomation, fg: HWND) {
    println!("foreground: \"{}\"", window_title(fg));
    // SAFETY: plain call.
    let (t, el) = timed(|| unsafe { uia.GetFocusedElement() });
    match el {
        Ok(el) => {
            println!("GetFocusedElement: {t:.1} ms");
            run_all(uia, &el, fg);
        }
        Err(e) => println!("GetFocusedElement failed after {t:.1} ms: {e}"),
    }
}

/// Controls in the window that look editable: anything with a TextPattern, plus Edit controls.
fn text_controls(
    uia: &IUIAutomation,
    root: &IUIAutomationElement,
) -> Res<Vec<IUIAutomationElement>> {
    use windows::Win32::System::Variant::VARIANT;
    // SAFETY: plain tree search on a live element.
    unsafe {
        let has_text = uia
            .CreatePropertyCondition(UIA_IsTextPatternAvailablePropertyId, &VARIANT::from(true))?;
        let edit =
            uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(50004i32))?;
        let either = uia.CreateOrCondition(&has_text, &edit)?;
        let all = root.FindAll(TreeScope_Descendants, &either)?;
        let n = all.Length()?.min(12);
        (0..n).map(|i| all.GetElement(i)).collect()
    }
}

fn find_document(uia: &IUIAutomation, root: &IUIAutomationElement) -> Res<IUIAutomationElement> {
    use windows::Win32::System::Variant::VARIANT;
    // SAFETY: plain tree search on a live element.
    unsafe {
        let doc =
            uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(50030i32))?;
        root.FindFirst(TreeScope_Descendants, &doc)
    }
}

/// `text_controls` plus the scope element itself when it is editable (a Notepad document).
fn text_controls_with_self(
    uia: &IUIAutomation,
    root: &IUIAutomationElement,
) -> Res<Vec<IUIAutomationElement>> {
    let mut list = text_controls(uia, root)?;
    if facts(root).text {
        list.insert(0, root.clone());
    }
    Ok(list)
}

fn first_text_control(
    uia: &IUIAutomation,
    root: &IUIAutomationElement,
) -> Res<IUIAutomationElement> {
    text_controls(uia, root)?
        .into_iter()
        .next()
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))
}

fn probe_window(uia: &IUIAutomation, h: HWND) {
    println!(
        "window: \"{}\" ({})",
        window_title(h),
        process_name(window_pid(h))
    );
    // SAFETY: plain calls.
    let (t, root) = timed(|| unsafe { uia.ElementFromHandle(h) });
    let Ok(root) = root else {
        return println!("ElementFromHandle failed after {t:.1} ms");
    };
    println!("ElementFromHandle: {t:.1} ms");
    // Browsers and Electron build their accessibility tree on the first query; wait for the
    // page's Document, then search inside it.
    let mut scope = root.clone();
    for attempt in 1..=8 {
        let (t, doc) = timed(|| find_document(uia, &root));
        if let Ok(d) = doc {
            println!("Document found on attempt {attempt} after {t:.0} ms");
            scope = d;
            break;
        }
        std::thread::sleep(Duration::from_millis(700));
    }
    let root = scope;
    for attempt in 1..=6 {
        let (t, found) = timed(|| text_controls_with_self(uia, &root));
        match found {
            Ok(list) if !list.is_empty() => {
                println!(
                    "attempt {attempt}: {} candidate control(s) in {t:.0} ms",
                    list.len()
                );
                for (i, el) in list.iter().enumerate() {
                    println!("-- candidate {i}");
                    let f = facts(el);
                    print_facts(&f);
                    if f.password {
                        println!("password field: nothing is read");
                    } else if f.text || f.value {
                        probe_reads(el);
                    }
                }
                let pick = list.iter().find(|e| {
                    let f = facts(e);
                    f.text && !f.password
                });
                if let Some(el) = pick {
                    println!("-- cost and focus, first readable candidate");
                    probe_focus_side_effects(el, h);
                    probe_cost(el, window_pid(h));
                }
                return;
            }
            other => {
                let why = other.err().map_or("empty".to_string(), |e| e.to_string());
                println!("attempt {attempt}: no editable control yet after {t:.0} ms ({why})");
                std::thread::sleep(Duration::from_millis(700));
            }
        }
    }
}

/// Notepad launched by the probe: read it, kill it under the element, suspend it under the
/// element. Reports what a reader sees and how long it waits.
fn lifecycle(uia: &IUIAutomation) {
    // Only ever suspend or kill a Notepad this probe started, never one the user has open.
    let before: Vec<u32> = processes()
        .into_iter()
        .filter(|(_, n)| n.eq_ignore_ascii_case("notepad.exe"))
        .map(|(p, _)| p)
        .collect();
    if !before.is_empty() {
        return println!(
            "close Notepad first ({} running); the lifecycle test kills its own",
            before.len()
        );
    }
    let child = std::process::Command::new("notepad.exe").spawn();
    let Ok(mut child) = child else {
        return println!("couldn't start notepad");
    };
    std::thread::sleep(Duration::from_secs(3));
    let Some(h) = find_window("notepad") else {
        let _ = child.kill();
        return println!("no notepad window found");
    };
    let pid = window_pid(h);
    if before.contains(&pid) || !process_name(pid).eq_ignore_ascii_case("notepad.exe") {
        return println!("window belongs to pid {pid}, not a Notepad this probe started");
    }
    // SAFETY: plain call.
    let Ok(root) = (unsafe { uia.ElementFromHandle(h) }) else {
        return println!("ElementFromHandle failed");
    };
    let Ok(el) = first_text_control(uia, &root) else {
        let _ = child.kill();
        return println!("no text control in notepad");
    };
    print_facts(&facts(&el));
    println!(
        "baseline read: {:?}",
        read_control(&el).map(|r| (r.via, r.doc_len))
    );

    // SAFETY: handle closed below.
    let Ok(ph) = (unsafe {
        OpenProcess(
            PROCESS_ACCESS_RIGHTS(
                PROCESS_SUSPEND_RESUME.0
                    | PROCESS_TERMINATE.0
                    | PROCESS_QUERY_LIMITED_INFORMATION.0,
            ),
            false,
            pid,
        )
    }) else {
        return println!("couldn't open notepad for suspend/terminate");
    };
    match nt_call("NtSuspendProcess", ph) {
        Ok(()) => {
            let (t, r) = timed(|| read_control(&el));
            println!(
                "read while the target is suspended: {t:.0} ms -> {}",
                r.map_or_else(|e| format!("error {e}"), |r| format!("{r:?}"))
            );
            let (t, r) = timed(|| unsafe { uia.GetFocusedElement() });
            println!(
                "GetFocusedElement while suspended: {t:.0} ms -> {}",
                r.map_or_else(|e| format!("error {e}"), |_| "ok".into())
            );
            let _ = nt_call("NtResumeProcess", ph);
        }
        Err(why) => println!("suspend unavailable: {why}"),
    }
    println!(
        "read after resume: {:?}",
        read_control(&el).map(|r| (r.via, r.doc_len))
    );

    // SAFETY: handle is ours.
    let _ = unsafe { windows::Win32::System::Threading::TerminateProcess(ph, 0) };
    std::thread::sleep(Duration::from_millis(500));
    let (t, r) = timed(|| read_control(&el));
    println!(
        "read after the target exited: {t:.0} ms -> {}",
        r.map_or_else(|e| format!("error {e}"), |r| format!("{r:?}"))
    );
    // SAFETY: handle is ours.
    let _ = unsafe { CloseHandle(ph) };
    let _ = child.wait();
    let _ = WPARAM(0);
}

fn nt_call(name: &str, h: windows::Win32::Foundation::HANDLE) -> Result<(), String> {
    // SAFETY: documented ntdll export taking one process handle and returning an NTSTATUS.
    unsafe {
        let m = LoadLibraryW(windows::core::w!("ntdll.dll")).map_err(|e| e.to_string())?;
        let cname = std::ffi::CString::new(name).unwrap_or_default();
        let p = GetProcAddress(m, windows::core::PCSTR(cname.as_ptr().cast()))
            .ok_or_else(|| format!("{name} not found"))?;
        let f: extern "system" fn(windows::Win32::Foundation::HANDLE) -> i32 =
            std::mem::transmute(p);
        match f(h) {
            0 => Ok(()),
            s => Err(format!("{name} returned {s:#x}")),
        }
    }
}

/// `watch <fragment> <transcript>`: runs the real correction worker against a window, with the
/// keyboard hook installed, and prints what it reports within 25 s. For hand-testing only; it
/// prints the transcript and the pairs, so use throwaway text.
fn watch(args: &[String]) {
    use crate::event::{Event, SessionId};
    use crate::win::{hook, uia_watch};
    let (Some(frag), Some(transcript)) = (args.get(1), args.get(2)) else {
        return println!("usage: --uia-probe watch <fragment> <transcript>");
    };
    let Some(h) = find_window(frag) else {
        return println!("no visible window matches \"{frag}\"");
    };
    crate::logger::init(&std::env::temp_dir().join("dictap-watch-probe.log"));
    if let Err(e) = hook::start(HWND(std::ptr::null_mut())) {
        return println!("hook failed: {e}");
    }
    let (events, rx) = std::sync::mpsc::channel();
    let tx = uia_watch::spawn(events).expect("worker");
    let _ = tx.send(uia_watch::Cmd::Watch {
        session: SessionId(1),
        text: transcript.clone(),
        hwnd: h.0 as isize,
        pid: window_pid(h),
    });
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(9));
        hook::bump_keys_for_probe();
    });
    println!("watching for 25 s; transcript {transcript:?}");
    match rx.recv_timeout(Duration::from_secs(25)) {
        Ok(Event::Learned { pairs, .. }) => {
            for p in pairs {
                println!("pair: \"{}\" -> \"{}\"", p.heard, p.word);
            }
        }
        Ok(_) => println!("unexpected event"),
        Err(_) => println!("nothing reported"),
    }
    hook::stop();
}
