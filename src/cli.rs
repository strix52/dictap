//! `dictap dict`: list and edit the dictionary from a script or an agent. Runs before the app
//! starts anything (no UI, no single-instance mutex) and talks to the database directly.
//! Exit codes: 0 ok, 1 usage, 2 database error or busy, 3 revision conflict.

use crate::gemini::protocol::MAX_VOCAB;
use crate::store::{self, DictChange, DictError, Store, clean_word};
use std::io::{self, Read, Write};

pub const EXIT_USAGE: i32 = 1;
pub const EXIT_DB: i32 = 2;
pub const EXIT_CONFLICT: i32 = 3;

const USAGE: &str = "\
usage: dictap dict list [--json]
       dictap dict add [--json] <word>...
       dictap dict remove [--json] <word>...
       dictap dict set [--json] [--expect-rev N] [--allow-empty] (<word>... | -)
       dictap dict suggestions [--json]
       dictap dict accept [--json] <word>...
       dictap dict reject [--json] <word>...
       dictap dict help

Words are 1 to 100 characters. Quote a phrase to keep it as one word, and put `--`
before a word that starts with `-`. `set -` reads one word per line from stdin.
A word repeated in one command is reported once.

Every write ends with `rev N`, the dictionary revision after that write. Pass it to
`set --expect-rev` to refuse the change if the dictionary has changed since.
With --json, `list` prints {rev, budget, words}. `add`, `remove` and `set` print
{rev, added, exists, removed, not_found}; `set` fills only added and removed.

`suggestions` lists words dictap proposes adding, never sent to Gemini until accepted.
`accept` adds them to the dictionary; `reject` hides them for good. With --json,
`suggestions` prints {rev, suggestions: [{word, heard, count, first_ms, last_ms}]},
`accept` prints {rev, accepted, exists, not_found} and `reject` {rev, rejected, not_found}.

Exit codes: 0 ok, 1 usage, 2 database error or busy, 3 revision conflict.";

const TOP_USAGE: &str = "\
usage: dictap                   start dictap
       dictap dict <command>    list and edit the dictionary from a script
       dictap help              show this message

Run `dictap dict help` for the dictionary commands.";

#[derive(Debug, PartialEq)]
pub enum Words {
    Args(Vec<String>),
    Stdin,
}

#[derive(Debug, PartialEq)]
pub enum Cmd {
    Help,
    List {
        json: bool,
    },
    Add {
        words: Vec<String>,
        json: bool,
    },
    Remove {
        words: Vec<String>,
        json: bool,
    },
    Suggestions {
        json: bool,
    },
    Accept {
        words: Vec<String>,
        json: bool,
    },
    Reject {
        words: Vec<String>,
        json: bool,
    },
    Set {
        expect_rev: Option<i64>,
        allow_empty: bool,
        words: Words,
        json: bool,
    },
}

fn is_help(a: &str) -> bool {
    matches!(a, "help" | "--help" | "-h")
}

/// Whether `args` (the process arguments after the program name) ask for the CLI.
pub fn wants_cli(args: &[String]) -> bool {
    args.first().is_some_and(|a| a == "dict")
}

/// `dictap help`, `--help` or `-h` on its own: print usage instead of starting the app.
pub fn wants_top_help(args: &[String]) -> bool {
    args.len() == 1 && is_help(&args[0])
}

pub fn print_top_help() {
    print_out(&format!("{TOP_USAGE}\n"));
}

