//! Correction learning: locate a pasted transcript in a text field, then turn
//! the user's later edits to it into dictionary suggestions.
//!
//! Everything here is pure. The UI Automation reads live in `win::uia_watch`.
//! Field text is only ever held in memory for the length of a call; nothing in
//! this module logs or stores it.

use std::collections::HashSet;
use std::sync::OnceLock;

/// Context words kept on each side of the transcript.
const CONTEXT_WORDS: usize = 3;
/// Longest phrase, in words, on either side of a suggested pair.
const MAX_PHRASE: usize = 3;
/// Most pairs suggested from one dictation.
pub const MAX_PAIRS: usize = 3;
/// The alignment is quadratic, so larger regions fall back to prefix/suffix trimming.
const MAX_ALIGN: usize = 200;

/// Reads allowed per dictation, the snapshot included.
pub const MAX_READS: u32 = 10;
/// How long after the paste the watcher keeps looking for edits.
pub const WINDOW_MS: u64 = 20_000;
/// Quiet time after a keystroke before the field is read again.
pub const SETTLE_MS: u64 = 1_500;
/// Worker wake-up interval while waiting.
pub const TICK_MS: u64 = 150;

/// A substitution the user made: `heard` is what dictation produced, `word` what they typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pair {
    pub heard: String,
    pub word: String,
}

/// Where the transcript sat in the snapshot, with the words around it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Anchor {
    before: Vec<String>,
    after: Vec<String>,
    orig: Vec<String>,
}

/// Collapse every run of whitespace (newlines and wraps included) to one space.
#[cfg(test)]
pub fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn words(s: &str) -> Vec<&str> {
    s.split_whitespace().collect()
}

/// Edge punctuation is ignored when comparing; internal punctuation (`Node.js`, `C++`) is kept.
fn key(w: &str) -> &str {
    let t = w.trim_matches(|c: char| !c.is_alphanumeric() && c != '+' && c != '#');
    if t.is_empty() { w } else { t }
}

fn find_all(hay: &[&str], needle: &[&str]) -> Vec<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return Vec::new();
    }
    (0..=hay.len() - needle.len())
        .filter(|&i| hay[i..i + needle.len()] == *needle)
        .collect()
}

/// Locate `transcript` in `snapshot`. Whitespace differences do not matter. The
/// transcript has to occur exactly once, otherwise the position is ambiguous
/// and this returns `None`.
pub fn anchor(snapshot: &str, transcript: &str) -> Option<Anchor> {
    let hay = words(snapshot);
    let needle = words(transcript);
    let hits = find_all(&hay, &needle);
    let [at] = hits[..] else { return None };
    let end = at + needle.len();
    let own = |w: &[&str]| w.iter().map(|s| s.to_string()).collect();
    Some(Anchor {
        before: own(&hay[at.saturating_sub(CONTEXT_WORDS)..at]),
        after: own(&hay[end..(end + CONTEXT_WORDS).min(hay.len())]),
        orig: own(&needle),
    })
}

/// The words between the anchor's context in a later read of the field.
/// `None` when the context is gone or ambiguous, for example if the user edited it.
pub fn region(a: &Anchor, text: &str) -> Option<Vec<String>> {
    let hay = words(text);
    let before: Vec<&str> = a.before.iter().map(String::as_str).collect();
    let after: Vec<&str> = a.after.iter().map(String::as_str).collect();
    let start = if before.is_empty() {
        0
    } else {
        let hits = find_all(&hay, &before);
        let [at] = hits[..] else { return None };
        at + before.len()
    };
    let end = if after.is_empty() {
        hay.len()
    } else {
        let hits = find_all(&hay, &after);
        *hits.iter().find(|&&i| i >= start)?
    };
    Some(hay[start..end].iter().map(|s| s.to_string()).collect())
}

fn common() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| include_str!("learn_words.txt").split_whitespace().collect())
}

/// A phrase is worth suggesting unless it is only common lowercase words,
/// has no letters, or is a single character.
fn worth_suggesting(phrase: &str) -> bool {
    if phrase.chars().count() < 2 || !phrase.chars().any(char::is_alphabetic) {
        return false;
    }
    let lowercase = phrase.chars().all(|c| !c.is_uppercase());
    !(lowercase && phrase.split(' ').all(|w| common().contains(w)))
}

