//! Experimental prompt labels, opt-in. Plain word rules, no model: `go` is a prompt that only tells the agent to go on
//! (or checks on it), `question` one that asks for information rather than a change. Both are tuned to be right at
//! least nine times in ten and miss more than they catch, so counts of them are lower bounds.
//!
//! Only the flags leave the computer. The preview stays on it for `kairos labels`, and kairosd takes the labels off a
//! prompt before writing it to the log.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

/// Bumped whenever a rule changes, since a label can't be worked out again later (the text never leaves).
pub const VERSION: u32 = 1;
const PREVIEW_CHARS: usize = 80;
const ON_FILE: &str = "labels-on";
/// The labeled prompts kairosd keeps on this computer while labels are on.
pub const ROWS_FILE: &str = "labels.jsonl";

static ON: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Labels {
    pub v: u32,
    pub go: bool,
    pub question: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub preview: String,
}

/// One labeled prompt as kept in ROWS_FILE. `hash` is the hash of the prompt's event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub hash: String,
    pub ts: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(flatten)]
    pub labels: Labels,
    #[serde(default)]
    pub sent: bool,
}

pub fn read_rows(dir: &Path) -> Vec<Row> {
    try_read_rows(dir).unwrap_or_default()
}

pub fn try_read_rows(dir: &Path) -> std::io::Result<Vec<Row>> {
    // Lossy: a row torn mid-character by a crash costs that row, not the whole file.
    let bytes = std::fs::read(dir.join(ROWS_FILE))?;
    Ok(String::from_utf8_lossy(&bytes).lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
}

/// Whether prompts get labels in this process. kairosd sets it from what the server says; short-lived commands that
/// read prompts set it from the file kairosd leaves.
pub fn set_on(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

pub fn on_file(dir: &Path) -> PathBuf {
    dir.join(ON_FILE)
}

pub fn load_on(dir: &Path) {
    set_on(on_file(dir).exists());
}

pub fn label(text: &str) -> Option<Labels> {
    if text.trim().is_empty() {
        return None;
    }
    let t = clean(text);
    let lower = text.to_lowercase();
    let attached = ["[image #", "[pasted text #", "<pasted_content"].iter().any(|a| lower.contains(a));
    let go = is_go(&t, attached);
    Some(Labels { v: VERSION, go, question: !go && is_question(&t), preview: preview(text) })
}

fn preview(text: &str) -> String {
    let one = strip_blocks(text).split_whitespace().collect::<Vec<_>>().join(" ").replace(char::is_control, "");
    if one.chars().count() <= PREVIEW_CHARS {
        return one;
    }
    one.chars().take(PREVIEW_CHARS - 1).collect::<String>() + "\u{2026}"
}

const BLOCKS: [&str; 5] = ["pasted_content", "ide_", "system-reminder", "command-", "local-command-"];

/// Drops pastes and the blocks harnesses add around a prompt (`<tag …>…</tag>`, or to the end when never closed).
fn strip_blocks(t: &str) -> String {
    let mut out = String::with_capacity(t.len());
    let mut rest = t;
    while let Some(j) = rest.find('<') {
        let after = &rest[j + 1..];
        let name_len = after.find(|c: char| !(c.is_ascii_lowercase() || c == '_' || c == '-')).unwrap_or(after.len());
        let tag = &after[..name_len];
        if tag.is_empty() || !BLOCKS.iter().any(|b| tag.starts_with(b)) {
            out.push_str(&rest[..=j]);
            rest = after;
            continue;
        }
        out.push_str(&rest[..j]);
        let close = format!("</{tag}>");
        match rest[j..].find(&close) {
            Some(k) => {
                rest = &rest[j + k + close.len()..];
                out.push(' ');
            }
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

fn strip_spans(t: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(t.len());
    let mut rest = t;
    while let Some(j) = rest.find(open) {
        let Some(k) = rest[j + open.len()..].find(close) else { break };
        out.push_str(&rest[..j]);
        out.push(' ');
        rest = &rest[j + open.len() + k + close.len()..];
    }
    out.push_str(rest);
    out
}

fn noise(tok: &str) -> bool {
    if ["http://", "https://", "www."].iter().any(|p| tok.starts_with(p)) {
        return true;
    }
    let core = tok.trim_start_matches(['(', '"', '\'', '[', '<']);
    ["/", "~/", "./", "../"].iter().any(|p| core.starts_with(p)) && core.matches('/').count() >= 2
}

/// "noooo" and "yesss" read like "noo" and "yess".
fn squeeze(t: &str) -> String {
    let mut out: Vec<char> = Vec::with_capacity(t.len());
    for c in t.chars() {
        let n = out.len();
        if n >= 2 && out[n - 1] == c && out[n - 2] == c && (c.is_alphanumeric() || c == '_') {
            continue;
        }
        out.push(c);
    }
    out.into_iter().collect()
}

fn clean(text: &str) -> String {
    let t = strip_blocks(text).to_lowercase().replace('\u{2019}', "'");
    let t = strip_spans(&t, "[image #", "]");
    let t = strip_spans(&t, "[pasted text #", "]");
    let t = strip_spans(&t, "`", "`");
    squeeze(&t.split_whitespace().filter(|w| !noise(w)).collect::<Vec<_>>().join(" "))
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '\''
}

/// Words and question marks. With `lists`, the "1." or "2)" that numbers a list is left out.
fn words(t: &str, lists: bool) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (i, c) in t.char_indices() {
        if word_char(c) {
            start.get_or_insert(i);
            continue;
        }
        if let Some(s) = start.take() {
            let w = &t[s..i];
            let marker = lists
                && w.len() <= 2
                && w.chars().all(|c| c.is_ascii_digit())
                && matches!(c, '.' | ')')
                && (s == 0 || t[..s].ends_with(' '));
            if !marker {
                out.push(w);
            }
        }
        if c == '?' {
            out.push("?");
        }
    }
    if let Some(s) = start {
        out.push(&t[s..]);
    }
    out
}

/// A pattern is slots split by spaces. A slot lists its choices with `|` and joins the words of one choice with
/// `_`; `?` before it makes it optional and `*` lets it repeat. In a word, `@` stands for any word, `x@` for any word
/// starting with x and `@x` for any word ending in it.
struct Slot<'a> {
    repeat: u8,
    alts: Vec<Vec<&'a str>>,
}

fn parse(pat: &str) -> Vec<Slot<'_>> {
    pat.split(' ')
        .map(|s| {
            let (repeat, s) = match s.as_bytes().first() {
                Some(b'?') => (b'?', &s[1..]),
                Some(b'*') => (b'*', &s[1..]),
                _ => (0, s),
            };
            Slot { repeat, alts: s.split('|').map(|a| a.split('_').collect()).collect() }
        })
        .collect()
}

fn word_ok(p: &str, w: &str) -> bool {
    if p == "@" {
        return true;
    }
    if let Some(head) = p.strip_suffix('@') {
        return w.starts_with(head);
    }
    if let Some(tail) = p.strip_prefix('@') {
        return w.ends_with(tail);
    }
    p == w
}

fn fits(slots: &[Slot], ws: &[&str], whole: bool) -> bool {
    let Some((s, rest)) = slots.split_first() else { return !whole || ws.is_empty() };
    let after = |at: usize| {
        s.alts
            .iter()
            .filter(move |alt| alt.len() <= ws.len() - at && alt.iter().zip(&ws[at..]).all(|(p, w)| word_ok(p, w)))
            .map(move |alt| at + alt.len())
    };
    if s.repeat != b'*' {
        return (s.repeat == b'?' && fits(rest, ws, whole)) || after(0).any(|at| fits(rest, &ws[at..], whole));
    }
    // A loop, not recursion: a prompt can be thousands of words that all fit one repeated slot.
    let mut reached = vec![false; ws.len() + 1];
    let mut todo = vec![0];
    reached[0] = true;
    while let Some(at) = todo.pop() {
        if fits(rest, &ws[at..], whole) {
            return true;
        }
        for next in after(at) {
            if !std::mem::replace(&mut reached[next], true) {
                todo.push(next);
            }
        }
    }
    false
}

fn full(ws: &[&str], pat: &str) -> bool {
    fits(&parse(pat), ws, true)
}

fn prefix(ws: &[&str], pat: &str) -> bool {
    fits(&parse(pat), ws, false)
}

fn anywhere(ws: &[&str], pat: &str) -> bool {
    let slots = parse(pat);
    (0..ws.len()).any(|i| fits(&slots, &ws[i..], false))
}

const GO_WORDS: [&str; 115] = [
    "y", "ye", "yea", "yeah", "yes", "yep", "yup", "ya", "yas", "ok", "okay", "oki", "okie", "okii", "k", "kk", "sure",
    "go", "continue", "proceed", "next", "done", "lgtm", "perfect", "great", "nice", "cool", "good", "awesome", "amazing",
    "thanks", "thank", "ty", "thx", "tysm", "alright", "fine", "please", "pls", "plz", "ahead", "it", "do", "keep",
    "going", "carry", "on", "again", "retry", "ready", "yess", "haan", "ha", "han", "theek", "hai", "chalo", "accha",
    "thik", "si", "sí", "dale", "sigue", "continua", "continúa", "listo", "vale", "oui", "ja", "jo", "da", "evet",
    "tamam", "نعم", "ايوه", "اه", "ايوا", "تمام", "يلا", "كمل", "اوكي", "طيب", "ماشي", "so", "oh", "hey", "hi", "hmm",
    "bruh", "then", "now", "here", "i", "you", "me", "this", "that", "actually", "all", "of", "them", "both", "whatever",
    "love", "just", "and", "lol", "can", "are", "allowed", "allow", "alow", "approve", "approved", "rety",
];
/// Where GO_WORDS stops being words that say go on their own and becomes filler allowed around them.
const GO_CORE: usize = 83;
const GO_EXTRA: [&str; 4] = ["i'l", "we", "us", "way"];
const GO_PHRASES: [&str; 36] = [
    "i'll allow it", "i'll allow", "ill allow", "i will allow", "can you continue", "next thing", "next step",
    "next steps", "what's next", "whats next", "do the fix", "the fix", "start", "go with", "sounds great", "do it",
    "go ahead", "go on", "keep going", "carry on", "sounds good", "looks good", "makes sense", "try again", "try now",
    "go for it", "lets go", "let's go", "ship it", "same", "both", "all of them", "the first one", "the second one",
    "first one", "second one",
];

fn go_core(w: &str) -> bool {
    GO_WORDS[..GO_CORE].contains(&w)
}

fn go_filler(w: &str) -> bool {
    GO_WORDS.contains(&w) || GO_EXTRA.contains(&w)
}

const STATUS_CORES: [&str; 12] = [
    "done|finished|ready|working|running|progress|status|update|eta|stuck",
    "still_running|still_working|any_update|taking_so_long|how_long",
    "why is it taking ?so|super|this|that long",
    "when will it|they|this be done|ready|finished",
    "is everything good|ok|okay|fine",
    "what's|whats|what_is ?the progress|status|next ?here|now|on_it|on_this|on_that|on_the_@",
    "any|check progress ?here|on_it|on_this|on_that|on_the_@",
    "next step|steps",
    "still running|working|going|on_it",
    "did you|it push|deploy|commit|finish|ship|merge|release|work ?it",
    "is|has it|this|that ?been released|deployed|pushed|live|done|merged|finished|shipped",
    "so you deployed|pushed|finished|merged|committed|shipped",
];
const ITEM: &str = "a|b|c|d|1|2|3|4|5|6|7|8|9";

/// "done?", "any progress on the tests?", "did you push?": checking on the agent.
fn status(ws: &[&str]) -> bool {
    let ws: Vec<&str> = ws.iter().copied().filter(|w| *w != "?").collect();
    STATUS_CORES.iter().any(|c| full(&ws, &format!("*is_it|are_you|r_u|u|so|oki|ok|hey|hi|and {c} ?yet|now|then")))
}

fn is_go(t: &str, attached: bool) -> bool {
    let mut ws: Vec<&str> = words(t, true).into_iter().filter(|w| *w != "?").collect();
    if ws.is_empty() {
        return false;
    }
    // "can i do it", "i can do it": the person means to. "do this" next to an attachment is about the attachment.
    if ws.windows(2).any(|w| matches!(w, ["can", "i"] | ["i", "can"]) || (attached && w == ["do", "this"])) {
        return false;
    }
    if status(&ws) || full(&ws, &format!("?option|opt|choice|number {ITEM}|one|two|three *{ITEM}|and")) {
        return true;
    }
    // "are you ok" asks after the agent. The checks that count, like "are you done", matched above.
    if ws.starts_with(&["are", "you"]) || ws.starts_with(&["r", "u"]) {
        return false;
    }
    if ws.len() > 8 {
        return false;
    }
    let mut hit = false;
    for p in GO_PHRASES {
        let p: Vec<&str> = p.split(' ').collect();
        let mut kept = Vec::with_capacity(ws.len());
        let mut i = 0;
        while i < ws.len() {
            if ws[i..].starts_with(&p) {
                hit = true;
                i += p.len();
            } else {
                kept.push(ws[i]);
                i += 1;
            }
        }
        ws = kept;
    }
    (hit || ws.iter().any(|w| go_core(w))) && ws.iter().all(|w| go_filler(w))
}

/// Sentences of the cleaned text, also split where "also", "then", "btw", "+" or "-" starts a new thought.
fn sentences(t: &str) -> Vec<String> {
    let chunks: Vec<&str> = t.split(' ').collect();
    let mut out = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    let mut skip = false;
    for (k, c) in chunks.iter().enumerate() {
        if std::mem::take(&mut skip) {
            continue;
        }
        let and_also = *c == "and" && chunks.get(k + 1) == Some(&"also");
        if !cur.is_empty() && (["also", "then", "btw", "+", "-"].contains(c) || and_also) {
            out.push(cur.join(" "));
            cur.clear();
            skip = and_also;
            continue;
        }
        if !c.is_empty() {
            cur.push(c);
        }
        if c.ends_with(['?', '.', '!']) && !cur.is_empty() {
            out.push(cur.join(" "));
            cur.clear();
        }
    }
    if !cur.is_empty() {
        out.push(cur.join(" "));
    }
    out
}

const LEAD: [&str; 30] = [
    "so", "oki", "ok", "okay", "wait", "hi", "hey", "hello", "also", "and", "but", "btw", "ahh", "ah", "hmm", "huh", "oh",
    "ye", "yeah", "yea", "yes", "amazing", "nice", "cool", "great", "then", "now", "well", "bro", "actually",
];
const REQUEST: [&str; 6] = [
    "can|could|would|will|wanna|can't|cant you|u|we|ya",
    "pls|please|plz",
    "do_you_mind|mind",
    "can|could|may i get|have|see",
    "what should i say|write|reply|send|tell",
    "do|did|are|have you understand|remember|get_it|aware|know_what_i_mean",
];
/// Asking for something written or picked, not for an answer: "how do I say this to her", "suggest names".
const CONTENT: [&str; 7] = [
    "explain this|it|that to",
    "say|write|reply|tell ?to him|her|them|@'s",
    "in a message|dm|reply|tweet|post",
    "best ideas",
    "suggest@",
    "give it|them|me",
    "draft",
];
const GREET: &str = "hi|hey|hello|dear|thanks_so_much|thank_you_for";
const RUDE: [&str; 7] = ["wtf", "tf", "bruh", "ffs", "omg", "lol", "lmao"];
const QFORM: [&str; 6] = [
    "why|wdym|explain",
    "how to|do|does|did|can|could|is|are|was|were|would|should|will|much|many|long|come|about|so",
    "what's|whats",
    "what is|are|does|do|did|was|were|would|should|will|happens|if|about|exactly|kind|type",
    "which|where|when|who|whose is|are|do|does|did|was|were|will|would|should|can|could|has|have",
    "is_there|are_there|is_it_possible|do_you_know|any_idea|in_your_opinion|could_i|should_we|do_i|do_we|does_it|does_this|is_it|is_this|are_they|did_he|did_she|did_they|did_we|did_i",
];
const AUX: &str = "do|did|does|is|are|was|were|should|has|have|isn't|aren't|doesn't|don't|didn't|wasn't|shouldn't";
const SUBJ: &str = "you|u|i|we|they|he|she|this|that|these|those|there|the|my|our|your|his|her|their|any|all|people|someone|anyone|everything|anything|everyone";

fn strip_lead<'a>(ws: &'a [&'a str]) -> &'a [&'a str] {
    let mut i = 0;
    while i < ws.len() {
        let w = ws[i];
        if LEAD.contains(&w) || (w.len() <= 2 && w.chars().all(|c| c.is_ascii_digit())) {
            i += 1;
        } else if w == "i" && ws.get(i + 1) == Some(&"mean") {
            i += 2;
        } else {
            break;
        }
    }
    &ws[i..]
}

fn is_question(t: &str) -> bool {
    let long = t.split_whitespace().count() > 60;
    let mut ss = sentences(t);
    // A greeting further in means a message pasted in to answer: only the person's own first line counts.
    if ss.iter().skip(1).any(|x| prefix(&words(x, false), GREET)) {
        ss.truncate(1);
    }
    for raw in &ss {
        let all = words(raw, false);
        let lead = strip_lead(&all);
        let asked = lead.last() == Some(&"?");
        let ws: Vec<&str> = lead.iter().copied().filter(|w| *w != "?").collect();
        if ws.is_empty() || (long && !asked) {
            continue;
        }
        if REQUEST.iter().any(|p| prefix(&ws, p)) || status(&ws) || CONTENT.iter().any(|p| anywhere(&ws, p)) {
            continue;
        }
        // Frustration and pushback ("why the hell…", "that's the date though?") aren't asking to be told something.
        if ws.iter().any(|w| RUDE.contains(w) || w.starts_with("fuck")) || raw.contains(['\u{1f62d}', '\u{1f480}']) {
            continue;
        }
        let last = ws[ws.len() - 1];
        if ws.iter().any(|w| ["pls", "please", "plz"].contains(w))
            || (asked && ["tho", "though", "no", "ok", "okay"].contains(&last))
        {
            continue;
        }
        // "how about we add a login page" proposes it.
        if prefix(&ws, "how about we|you|u|adding|making|using") {
            continue;
        }
        let n = ws.len();
        if QFORM.iter().any(|p| prefix(&ws, p)) && (asked || n >= 3) {
            return true;
        }
        if !asked {
            continue;
        }
        if (n >= 2 && ws[0] == "which") || prefix(&ws, "would|will it") {
            return true;
        }
        if prefix(&ws, &format!("{AUX} {SUBJ}")) || (prefix(&ws, &format!("{AUX} it")) && ws.get(2) != Some(&"with")) {
            return true;
        }
        let tag = ["right", "correct", "or"].contains(&last)
            || (n >= 2 && ws[n - 2] == "or" && (["not", "what"].contains(&last) || last.starts_with("nah")));
        if tag && (4..=20).contains(&n) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(text: &str) -> (bool, bool) {
        let l = label(text).unwrap();
        (l.go, l.question)
    }

    #[test]
    fn go_aheads() {
        for t in [
            "yes",
            "ye do it",
            "oki go",
            "continue",
            "continue?",
            "go ahead",
            "lgtm",
            "Yesss!!",
            "thanks, perfect",
            "done?",
            "is it done yet?",
            "any progress on the tests?",
            "did you push?",
            "what's next",
            "option 2",
            "1. a 2. b",
            "b and c",
            "try again and i'll allow it",
            "the first one",
            "si dale",
            "تمام كمل",
        ] {
            assert_eq!(flags(t), (true, false), "{t}");
        }
    }

    #[test]
    fn instructions_are_not_go_aheads() {
        for t in [
            "yes but keep the old API",
            "commit and push",
            "deploy",
            "do it in rust",
            "use the second table and keep the migration as it is",
            "hi",
            "fix the login bug please",
        ] {
            assert_eq!(flags(t), (false, false), "{t}");
        }
    }

    #[test]
    fn questions() {
        for t in [
            "why does the build fail?",
            "how does the hash chain work",
            "what's the difference between a span and a session?",
            "is there a way to do this without a migration?",
            "which file handles auth?",
            "explain this error to me like I'm new",
            "why is it slow? then fix it",
            "ok so how do I run the tests",
            "the cache is per user, right?",
            "does it need admin rights?",
            "will it work on windows?",
            "wait, are we storing the raw token?",
        ] {
            assert_eq!(flags(t), (false, true), "{t}");
        }
    }

    #[test]
    fn offers_proposals_and_attachments_are_neither() {
        for t in [
            "can i do it?",
            "i can do it",
            "are you ok",
            "are you sure",
            "r u ok",
            "do this [Image #1]",
            "how about we add a login page",
        ] {
            assert_eq!(flags(t), (false, false), "{t}");
        }
        for t in ["do this", "are you done?", "are you ready?", "[Image #2] do it"] {
            assert_eq!(flags(t), (true, false), "{t}");
        }
        assert_eq!(flags("how about windows?"), (false, true));
    }

    #[test]
    fn requests_and_pushback_are_not_questions() {
        for t in [
            "can you add a dark mode?",
            "could you fix the tests?",
            "how do I say this to him in a message?",
            "suggest some names for it?",
            "why the hell is it still broken wtf",
            "that's the date i set though?",
            "is there any way to get the old version pls?",
            "do it with the second table?",
            "what a mess",
        ] {
            assert_eq!(flags(t), (false, false), "{t}");
        }
    }

    #[test]
    fn a_pasted_message_with_questions_only_counts_the_typed_line() {
        let t = "reply to this for me. Hi there, how do I link my account? And why is it pending?";
        assert_eq!(flags(t), (false, false));
    }

    #[test]
    fn pastes_links_paths_and_code_are_left_out() {
        assert_eq!(flags("yes <pasted_content id=\"1\">why does this fail? error at line 3</pasted_content>"), (true, false));
        assert_eq!(flags("ok https://example.com/a?b=c"), (true, false));
        assert_eq!(flags("[Image #2] continue"), (true, false));
        assert_eq!(flags("go ahead `why?`"), (true, false));
        assert_eq!(flags("ok ~/projects/app/src"), (true, false));
    }

    #[test]
    fn long_prompts_need_a_question_mark() {
        let filler = "the page should load the rows from the cache and keep them sorted by date ".repeat(6);
        assert_eq!(flags(&format!("{filler}. why it works that way is up to you.")), (false, false));
        assert_eq!(flags(&format!("{filler}. how does the cache expire?")), (false, true));
    }

    #[test]
    fn the_preview_is_one_short_line_without_pastes() {
        let l = label("fix   the\nlogin <pasted_content id=\"9\">secret log</pasted_content> bug").unwrap();
        assert_eq!(l.preview, "fix the login bug");
        let long = label(&"word ".repeat(40)).unwrap().preview;
        assert_eq!(long.chars().count(), PREVIEW_CHARS);
        assert!(long.ends_with('\u{2026}'));
        assert!(label("  \n ").is_none());
    }

    #[test]
    fn patterns_match_whole_words_options_and_repeats() {
        assert!(full(&["so", "is", "it", "done", "now"], "*is_it|so done ?now"));
        assert!(!full(&["done", "now", "pls"], "done ?now"));
        assert!(prefix(&["suggestions", "for", "this"], "suggest@"));
        assert!(anywhere(&["tell", "zach's", "team"], "tell ?to @'s"));
        assert!(!prefix(&["hide", "this"], "hi"));
    }

    #[test]
    fn the_preview_is_never_in_the_json_when_empty() {
        let l = Labels { v: VERSION, go: true, question: false, preview: String::new() };
        assert_eq!(serde_json::to_string(&l).unwrap(), r#"{"v":1,"go":true,"question":false}"#);
    }

    #[test]
    fn a_long_run_of_one_word_fits_on_a_small_stack() {
        // kairosd reads prompts on threads with the default 2 MiB stack.
        let run = std::thread::Builder::new().stack_size(2 << 20).spawn(|| {
            for w in ["ok ", "1 ", "u "] {
                assert!(label(&(w.repeat(50_000) + "?")).is_some());
            }
        });
        run.unwrap().join().unwrap();
    }

    #[test]
    fn the_preview_has_no_control_characters() {
        assert_eq!(label("make it \u{1b}[31mred\u{7}").unwrap().preview, "make it [31mred");
    }

    #[test]
    fn a_torn_row_loses_only_itself() {
        let dir = std::env::temp_dir().join(format!("kairos-core-labels-torn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = |ts: f64| {
            let r = Row { hash: format!("h{ts}"), ts, harness: None, project: None, labels: label("why is café slow?").unwrap(), sent: false };
            serde_json::to_string(&r).unwrap() + "\n"
        };
        let torn = row(2.0);
        let cut = torn.find("é").unwrap() + 1;
        let mut bytes = row(1.0).into_bytes();
        bytes.extend_from_slice(&torn.as_bytes()[..cut]);
        bytes.extend_from_slice((row(3.0) + &row(4.0)).as_bytes());
        std::fs::write(dir.join(ROWS_FILE), bytes).unwrap();
        assert_eq!(read_rows(&dir).iter().map(|r| r.ts).collect::<Vec<_>>(), vec![1.0, 4.0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sealed_event_never_keeps_labels() {
        let shape = crate::shape::Shape { labels: label("why does the build fail?"), ..Default::default() };
        let kind = crate::event::Kind::Prompt { words: 5, pasted: false, model: None, session: "s".into(), shape: Some(shape), version: None, via: None, permissions: None, text_hash: None, sent: None, sent_from: None };
        let mut e = crate::event::Event::new(1.0, None, kind);
        e.seal("0");
        let json = serde_json::to_string(&e).unwrap();
        assert!(!json.contains("labels") && !json.contains("build fail"), "{json}");
    }
}