/// Parses the arguments after `dict`. The error is a message for stderr.
pub fn parse(args: &[String]) -> Result<Cmd, String> {
    let (name, rest) = args.split_first().ok_or("missing command")?;
    if is_help(name)
        || rest
            .iter()
            .take_while(|a| *a != "--")
            .any(|a| a == "--help" || a == "-h")
    {
        return Ok(Cmd::Help);
    }
    let mut flags_done = false;
    let (mut json, mut allow_empty, mut stdin) = (false, false, false);
    let mut expect_rev = None;
    let mut words: Vec<String> = Vec::new();
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        if flags_done || !a.starts_with('-') || a == "-" {
            if a == "-" && !flags_done {
                stdin = true;
            } else {
                words.push(a.clone());
            }
            continue;
        }
        match (name.as_str(), a.as_str()) {
            (_, "--") => flags_done = true,
            (_, "--json") => json = true,
            ("set", "--allow-empty") => allow_empty = true,
            ("set", "--expect-rev") => {
                let v = it.next().ok_or("--expect-rev needs a number")?;
                expect_rev = Some(
                    v.parse::<i64>()
                        .map_err(|_| format!("--expect-rev needs a number, got \"{v}\""))?,
                );
            }
            _ => return Err(format!("unknown option {a} for `{name}`")),
        }
    }
    for w in &words {
        if clean_word(w).is_none() {
            return Err(format!(
                "\"{}\" isn't a usable word: use 1 to {} characters and no control characters",
                w.escape_debug(),
                store::MAX_WORD_CHARS
            ));
        }
    }
    let words: Vec<String> = words.iter().map(|w| w.trim().to_string()).collect();
    match name.as_str() {
        "list" if words.is_empty() && !stdin => Ok(Cmd::List { json }),
        "list" => Err("`list` takes no words".into()),
        "suggestions" if words.is_empty() && !stdin => Ok(Cmd::Suggestions { json }),
        "suggestions" => Err("`suggestions` takes no words".into()),
        "add" | "remove" | "accept" | "reject" if stdin => {
            Err(format!("`{name}` doesn't read stdin; pass the words"))
        }
        "accept" if words.is_empty() => Err("`accept` needs at least one word".into()),
        "reject" if words.is_empty() => Err("`reject` needs at least one word".into()),
        "accept" => Ok(Cmd::Accept { words, json }),
        "reject" => Ok(Cmd::Reject { words, json }),
        "add" if words.is_empty() => Err("`add` needs at least one word".into()),
        "remove" if words.is_empty() => Err("`remove` needs at least one word".into()),
        "add" => Ok(Cmd::Add { words, json }),
        "remove" => Ok(Cmd::Remove { words, json }),
        "set" if stdin && !words.is_empty() => Err("`set` takes words or `-`, not both".into()),
        "set" => Ok(Cmd::Set {
            expect_rev,
            allow_empty,
            json,
            words: if stdin {
                Words::Stdin
            } else {
                Words::Args(words)
            },
        }),
        other => Err(format!("unknown command `{other}`")),
    }
}

#[derive(Debug, PartialEq)]
pub enum Fail {
    Usage(String),
    Db(String),
    Conflict(String),
}

impl Fail {
    pub fn code(&self) -> i32 {
        match self {
            Fail::Usage(_) => EXIT_USAGE,
            Fail::Db(_) => EXIT_DB,
            Fail::Conflict(_) => EXIT_CONFLICT,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Fail::Usage(m) | Fail::Db(m) | Fail::Conflict(m) => m,
        }
    }
}

fn db(e: rusqlite::Error) -> Fail {
    Fail::Db(format!("Couldn't use the dictionary: {e}"))
}

#[derive(Debug, PartialEq)]
pub struct Reply {
    pub out: String,
    /// A write changed the dictionary, so a running app should refresh.
    pub changed: bool,
}

/// What a write did, one line per word in the order to print them.
struct Report {
    rev: i64,
    lines: Vec<(&'static str, String)>,
}

impl Report {
    fn new(rev: i64) -> Self {
        Report {
            rev,
            lines: Vec::new(),
        }
    }

    fn push(&mut self, verb: &'static str, word: &str) {
        self.lines.push((verb, word.to_string()));
    }

    /// Whether this word has a line already (a repeat in the same command).
    fn mentions(&self, word: &str) -> bool {
        self.lines.iter().any(|(_, w)| store::same_word(w, word))
    }

    fn render(&self, json: bool) -> String {
        self.render_keys(
            json,
            &[
                ("added", "added"),
                ("exists", "exists"),
                ("removed", "removed"),
                ("not_found", "not found"),
            ],
        )
    }