/// An aligned stretch where the two sides differ: `old` and `new` are index ranges.
struct Hunk {
    old: std::ops::Range<usize>,
    new: std::ops::Range<usize>,
}

fn hunks(old: &[&str], new: &[&str]) -> Vec<Hunk> {
    let mut lo = 0;
    while lo < old.len() && lo < new.len() && old[lo] == new[lo] {
        lo += 1;
    }
    let mut hi = 0;
    while hi < old.len() - lo
        && hi < new.len() - lo
        && old[old.len() - 1 - hi] == new[new.len() - 1 - hi]
    {
        hi += 1;
    }
    let (o, n) = (&old[lo..old.len() - hi], &new[lo..new.len() - hi]);
    if o.is_empty() && n.is_empty() {
        return Vec::new();
    }
    if o.len() > MAX_ALIGN || n.len() > MAX_ALIGN {
        return vec![Hunk {
            old: lo..old.len() - hi,
            new: lo..new.len() - hi,
        }];
    }
    // Longest common subsequence table over the middles.
    let w = n.len() + 1;
    let mut t = vec![0u16; (o.len() + 1) * w];
    for i in (0..o.len()).rev() {
        for j in (0..n.len()).rev() {
            t[i * w + j] = if o[i] == n[j] {
                t[(i + 1) * w + j + 1] + 1
            } else {
                t[(i + 1) * w + j].max(t[i * w + j + 1])
            };
        }
    }
    let mut out: Vec<Hunk> = Vec::new();
    let (mut i, mut j) = (0, 0);
    let mut open: Option<(usize, usize)> = None;
    while i < o.len() || j < n.len() {
        let same = i < o.len() && j < n.len() && o[i] == n[j];
        if same {
            if let Some((a, b)) = open.take() {
                out.push(Hunk {
                    old: lo + a..lo + i,
                    new: lo + b..lo + j,
                });
            }
            i += 1;
            j += 1;
            continue;
        }
        open.get_or_insert((i, j));
        if j >= n.len() || (i < o.len() && t[(i + 1) * w + j] >= t[i * w + j + 1]) {
            i += 1;
        } else {
            j += 1;
        }
    }
    if let Some((a, b)) = open {
        out.push(Hunk {
            old: lo + a..lo + o.len(),
            new: lo + b..lo + n.len(),
        });
    }
    out
}

/// Substitution pairs between the pasted words and what the field holds now.
pub fn pairs(a: &Anchor, region: &[String]) -> Vec<Pair> {
    let old: Vec<&str> = a.orig.iter().map(|w| key(w)).collect();
    let new: Vec<&str> = region.iter().map(|w| key(w)).collect();
    let mut out: Vec<Pair> = Vec::new();
    for h in hunks(&old, &new) {
        let (po, pn) = (h.old.len(), h.new.len());
        if !(1..=MAX_PHRASE).contains(&po) || !(1..=MAX_PHRASE).contains(&pn) {
            continue;
        }
        // With no context on a side, the region runs to the edge of the field,
        // so text typed after (or before) the transcript is not a correction.
        let open_end = (a.after.is_empty() && h.old.end == old.len())
            || (a.before.is_empty() && h.old.start == 0);
        if open_end && pn > po {
            continue;
        }
        let heard = old[h.old.clone()].join(" ");
        let word = new[h.new.clone()].join(" ");
        if heard == word || !worth_suggesting(&word) || out.iter().any(|p| p.word == word) {
            continue;
        }
        out.push(Pair { heard, word });
        if out.len() == MAX_PAIRS {
            break;
        }
    }
    out
}

/// What the watcher should do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Wait(u64),
    Read,
    Finish,
}

/// Read budget for one dictation. The clock and the keystroke counter are
/// passed in, so this has no timers of its own and is plain to test.
pub struct Plan {
    start_ms: u64,
    reads: u32,
    read_keys: u32,
    prev_read_keys: u32,
    seen_keys: u32,
    last_key_ms: u64,
    final_used: bool,
}

