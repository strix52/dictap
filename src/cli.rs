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
       dictap dict add <word>...
       dictap dict remove <word>...
       dictap dict set [--expect-rev N] [--allow-empty] (<word>... | -)

Words are 1 to 100 characters. Quote a phrase to keep it as one word.
`set -` reads one word per line from stdin.";

#[derive(Debug, PartialEq)]
pub enum Words {
    Args(Vec<String>),
    Stdin,
}

#[derive(Debug, PartialEq)]
pub enum Cmd {
    List {
        json: bool,
    },
    Add(Vec<String>),
    Remove(Vec<String>),
    Set {
        expect_rev: Option<i64>,
        allow_empty: bool,
        words: Words,
    },
}

/// Whether `args` (the process arguments after the program name) ask for the CLI.
pub fn wants_cli(args: &[String]) -> bool {
    args.first().is_some_and(|a| a == "dict")
}

/// Parses the arguments after `dict`. The error is a message for stderr.
pub fn parse(args: &[String]) -> Result<Cmd, String> {
    let (name, rest) = args.split_first().ok_or("missing command")?;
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
            ("list", "--json") => json = true,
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
        "add" | "remove" if stdin => Err(format!("`{name}` doesn't read stdin; pass the words")),
        "add" if words.is_empty() => Err("`add` needs at least one word".into()),
        "remove" if words.is_empty() => Err("`remove` needs at least one word".into()),
        "add" => Ok(Cmd::Add(words)),
        "remove" => Ok(Cmd::Remove(words)),
        "set" if stdin && !words.is_empty() => Err("`set` takes words or `-`, not both".into()),
        "set" => Ok(Cmd::Set {
            expect_rev,
            allow_empty,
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

fn has(list: &[String], w: &str) -> bool {
    list.iter().any(|k| k.to_lowercase() == w.to_lowercase())
}

/// One word per line: stdin text to words. Blank lines are skipped.
fn stdin_words(text: &str) -> Result<Vec<String>, Fail> {
    let mut out = Vec::new();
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
    let rev_line = |store: &Store, out: &mut String| -> Result<(), Fail> {
        out.push_str(&format!("rev {}\n", store.dict_rev().map_err(db)?));
        Ok(())
    };
    match cmd {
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
                out = serde_json::json!({ "rev": rev, "words": words }).to_string();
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
        Cmd::Add(words) => {
            let change = store.edit_dictionary(&words, &[], now_ms).map_err(db)?;
            let mut seen: Vec<String> = Vec::new();
            for w in words {
                if has(&seen, &w) {
                    continue;
                }
                let verb = if has(&change.added, &w) {
                    "added"
                } else {
                    "exists"
                };
                out.push_str(&format!("{verb} {w}\n"));
                seen.push(w);
            }
            rev_line(store, &mut out)?;
            Ok(Reply {
                out,
                changed: !change.added.is_empty(),
            })
        }
        Cmd::Remove(words) => {
            let change = store.edit_dictionary(&[], &words, now_ms).map_err(db)?;
            let mut seen: Vec<String> = Vec::new();
            for w in words {
                if has(&seen, &w) {
                    continue;
                }
                match change
                    .removed
                    .iter()
                    .find(|r| r.to_lowercase() == w.to_lowercase())
                {
                    Some(stored) => out.push_str(&format!("removed {stored}\n")),
                    None => out.push_str(&format!("not found {w}\n")),
                }
                seen.push(w);
            }
            rev_line(store, &mut out)?;
            Ok(Reply {
                out,
                changed: !change.removed.is_empty(),
            })
        }
        Cmd::Set {
            expect_rev,
            allow_empty,
            words,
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
            let DictChange { added, removed } = store
                .replace_dictionary(&words, expect_rev, now_ms)
                .map_err(|e| match e {
                    DictError::Conflict { current } => Fail::Conflict(format!(
                        "The dictionary changed: expected revision {}, now {current}. \
                         List it again and retry.",
                        expect_rev.unwrap_or_default()
                    )),
                    DictError::Db(e) => db(e),
                })?;
            for w in &removed {
                out.push_str(&format!("removed {w}\n"));
            }
            for w in &added {
                out.push_str(&format!("added {w}\n"));
            }
            rev_line(store, &mut out)?;
            Ok(Reply {
                out,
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
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, SetConsoleOutputCP,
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
        let _ = SetConsoleOutputCP(65001);
    }
    if let Ok(mut con) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
        let _ = con.write_all(text.as_bytes());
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
            Ok(Cmd::Add(vec!["Ayush".into(), "Orca".into()]))
        );
        assert_eq!(parse(&args("remove x")), Ok(Cmd::Remove(vec!["x".into()])));
        assert_eq!(
            parse(&args("set --expect-rev 4 a b")),
            Ok(Cmd::Set {
                expect_rev: Some(4),
                allow_empty: false,
                words: Words::Args(vec!["a".into(), "b".into()])
            })
        );
        assert_eq!(
            parse(&args("set -")),
            Ok(Cmd::Set {
                expect_rev: None,
                allow_empty: false,
                words: Words::Stdin
            })
        );
        assert_eq!(
            parse(&args("set --allow-empty")),
            Ok(Cmd::Set {
                expect_rev: None,
                allow_empty: true,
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
            "add --json a",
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
            Ok(Cmd::Add(vec!["--json".into()]))
        );
    }

    #[test]
    fn a_phrase_is_one_word() {
        let cmd = parse(&["add".into(), " Jane Doe ".into()]).unwrap();
        assert_eq!(cmd, Cmd::Add(vec!["Jane Doe".into()]));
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
    fn only_dict_selects_the_cli() {
        assert!(wants_cli(&args("dict list")));
        assert!(!wants_cli(&args("--history")));
        assert!(!wants_cli(&[]));
    }
}