    /// `keys` pairs each JSON key with the verb whose words it lists.
    fn render_keys(&self, json: bool, keys: &[(&str, &str)]) -> String {
        let mut out = String::new();
        if json {
            let mut obj = serde_json::Map::new();
            obj.insert("rev".into(), self.rev.into());
            for (key, verb) in keys {
                let words: Vec<&str> = self
                    .lines
                    .iter()
                    .filter(|(v, _)| v == verb)
                    .map(|(_, w)| w.as_str())
                    .collect();
                obj.insert((*key).into(), words.into());
            }
            out = serde_json::Value::Object(obj).to_string();
            out.push('\n');
        } else {
            for (verb, w) in &self.lines {
                out.push_str(&format!("{verb} {w}\n"));
            }
            out.push_str(&format!("rev {}\n", self.rev));
        }
        out
    }
}

fn has(list: &[String], w: &str) -> bool {
    list.iter().any(|k| store::same_word(k, w))
}

/// A UTF-8 byte order mark, which some shells put at the start of piped text.
const BOM: char = '\u{FEFF}';

/// One word per line: stdin text to words. Blank lines are skipped.
fn stdin_words(text: &str) -> Result<Vec<String>, Fail> {
    let mut out = Vec::new();
    let text = text.strip_prefix(BOM).unwrap_or(text);
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match clean_word(line) {
            Some(w) => out.push(w.to_string()),
            None => {
                return Err(Fail::Usage(format!(
                    "stdin has a line that isn't a usable word: \"{}\"",
                    line.escape_debug()
                )));
            }
        }
    }
    Ok(out)
}