impl Plan {
    /// Starts at the paste. The snapshot read is already taken and counts against the budget.
    pub fn new(now_ms: u64, keys: u32) -> Plan {
        Plan {
            start_ms: now_ms,
            reads: 1,
            read_keys: keys,
            prev_read_keys: keys,
            seen_keys: keys,
            last_key_ms: now_ms,
            final_used: false,
        }
    }

    pub fn next(&mut self, now_ms: u64, keys: u32) -> Step {
        if keys != self.seen_keys {
            self.seen_keys = keys;
            self.last_key_ms = now_ms;
        }
        if self.reads >= MAX_READS {
            return Step::Finish;
        }
        let dirty = keys != self.read_keys;
        let elapsed = now_ms.saturating_sub(self.start_ms);
        if elapsed >= WINDOW_MS {
            if dirty && !self.final_used {
                self.final_used = true;
                return self.take(keys);
            }
            return Step::Finish;
        }
        if !dirty {
            return Step::Wait(TICK_MS.min(WINDOW_MS - elapsed));
        }
        let quiet = now_ms.saturating_sub(self.last_key_ms);
        if quiet >= SETTLE_MS {
            self.take(keys)
        } else {
            Step::Wait(TICK_MS.min(SETTLE_MS - quiet))
        }
    }

    fn take(&mut self, keys: u32) -> Step {
        self.reads += 1;
        self.prev_read_keys = self.read_keys;
        self.read_keys = keys;
        Step::Read
    }