/// Runs one command. `stdin` is only called for `set -`.
pub fn execute(
    store: &Store,
    cmd: Cmd,
    stdin: impl FnOnce() -> io::Result<String>,
    now_ms: i64,
) -> Result<Reply, Fail> {
    let mut out = String::new();
    match cmd {
        Cmd::Help => Ok(Reply {
            out: format!("{USAGE}\n"),
            changed: false,
        }),
        Cmd::List { json } => {
            let (rev, entries) = store.dictionary_entries(MAX_VOCAB).map_err(db)?;
            if json {
                let words: Vec<_> = entries
                    .iter()
                    .map(|e| {
                        serde_json::json!({
                            "word": e.word,
                            "source": e.source,
                            "added_ms": e.added_ms,
                            "active": e.active,
                        })
                    })
                    .collect();
                out = serde_json::json!({ "rev": rev, "budget": MAX_VOCAB, "words": words })
                    .to_string();
                out.push('\n');
            } else {
                for e in &entries {
                    out.push_str(&e.word);
                    out.push('\n');
                }
            }
            Ok(Reply {
                out,
                changed: false,
            })
        }
        Cmd::Suggestions { json } => {
            let list = store.suggestions().map_err(db)?;
            if json {
                let items: Vec<_> = list
                    .iter()
                    .map(|s| {
                        serde_json::json!({
                            "word": s.word,
                            "heard": s.heard,
                            "count": s.count,
                            "first_ms": s.first_ms,
                            "last_ms": s.last_ms,
                        })
                    })
                    .collect();
                let rev = store.dict_rev().map_err(db)?;
                out = serde_json::json!({ "rev": rev, "suggestions": items }).to_string();
                out.push('\n');
            } else {
                for s in &list {
                    out.push_str(&s.word);
                    out.push('\n');
                }
            }
            Ok(Reply {
                out,
                changed: false,
            })
        }
        Cmd::Accept { words, json } => {
            let change = store.accept_suggestions(&words, now_ms).map_err(db)?;
            let mut report = Report::new(change.rev);
            for w in &words {
                if report.mentions(w) {
                    continue;
                }
                if let Some(s) = change.accepted.iter().find(|s| store::same_word(s, w)) {
                    report.push("accepted", s);
                } else if let Some(s) = change.exists.iter().find(|s| store::same_word(s, w)) {
                    report.push("exists", s);
                } else {
                    report.push("not found", w);
                }
            }
            Ok(Reply {
                out: report.render_keys(
                    json,
                    &[
                        ("accepted", "accepted"),
                        ("exists", "exists"),
                        ("not_found", "not found"),
                    ],
                ),
                changed: !change.accepted.is_empty(),
            })
        }
        Cmd::Reject { words, json } => {
            let change = store.reject_suggestions(&words).map_err(db)?;
            let mut report = Report::new(change.rev);
            for w in &words {
                if report.mentions(w) {
                    continue;
                }
                match change.rejected.iter().find(|s| store::same_word(s, w)) {
                    Some(s) => report.push("rejected", s),
                    None => report.push("not found", w),
                }
            }
            Ok(Reply {
                out: report.render_keys(
                    json,
                    &[("rejected", "rejected"), ("not_found", "not found")],
                ),
                // The list of suggestions changed, not the dictionary.
                changed: !change.rejected.is_empty(),
            })
        }
        Cmd::Add { words, json } => {
            let change = store.edit_dictionary(&words, &[], now_ms).map_err(db)?;
            let mut report = Report::new(change.rev);
            for w in &words {
                if report.mentions(w) {
                    continue;
                }
                let verb = if has(&change.added, w) {
                    "added"
                } else {
                    "exists"
                };
                report.push(verb, w);
            }
            Ok(Reply {
                out: report.render(json),
                changed: !change.added.is_empty(),
            })
        }
        Cmd::Remove { words, json } => {
            let change = store.edit_dictionary(&[], &words, now_ms).map_err(db)?;
            let mut report = Report::new(change.rev);
            for w in &words {
                if report.mentions(w) {
                    continue;
                }
                match change.removed.iter().find(|r| store::same_word(r, w)) {
                    Some(stored) => report.push("removed", stored),
                    None => report.push("not found", w),
                }
            }
            Ok(Reply {
                out: report.render(json),
                changed: !change.removed.is_empty(),
            })
        }
        Cmd::Set {
            expect_rev,
            allow_empty,
            words,
            json,
        } => {
            let words = match words {
                Words::Args(w) => w,
                Words::Stdin => {
                    let text =
                        stdin().map_err(|e| Fail::Usage(format!("Couldn't read stdin: {e}")))?;
                    stdin_words(&text)?
                }
            };
            if words.is_empty() && !allow_empty {
                return Err(Fail::Usage(
                    "That would empty the dictionary. Pass --allow-empty if you mean it.".into(),
                ));
            }
            let DictChange {
                added,
                removed,
                rev,
            } = store
                .replace_dictionary(&words, expect_rev, now_ms)
                .map_err(|e| match e {
                    DictError::Conflict { current } => Fail::Conflict(format!(
                        "The dictionary changed: expected revision {}, now {current}. \
                         List it again and retry.",
                        expect_rev.unwrap_or_default()
                    )),
                    DictError::Db(e) => db(e),
                })?;
            let mut report = Report::new(rev);
            for w in &removed {
                report.push("removed", w);
            }
            for w in &added {
                report.push("added", w);
            }
            Ok(Reply {
                out: report.render(json),
                changed: !added.is_empty() || !removed.is_empty(),
            })
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0))
}

/// Runs the CLI for the arguments after `dict` and returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    let cmd = match parse(args) {
        Ok(c) => c,
        Err(m) => {
            print_err(&format!("dictap dict: {m}\n{USAGE}\n"));
            return EXIT_USAGE;
        }
    };
    if cmd == Cmd::Help {
        print_out(&format!("{USAGE}\n"));
        return 0;
    }
    let dir = crate::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let store = match Store::open(&dir.join(format!("{}.db", crate::NAME))) {
        Ok(s) => s,
        Err(e) => {
            print_err(&format!("dictap dict: {}\n", db(e).message()));
            return EXIT_DB;
        }
    };
    let stdin = || {
        let mut s = String::new();
        io::stdin().read_to_string(&mut s).map(|_| s)
    };
    match execute(&store, cmd, stdin, now_ms()) {
        Ok(reply) => {
            print_out(&reply.out);
            if reply.changed {
                crate::win::ipc::notify_dictionary_changed();
            }
            0
        }
        Err(f) => {
            print_err(&format!("dictap dict: {}\n", f.message()));
            f.code()
        }
    }
}

fn print_out(text: &str) {
    write_to(windows::Win32::System::Console::STD_OUTPUT_HANDLE, text);
}

fn print_err(text: &str) {
    write_to(windows::Win32::System::Console::STD_ERROR_HANDLE, text);
}

/// Writes UTF-8 to a standard handle. A pipe or file (an agent's subprocess) is written
/// directly. Otherwise the exe has no console of its own (it's a GUI-subsystem binary), so
/// it attaches to its parent's.
fn write_to(which: windows::Win32::System::Console::STD_HANDLE, text: &str) {
    use windows::Win32::Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType};
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, WriteConsoleW,
    };
    // SAFETY: plain handle queries.
    let redirected = unsafe { GetStdHandle(which) }.is_ok_and(|h| {
        !h.is_invalid() && !h.0.is_null() && {
            let t = unsafe { GetFileType(h) };
            t == FILE_TYPE_PIPE || t == FILE_TYPE_DISK
        }
    });
    if redirected {
        let r = if which == STD_ERROR_HANDLE {
            io::stderr().write_all(text.as_bytes())
        } else {
            let mut o = io::stdout();
            o.write_all(text.as_bytes()).and_then(|()| o.flush())
        };
        let _ = r;
        return;
    }
    // SAFETY: attaching to the parent's console; fails harmlessly if there isn't one or we
    // already have one.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
    // UTF-16 straight to the console, so the parent window's code page isn't changed.
    if let Ok(con) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
        use std::os::windows::io::AsRawHandle;
        let wide: Vec<u16> = text.encode_utf16().collect();
        let handle = windows::Win32::Foundation::HANDLE(con.as_raw_handle());
        // SAFETY: `handle` is the console handle `con` owns for the duration of the call.
        let _ = unsafe { WriteConsoleW(handle, &wide, None, None) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::temp_store;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    fn no_stdin() -> io::Result<String> {
        panic!("stdin must not be read")
    }

    fn run_cmd(s: &Store, line: &str) -> Result<Reply, Fail> {
        execute(s, parse(&args(line)).unwrap(), no_stdin, 1000)
    }

    #[test]
    fn parses_each_command() {
        assert_eq!(parse(&args("list")), Ok(Cmd::List { json: false }));
        assert_eq!(parse(&args("list --json")), Ok(Cmd::List { json: true }));
        assert_eq!(
            parse(&args("add Ayush Orca")),
            Ok(Cmd::Add {
                words: vec!["Ayush".into(), "Orca".into()],
                json: false
            })
        );
        assert_eq!(
            parse(&args("remove x")),
            Ok(Cmd::Remove {
                words: vec!["x".into()],
                json: false
            })
        );
        assert_eq!(
            parse(&args("set --expect-rev 4 a b")),
            Ok(Cmd::Set {
                expect_rev: Some(4),
                allow_empty: false,
                json: false,
                words: Words::Args(vec!["a".into(), "b".into()])
            })
        );
        assert_eq!(
            parse(&args("set -")),
            Ok(Cmd::Set {
                expect_rev: None,
                allow_empty: false,
                json: false,
                words: Words::Stdin
            })
        );
        assert_eq!(
            parse(&args("set --allow-empty")),
            Ok(Cmd::Set {
                expect_rev: None,
                allow_empty: true,
                json: false,
                words: Words::Args(vec![])
            })
        );
    }

    #[test]
    fn rejects_bad_usage() {
        for bad in [
            "",
            "frob",
            "add",
            "remove",
            "list x",
            "list --nope",
            "add -",
            "set --expect-rev",
            "set --expect-rev x a",
            "set - a",
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?}");
        }
        let long = "x".repeat(101);
        assert!(parse(&["add".into(), long]).is_err());
        assert!(parse(&["add".into(), "a\u{7}b".into()]).is_err());
        assert!(parse(&["add".into(), "   ".into()]).is_err());
    }

    #[test]
    fn double_dash_allows_words_that_look_like_flags() {
        assert_eq!(
            parse(&args("add -- --json")),
            Ok(Cmd::Add {
                words: vec!["--json".into()],
                json: false
            })
        );
    }

    #[test]
    fn a_phrase_is_one_word() {
        let cmd = parse(&["add".into(), " Jane Doe ".into()]).unwrap();
        assert_eq!(
            cmd,
            Cmd::Add {
                words: vec!["Jane Doe".into()],
                json: false
            }
        );
    }

    #[test]
    fn add_remove_list_round_trip() {
        let (s, _) = temp_store();
        let r = run_cmd(&s, "add Ayush Orca ayush").unwrap();
        assert_eq!(r.out, "added Ayush\nadded Orca\nrev 1\n");
        assert!(r.changed);
        let r = run_cmd(&s, "add orca").unwrap();
        assert_eq!(r.out, "exists orca\nrev 1\n");
        assert!(!r.changed, "a duplicate changes nothing");
        assert_eq!(run_cmd(&s, "list").unwrap().out, "Orca\nAyush\n");
        let r = run_cmd(&s, "remove ORCA missing").unwrap();
        assert_eq!(r.out, "removed Orca\nnot found missing\nrev 2\n");
        assert_eq!(run_cmd(&s, "list").unwrap().out, "Ayush\n");
    }

    #[test]
    fn list_json_has_rev_source_time_and_active() {
        let (s, _) = temp_store();
        run_cmd(&s, "add Ayush").unwrap();
        let out = run_cmd(&s, "list --json").unwrap().out;
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["rev"], 1);
        assert_eq!(v["words"][0]["word"], "Ayush");
        assert_eq!(v["words"][0]["source"], "manual");
        assert_eq!(v["words"][0]["added_ms"], 1000);
        assert_eq!(v["words"][0]["active"], true);
    }

    #[test]
    fn set_reports_what_it_removed_and_keeps_the_rest() {
        let (s, _) = temp_store();
        run_cmd(&s, "add a b c").unwrap();
        let r = run_cmd(&s, "set b d").unwrap();
        assert_eq!(r.out, "removed a\nremoved c\nadded d\nrev 2\n");
        let (_, e) = s.dictionary_entries(100).unwrap();
        let b = e.iter().find(|e| e.word == "b").unwrap();
        assert_eq!(b.added_ms, Some(1000), "kept words keep their metadata");
    }

    #[test]
    fn set_reads_stdin_only_with_a_dash() {
        let (s, _) = temp_store();
        let cmd = parse(&args("set -")).unwrap();
        let r = execute(&s, cmd, || Ok("one\n\n  two  \r\nthree phrase\n".into()), 5).unwrap();
        assert_eq!(r.out, "added one\nadded two\nadded three phrase\nrev 1\n");
    }

    #[test]
    fn empty_stdin_is_refused_without_allow_empty() {
        let (s, _) = temp_store();
        run_cmd(&s, "add keep").unwrap();
        let cmd = parse(&args("set -")).unwrap();
        let e = execute(&s, cmd, || Ok("\n \n".into()), 5).unwrap_err();
        assert_eq!(e.code(), EXIT_USAGE);
        assert_eq!(s.dictionary().unwrap(), ["keep"]);
        let e = run_cmd(&s, "set").unwrap_err();
        assert_eq!(e.code(), EXIT_USAGE);
        assert_eq!(s.dictionary().unwrap(), ["keep"]);
        let r = run_cmd(&s, "set --allow-empty").unwrap();
        assert_eq!(r.out, "removed keep\nrev 2\n");
        assert!(s.dictionary().unwrap().is_empty());
    }

    #[test]
    fn a_stale_revision_conflicts_and_changes_nothing() {
        let (s, _) = temp_store();
        run_cmd(&s, "add a").unwrap();
        let e = run_cmd(&s, "set --expect-rev 0 z").unwrap_err();
        assert_eq!(e.code(), EXIT_CONFLICT);
        assert_eq!(s.dictionary().unwrap(), ["a"]);
        let r = run_cmd(&s, "set --expect-rev 1 z").unwrap();
        assert!(r.changed);
        assert_eq!(s.dictionary().unwrap(), ["z"]);
    }

    #[test]
    fn a_bad_stdin_line_is_a_usage_error() {
        let (s, _) = temp_store();
        let cmd = parse(&args("set -")).unwrap();
        let e = execute(&s, cmd, || Ok(format!("ok\n{}\n", "x".repeat(101))), 5).unwrap_err();
        assert_eq!(e.code(), EXIT_USAGE);
        assert!(s.dictionary().unwrap().is_empty());
    }

    #[test]
    fn case_folds_ascii_only_like_the_table() {
        let (s, _) = temp_store();
        run_cmd(&s, "add \u{c9}lan").unwrap();
        let r = run_cmd(&s, "set \u{c9}lan \u{e9}lan Ayush ayush").unwrap();
        assert!(r.out.contains("added \u{e9}lan"), "{}", r.out);
        assert_eq!(s.dictionary().unwrap().len(), 3);
    }

    #[test]
    fn the_printed_revision_is_the_one_the_write_made() {
        let (s, _) = temp_store();
        let r = run_cmd(&s, "add a").unwrap();
        assert!(r.out.ends_with("rev 1\n"), "{}", r.out);
        let r = run_cmd(&s, "add a").unwrap();
        assert!(r.out.ends_with("rev 1\n"), "{}", r.out);
        let r = run_cmd(&s, "remove a").unwrap();
        assert!(r.out.ends_with("rev 2\n"), "{}", r.out);
        let r = run_cmd(&s, "set b").unwrap();
        assert!(r.out.ends_with("rev 3\n"), "{}", r.out);
    }

    #[test]
    fn a_leading_byte_order_mark_is_dropped() {
        let (s, _) = temp_store();
        let cmd = parse(&args("set -")).unwrap();
        execute(&s, cmd, || Ok("\u{feff}Ayush\nSam\n".into()), 5).unwrap();
        assert_eq!(s.dictionary().unwrap(), ["Ayush", "Sam"]);
    }

    #[test]
    fn help_is_a_command_not_an_error() {
        for line in ["help", "--help", "-h", "add --help", "set -h"] {
            assert_eq!(parse(&args(line)), Ok(Cmd::Help), "{line}");
        }
        let (s, _) = temp_store();
        let r = run_cmd(&s, "help").unwrap();
        assert!(r.out.starts_with("usage: dictap dict list"), "{}", r.out);
        assert!(!r.changed);
        // After `--`, -h is a word.
        assert_eq!(
            parse(&args("add -- -h")),
            Ok(Cmd::Add {
                words: vec!["-h".into()],
                json: false
            })
        );
    }

    #[test]
    fn top_level_help_does_not_start_the_app() {
        assert!(wants_top_help(&args("--help")));
        assert!(wants_top_help(&args("-h")));
        assert!(wants_top_help(&args("help")));
        assert!(!wants_top_help(&args("--history")));
        assert!(!wants_top_help(&[]));
    }

    #[test]
    fn writes_print_json() {
        let (s, _) = temp_store();
        run_cmd(&s, "add Orca").unwrap();
        let r = run_cmd(&s, "add --json Ayush orca Jane Doe").unwrap();
        let v: serde_json::Value = serde_json::from_str(&r.out).unwrap();
        assert_eq!(v["rev"], 2);
        assert_eq!(v["added"], serde_json::json!(["Ayush", "Jane", "Doe"]));
        assert_eq!(v["exists"], serde_json::json!(["orca"]));
        assert_eq!(v["removed"], serde_json::json!([]));
        let r = run_cmd(&s, "remove --json ayush nobody").unwrap();
        let v: serde_json::Value = serde_json::from_str(&r.out).unwrap();
        assert_eq!(v["rev"], 3);
        assert_eq!(v["removed"], serde_json::json!(["Ayush"]));
        assert_eq!(v["not_found"], serde_json::json!(["nobody"]));
        let r = run_cmd(&s, "set --json Orca Sam").unwrap();
        let v: serde_json::Value = serde_json::from_str(&r.out).unwrap();
        assert_eq!(v["added"], serde_json::json!(["Sam"]));
        assert_eq!(v["removed"], serde_json::json!(["Jane", "Doe"]));
    }

    #[test]
    fn list_json_reports_the_budget() {
        let (s, _) = temp_store();
        let r = run_cmd(&s, "list --json").unwrap();
        let v: serde_json::Value = serde_json::from_str(&r.out).unwrap();
        assert_eq!(v["budget"], MAX_VOCAB);
    }

    #[test]
    fn a_repeat_in_one_command_is_reported_once() {
        let (s, _) = temp_store();
        let r = run_cmd(&s, "add Kubernetes kubernetes").unwrap();
        assert_eq!(r.out, "added Kubernetes\nrev 1\n");
        let r = run_cmd(&s, "remove kubernetes KUBERNETES").unwrap();
        assert_eq!(r.out, "removed Kubernetes\nrev 2\n");
    }

    #[test]
    fn parses_the_suggestion_commands() {
        assert_eq!(
            parse(&args("suggestions --json")),
            Ok(Cmd::Suggestions { json: true })
        );
        assert_eq!(
            parse(&args("accept Orca Zed")),
            Ok(Cmd::Accept {
                words: vec!["Orca".into(), "Zed".into()],
                json: false
            })
        );
        assert!(parse(&args("reject")).is_err());
        assert!(parse(&args("accept -")).is_err());
        assert!(parse(&args("suggestions Orca")).is_err());
    }

    #[test]
    fn suggestions_lists_pending_words() {
        let (s, _) = temp_store();
        assert_eq!(run_cmd(&s, "suggestions").unwrap().out, "");
        s.suggest("Orca", Some("orka"), 10).unwrap();
        s.suggest("Orca", None, 20).unwrap();
        assert_eq!(run_cmd(&s, "suggestions").unwrap().out, "Orca\n");
        let r = run_cmd(&s, "suggestions --json").unwrap();
        let v: serde_json::Value = serde_json::from_str(&r.out).unwrap();
        assert_eq!(v["rev"], 0);
        assert_eq!(v["suggestions"][0]["word"], "Orca");
        assert_eq!(v["suggestions"][0]["heard"], "orka");
        assert_eq!(v["suggestions"][0]["count"], 2);
        assert!(!r.changed);
    }

    #[test]
    fn accept_and_reject_report_each_word() {
        let (s, _) = temp_store();
        s.suggest("Orca", None, 10).unwrap();
        s.suggest("Zed", None, 10).unwrap();
        let r = run_cmd(&s, "accept orca Missing orca").unwrap();
        assert_eq!(r.out, "accepted Orca\nnot found Missing\nrev 1\n");
        assert!(r.changed);
        let r = run_cmd(&s, "reject --json Zed Missing").unwrap();
        let v: serde_json::Value = serde_json::from_str(&r.out).unwrap();
        assert_eq!(v["rejected"], serde_json::json!(["Zed"]));
        assert_eq!(v["not_found"], serde_json::json!(["Missing"]));
        assert_eq!(v["rev"], 1);
        assert!(r.changed);
        let r = run_cmd(&s, "reject Zed").unwrap();
        assert_eq!(r.out, "not found Zed\nrev 1\n");
        assert!(!r.changed);
        let r = run_cmd(&s, "accept --json Orca").unwrap();
        let v: serde_json::Value = serde_json::from_str(&r.out).unwrap();
        assert_eq!(
            v["not_found"],
            serde_json::json!(["Orca"]),
            "already accepted"
        );
    }

    #[test]
    fn only_dict_selects_the_cli() {
        assert!(wants_cli(&args("dict list")));
        assert!(!wants_cli(&args("--history")));
        assert!(!wants_cli(&[]));
    }
}