    /// The read was skipped (target not in front): give the budget back.
    pub fn unread(&mut self) {
        self.reads -= 1;
        self.read_keys = self.prev_read_keys;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(snapshot: &str, transcript: &str) -> Anchor {
        anchor(snapshot, transcript).expect("anchor")
    }

    fn reg(a: &Anchor, text: &str) -> Vec<String> {
        region(a, text).expect("region")
    }

    #[test]
    fn normalize_collapses_whitespace() {
        assert_eq!(normalize("a  b\r\n c\t d "), "a b c d");
    }

    #[test]
    fn anchor_ignores_wrapping_and_spacing() {
        let snap = "intro text hello big\nworld  again outro more";
        let an = a(snap, "hello big world again");
        assert_eq!(an.before, ["intro", "text"]);
        assert_eq!(an.after, ["outro", "more"]);
    }

    #[test]
    fn anchor_requires_exactly_one_occurrence() {
        assert!(anchor("go now. go now", "go now.").is_some());
        assert!(anchor("run it then run it", "run it").is_none());
        assert!(anchor("nothing here", "run it").is_none());
        assert!(anchor("anything", "").is_none());
    }

    #[test]
    fn anchor_counts_overlapping_hits() {
        assert!(anchor("a a a", "a a").is_none());
    }

    #[test]
    fn context_is_capped_at_three_words() {
        let an = a("1 2 3 4 hello world 5 6 7 8", "hello world");
        assert_eq!(an.before, ["2", "3", "4"]);
        assert_eq!(an.after, ["5", "6", "7"]);
    }

    #[test]
    fn region_follows_the_edit() {
        let an = a("see the foo bar baz here and there", "foo bar baz");
        let r = reg(&an, "see the foo Bar baz here and there");
        assert_eq!(r, ["foo", "Bar", "baz"]);
    }

    #[test]
    fn region_survives_text_added_elsewhere() {
        let an = a("x y z one two three p q r", "one two three");
        let r = reg(&an, "NEW LINE\nx y z one 2 three p q r trailing");
        assert_eq!(r, ["one", "2", "three"]);
    }

    #[test]
    fn region_gives_up_when_context_changes_or_is_ambiguous() {
        let an = a("x y z one two three p q r", "one two three");
        assert!(region(&an, "x y one two three p q r").is_none());
        assert!(region(&an, "x y z one two x y z three p q r").is_none());
    }

    #[test]
    fn region_with_no_context_spans_the_field() {
        let an = a("hello world", "hello world");
        assert_eq!(
            reg(&an, "hello there world friend"),
            ["hello", "there", "world", "friend"]
        );
    }

    #[test]
    fn substitution_becomes_a_pair() {
        let an = a("a b c rust acync d e f", "rust acync");
        let r = reg(&an, "a b c rust async d e f");
        assert_eq!(
            pairs(&an, &r),
            [Pair {
                heard: "acync".into(),
                word: "async".into()
            }]
        );
    }

    #[test]
    fn multiword_phrases_up_to_three() {
        let an = a(
            "1 2 3 use get hub actions now 4 5 6",
            "use get hub actions now",
        );
        let r = reg(&an, "1 2 3 use GitHub Actions now 4 5 6");
        assert_eq!(
            pairs(&an, &r),
            [Pair {
                heard: "get hub actions".into(),
                word: "GitHub Actions".into()
            }]
        );
    }

    #[test]
    fn phrases_longer_than_three_words_are_ignored() {
        let an = a("1 2 3 w x y z 4 5 6", "w x y z");
        let r = reg(&an, "1 2 3 Qa Qb Qc Qd Qe 4 5 6");
        assert!(pairs(&an, &r).is_empty());
    }

    #[test]
    fn punctuation_only_changes_are_not_corrections() {
        let an = a("1 2 3 hello world 4 5 6", "hello world");
        let r = reg(&an, "1 2 3 hello, world. 4 5 6");
        assert!(pairs(&an, &r).is_empty());
    }

    #[test]
    fn internal_punctuation_is_kept() {
        let an = a("1 2 3 use node js now 4 5 6", "use node js now");
        let r = reg(&an, "1 2 3 use Node.js now 4 5 6");
        assert_eq!(
            pairs(&an, &r),
            [Pair {
                heard: "node js".into(),
                word: "Node.js".into()
            }]
        );
    }

    #[test]
    fn common_lowercase_words_are_filtered() {
        let an = a("1 2 3 we went there 4 5 6", "we went there");
        let r = reg(&an, "1 2 3 we go there 4 5 6");
        assert!(pairs(&an, &r).is_empty());
    }

    #[test]
    fn capitalised_common_word_still_counts() {
        let an = a("1 2 3 open the notion 4 5 6", "open the notion");
        let r = reg(&an, "1 2 3 open the Notion 4 5 6");
        assert_eq!(
            pairs(&an, &r),
            [Pair {
                heard: "notion".into(),
                word: "Notion".into()
            }]
        );
    }

    #[test]
    fn numbers_and_single_characters_are_filtered() {
        let an = a("1 2 3 cost five dollars 4 5 6", "cost five dollars");
        assert!(pairs(&an, &reg(&an, "1 2 3 cost 5 dollars 4 5 6")).is_empty());
        let an = a("1 2 3 is a test 4 5 6", "is a test");
        assert!(pairs(&an, &reg(&an, "1 2 3 is x test 4 5 6")).is_empty());
    }

    #[test]
    fn at_most_three_pairs() {
        let an = a(
            "1 2 3 aa1 bb bb2 cc cc3 dd dd4 ee 4 5 6",
            "aa1 bb bb2 cc cc3 dd dd4 ee",
        );
        let r = reg(&an, "1 2 3 Aa1 bb Bb2 cc Cc3 dd Dd4 ee 4 5 6");
        let p = pairs(&an, &r);
        assert_eq!(p.len(), MAX_PAIRS);
        assert_eq!(p[0].word, "Aa1");
    }

    #[test]
    fn text_typed_after_an_open_end_is_not_a_correction() {
        let an = a("hello world", "hello world");
        let r = reg(&an, "hello world and then Zorp");
        assert!(pairs(&an, &r).is_empty());
        // ...but a real substitution at the open end is.
        let r = reg(&an, "hello Wurld");
        assert_eq!(
            pairs(&an, &r),
            [Pair {
                heard: "world".into(),
                word: "Wurld".into()
            }]
        );
    }

    #[test]
    fn deleting_words_is_not_a_correction() {
        let an = a("1 2 3 keep the old word 4 5 6", "keep the old word");
        assert!(pairs(&an, &reg(&an, "1 2 3 keep the word 4 5 6")).is_empty());
    }

    #[test]
    fn oversized_regions_fall_back_to_trimming() {
        let long: Vec<String> = (0..400).map(|i| format!("w{i}")).collect();
        let text = long.join(" ");
        let an = a(&format!("x y z {text} p q r"), &text);
        let mut edited = long.clone();
        edited[200] = "Zork".into();
        let r = reg(&an, &format!("x y z {} p q r", edited.join(" ")));
        assert_eq!(
            pairs(&an, &r),
            [Pair {
                heard: "w200".into(),
                word: "Zork".into()
            }]
        );
    }

    // Read budget.

    fn run(plan: &mut Plan, now: u64, keys: u32) -> Step {
        plan.next(now, keys)
    }

    #[test]
    fn idle_field_is_never_read_again() {
        let mut p = Plan::new(0, 5);
        for t in (0..WINDOW_MS).step_by(TICK_MS as usize) {
            assert!(matches!(run(&mut p, t, 5), Step::Wait(_)));
        }
        assert_eq!(run(&mut p, WINDOW_MS, 5), Step::Finish);
    }

    #[test]
    fn reads_after_a_burst_settles() {
        let mut p = Plan::new(0, 0);
        assert!(matches!(run(&mut p, 1_000, 1), Step::Wait(_)));
        assert!(matches!(run(&mut p, 1_200, 4), Step::Wait(_)));
        // 1.5 s after the last key at t=1200.
        assert!(matches!(run(&mut p, 2_600, 4), Step::Wait(_)));
        assert_eq!(run(&mut p, 2_700, 4), Step::Read);
        // Clean again until more keys arrive.
        assert!(matches!(run(&mut p, 2_900, 4), Step::Wait(_)));
    }

    #[test]
    fn keys_during_a_read_keep_it_dirty() {
        let mut p = Plan::new(0, 0);
        run(&mut p, 100, 1);
        assert_eq!(run(&mut p, 1_700, 1), Step::Read);
        run(&mut p, 1_800, 2);
        assert_eq!(run(&mut p, 3_400, 2), Step::Read);
    }

    #[test]
    fn budget_is_ten_reads_with_the_snapshot_counted() {
        let mut p = Plan::new(0, 0);
        let (mut t, mut k, mut reads) = (0u64, 0u32, 0);
        // One keystroke, then the field settles and gets read; repeated.
        while t + SETTLE_MS < WINDOW_MS {
            k += 1;
            t += 100;
            if run(&mut p, t, k) == Step::Finish {
                break;
            }
            t += SETTLE_MS;
            match run(&mut p, t, k) {
                Step::Read => reads += 1,
                Step::Finish => break,
                Step::Wait(_) => panic!("settled field was not read"),
            }
        }
        assert_eq!(reads + 1, MAX_READS);
        assert_eq!(run(&mut p, t + 100, k + 1), Step::Finish);
    }

    #[test]
    fn one_final_read_after_the_deadline_only_if_dirty() {
        let mut p = Plan::new(0, 0);
        run(&mut p, 19_000, 1);
        assert_eq!(run(&mut p, WINDOW_MS + 10, 1), Step::Read);
        assert_eq!(run(&mut p, WINDOW_MS + 20, 2), Step::Finish);

        let mut p = Plan::new(0, 0);
        assert_eq!(run(&mut p, WINDOW_MS + 10, 0), Step::Finish);
    }

    #[test]
    fn skipped_read_returns_its_budget() {
        let mut p = Plan::new(0, 0);
        run(&mut p, 100, 1);
        assert_eq!(run(&mut p, 1_700, 1), Step::Read);
        p.unread();
        assert_eq!(run(&mut p, 1_850, 1), Step::Read);
    }

    #[test]
    fn word_list_is_lowercase_single_tokens() {
        for w in include_str!("learn_words.txt").split_whitespace() {
            assert_eq!(w, w.to_lowercase(), "{w}");
        }
        assert!(common().contains("the"));
        assert!(!common().contains("kubernetes"));
    }
}
