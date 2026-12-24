use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::Serialize;

use crate::event::{App, Class, Event, Kind};
use crate::{total_secs, union, Interval, MIN_PROMPT_WORDS, PASTE_TYPED_WORDS_CAP, READ_WPM, TYPE_WPM};

const THINK_SECS: f64 = 120.0;
const LOOKBACK_SECS: f64 = 600.0;
const ANSWER_THINK_SECS: f64 = 30.0;
const ANSWER_MAX_SECS: f64 = 600.0;
const ANSWER_WINDOW_SECS: f64 = 1800.0;
const READ_EXPIRY_SECS: f64 = 7200.0;
const EDIT_EVIDENCE_SECS: f64 = 120.0;
// Harnesses whose logs make an agent_edit for every file the agent changes with its edit tools (what its shell commands
// write goes unlisted).
pub const EDIT_TRACED: [&str; 7] = ["claude-code", "codex", "opencode", "gemini-cli", "qwen-code", "copilot-cli", "antigravity"];
// Agents that live in the editor and save their changes through it, like the person does. kilo also names the Kilo
// CLI, whose turns this only makes stricter.
const IN_EDITOR: [&str; 5] = ["cursor", "copilot", "cline", "roo-code", "kilo"];
const PRESENT_SECS: f64 = 60.0;
// Docs and web agent tabs carry no project; they borrow one from project activity this recent.
const INFER_SECS: f64 = 15.0 * 60.0;
const EPS: f64 = 1e-6;
/// credit_v7 and agent_runtime end a turn whose reply_done never came this long after its last prompt or agent_start.
pub const TURN_MAX_SECS: f64 = 4.0 * 3600.0;
/// credit_v7 ignores an editor heartbeat kairosd got more than this long after (or before) the time it is for: wakatime-cli
/// sends within a couple of minutes, so a bigger gap is a queue replayed after kairosd was down.
pub const HEARTBEAT_LAG_SECS: f64 = 600.0;
/// credit_v7 ends a pause at most this long after it began (kairosd pauses until tomorrow at the latest).
pub const PAUSE_MAX_SECS: f64 = 25.0 * 3600.0;
/// credit_v8 puts an editor window in front in the project of the nearest editor heartbeat at most this far from it, of
/// those sent while that window was in front.
pub const EDITOR_PROJECT_SECS: f64 = 120.0;
/// credit_v8 bridges a gap of at most this long between two moments credited to the same project.
pub const BRIDGE_MAX_SECS: f64 = 180.0;
/// A bridged gap longer than this is a long one, which inspect marks for reviewers.
pub const BRIDGE_LONG_SECS: f64 = 120.0;
/// In a bridged gap, time away from the project's windows counts as a trip when the person came back within this long.
pub const TRIP_MAX_SECS: f64 = 30.0;
/// credit_v8 bridges a gap only when the person was active in that project's windows for at least this long in the
/// BRIDGE_MAX_SECS before it, and again in the BRIDGE_MAX_SECS after it.
pub const BRIDGE_ANCHOR_SECS: f64 = 5.0;
/// While an agent turn runs in the project, a bridged gap counts only up to this long after the person's last input.
pub const BRIDGE_WAIT_SECS: f64 = 30.0;
/// credit_v9 takes a prompt as typed in the agent app its log names when that app's window was in front with input at
/// most this long before it.
pub const TYPED_HERE_SECS: f64 = 5.0;
/// credit_v16 lets a reply or answer fit the window its session's prompt was typed in only when it comes at most this long
/// after that prompt, so its credit never depends on input from further back than the server loads.
pub const HERE_CARRY_SECS: f64 = 3600.0;
/// credit_v17 compares times from two devices' clocks, which can be this far apart after the server set them right.
pub const CLOCK_SLACK_SECS: f64 = 2.0;
/// credit_v17 takes a T3 Code window that names no project to show one between two moments credited to it at most this far
/// apart.
pub const SHOWN_SECS: f64 = 600.0;
/// credit_v10 reads one reply for at most this long: a 4,100-word reply at READ_WPM plus THINK_SECS.
pub const READ_MAX_SECS: f64 = 1200.0;
/// credit_v18 reads the reply before a prompt sent from a phone or the web for this share of what its words take, since
/// nothing there shows how long the person looked. With typing by word count it comes to about 10% under what the same
/// prompts earn when they're typed at the computer.
pub const REMOTE_READ_SHARE: f64 = 0.2;
/// A late prompt and a recorded one of the same session this close are the same prompt.
pub const LATE_SAME_SECS: f64 = 1.0;
/// kairosd takes a frame every this many seconds, so one covers at most this much before it.
pub const FRAME_SECS: f64 = 30.0;
/// credit_v11 labels an agent event that names no project with the one its session's edits prove: when the turn's own
/// edits don't, the session's edits this long before or after the turn's prompt. At most TURN_MAX_SECS.
pub const FILL_SECS: f64 = 4.0 * 3600.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditClass {
    Typing,
    Reading,
    Editing,
    Terminal,
    Testing,
    WebAgent,
    Docs,
    Bridge,
    Trip,
    Making,
    /// Typing a prompt on a phone or the web and reading the reply before it, estimated from their words.
    Remote,
}

impl CreditClass {
    pub fn as_str(self) -> &'static str {
        match self {
            CreditClass::Typing => "typing",
            CreditClass::Reading => "reading",
            CreditClass::Editing => "editing",
            CreditClass::Terminal => "terminal",
            CreditClass::Testing => "testing",
            CreditClass::WebAgent => "web_agent",
            CreditClass::Docs => "docs",
            CreditClass::Bridge => "bridge",
            CreditClass::Trip => "trip",
            CreditClass::Making => "making",
            CreditClass::Remote => "remote",
        }
    }
}

/// Bump it whenever the live rule (`Rule::CURRENT`), `agent_turns` or the server's span and day building would store something different (a test
/// pins the output): a server rebuilds every user stored under an older revision when it starts.
pub const REVISION: i32 = 18;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    V1,
    V3,
    V4,
    V5,
    V6,
    V7,
    V8,
    V9,
    V10,
    V11,
    V12,
    V13,
    V14,
    V15,
    V16,
    V17,
    V18,
}

impl Rule {
    pub const CURRENT: Rule = Rule::V18;

    pub fn name(self) -> &'static str {
        match self {
            Rule::V1 => "credit_v1",
            Rule::V3 => "credit_v3",
            Rule::V4 => "credit_v4",
            Rule::V5 => "credit_v5",
            Rule::V6 => "credit_v6",
            Rule::V7 => "credit_v7",
            Rule::V8 => "credit_v8",
            Rule::V9 => "credit_v9",
            Rule::V10 => "credit_v10",
            Rule::V11 => "credit_v11",
            Rule::V12 => "credit_v12",
            Rule::V13 => "credit_v13",
            Rule::V14 => "credit_v14",
            Rule::V15 => "credit_v15",
            Rule::V16 => "credit_v16",
            Rule::V17 => "credit_v17",
            Rule::V18 => "credit_v18",
        }
    }

    pub fn parse(s: &str) -> Option<Rule> {
        match s.strip_prefix("credit_").unwrap_or(s) {
            "v1" => Some(Rule::V1),
            "v3" => Some(Rule::V3),
            "v4" => Some(Rule::V4),
            "v5" => Some(Rule::V5),
            "v6" => Some(Rule::V6),
            "v7" => Some(Rule::V7),
            "v8" => Some(Rule::V8),
            "v9" => Some(Rule::V9),
            "v10" => Some(Rule::V10),
            "v11" => Some(Rule::V11),
            "v12" => Some(Rule::V12),
            "v13" => Some(Rule::V13),
            "v14" => Some(Rule::V14),
            "v15" => Some(Rule::V15),
            "v16" => Some(Rule::V16),
            "v17" => Some(Rule::V17),
            "v18" => Some(Rule::V18),
            _ => None,
        }
    }

    pub fn apply(self, events: &[Event]) -> Vec<Credit> {
        match self {
            Rule::V1 => credit_v1(events),
            Rule::V3 => credit_v3(events),
            Rule::V4 => credit_v4(events),
            Rule::V5 => credit_v5(events),
            Rule::V6 => credit_v6(events),
            Rule::V7 => credit_v7(events),
            Rule::V8 => credit_v8(events),
            Rule::V9 => credit_v9(events),
            Rule::V10 => credit_v10(events),
            Rule::V11 => credit_v11(events),
            Rule::V12 => credit_v12(events),
            Rule::V13 => credit_v13(events),
            Rule::V14 => credit_v14(events),
            Rule::V15 => credit_v15(events),
            Rule::V16 => credit_v16(events),
            Rule::V17 => credit_v17(events, &[]),
            Rule::V18 => credit_v18(events, &[]),
        }
    }

    /// `apply` for one device's events with those of the person's other devices (see `credit_v17`), their times on this
    /// device's clock.
    pub fn apply_with(self, events: &[Event], elsewhere: &[Vec<Event>]) -> Vec<Credit> {
        match self {
            Rule::V17 => credit_v17(events, elsewhere),
            Rule::V18 => credit_v18(events, elsewhere),
            _ => self.apply(events),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Credit {
    pub start: f64,
    pub end: f64,
    pub project: Option<String>,
    pub class: CreditClass,
}

pub fn credit_v1(events: &[Event]) -> Vec<Credit> {
    let mut ev: Vec<&Event> = events.iter().collect();
    ev.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    let windows = present_windows(&ev);
    resolve(vec![presence_credits(&focuses(&ev), &windows, class_v1), reading_credits(&ev)])
}

pub fn credit_v3(events: &[Event]) -> Vec<Credit> {
    let mut ev: Vec<&Event> = events.iter().collect();
    ev.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    let windows = present_windows(&ev);
    let presence = presence_credits(&focuses(&ev), &windows, class_v3);
    let of = |class: CreditClass| -> Vec<Credit> { presence.iter().filter(|c| c.class == class).cloned().collect() };
    let reading = reading_credits_v3(&ev, &windows).into_iter().filter(|c| c.project.is_some()).collect();
    resolve(vec![
        typing_credits(&ev, true),
        of(CreditClass::Editing),
        of(CreditClass::Terminal),
        of(CreditClass::Testing),
        reading,
        of(CreditClass::WebAgent),
    ])
}

/// credit_v3 plus docs time, a project borrowed by docs and web agent tabs from recent project
/// activity, credit with no project kept (shown as Other), and nothing credited while paused.
pub fn credit_v4(events: &[Event]) -> Vec<Credit> {
    let mut ev: Vec<&Event> = events.iter().collect();
    ev.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    let windows = present_windows(&ev);
    let presence = presence_credits(&focuses(&ev), &windows, class_v4);
    let anchors: Vec<(f64, &str)> =
        ev.iter().filter(|e| e.kind.is_activity()).filter_map(|e| Some((e.ts, e.project.as_deref()?))).collect();
    let of = |class: CreditClass| -> Vec<Credit> { presence.iter().filter(|c| c.class == class).cloned().collect() };
    let resolved = resolve(vec![
        typing_credits(&ev, false),
        of(CreditClass::Editing),
        of(CreditClass::Terminal),
        of(CreditClass::Testing),
        borrow_projects(of(CreditClass::Docs), &anchors),
        reading_credits_v3(&ev, &windows),
        borrow_projects(of(CreditClass::WebAgent), &anchors),
    ]);
    without(resolved, &pause_windows(&ev, false))
}

/// Only what can be shown: typing and reading from tool logs, editor and terminal presence, and
/// testing that ties to a project (a local port or an app started from its folder). No docs, no
/// web agent tabs, no project borrowed from earlier activity. Credit with no project is kept
/// (shown as Other), and nothing is credited while paused.
pub fn credit_v5(events: &[Event]) -> Vec<Credit> {
    let mut ev: Vec<&Event> = events.iter().collect();
    ev.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    let windows = present_windows(&ev);
    let presence = presence_credits(&focuses(&ev), &windows, class_v5);
    let of = |class: CreditClass| -> Vec<Credit> { presence.iter().filter(|c| c.class == class).cloned().collect() };
    let resolved = resolve(vec![
        typing_credits(&ev, false),
        of(CreditClass::Editing),
        of(CreditClass::Terminal),
        of(CreditClass::Testing),
        reading_credits_v3(&ev, &windows),
    ]);
    without(resolved, &pause_windows(&ev, false))
}

/// The numbers credit_v6 and credit_v7 are scored with.
#[derive(Debug, Clone, PartialEq)]
pub struct V6Params {
    pub think_secs: f64,
    pub lookback_secs: f64,
    pub answer_think_secs: f64,
    pub answer_max_secs: f64,
    /// An answer only takes the seconds this long before it was sent, however early the question was asked.
    pub answer_window_secs: f64,
    /// A reply can be read this long after it finished, if the session's next prompt hasn't closed it already.
    pub read_expiry_secs: f64,
    pub type_wpm: f64,
    pub edit_evidence_secs: f64,
    /// credit_v7 only.
    pub turn_max_secs: f64,
}

impl Default for V6Params {
    fn default() -> V6Params {
        V6Params {
            think_secs: THINK_SECS,
            lookback_secs: LOOKBACK_SECS,
            answer_think_secs: ANSWER_THINK_SECS,
            answer_max_secs: ANSWER_MAX_SECS,
            answer_window_secs: ANSWER_WINDOW_SECS,
            read_expiry_secs: READ_EXPIRY_SECS,
            type_wpm: TYPE_WPM,
            edit_evidence_secs: EDIT_EVIDENCE_SECS,
            turn_max_secs: TURN_MAX_SECS,
        }
    }
}

/// credit_v5 with the time pinned to what was in front of the person: reading only runs while a work window is in
/// front (and picks up again when they return, before the submit), typing only counts in agent windows (and only
/// seconds with input where the log has it), and answering the agent's question, plan or permission prompt earns
/// the wait. Nothing is guessed from a window's title. While an agent turn runs in a project, editor time there counts
/// only near evidence the person edited something themselves.
pub fn credit_v6(events: &[Event]) -> Vec<Credit> {
    credit_v6_with(events, &V6Params::default())
}

pub fn credit_v6_with(events: &[Event], params: &V6Params) -> Vec<Credit> {
    credit_with(events, params, false, false, false, false, false, false, false, false, false, false, None, false)
}

/// credit_v6 made causal, so credit at a time depends only on events shortly after it and a bounded time before: a turn
/// whose reply_done never came ends TURN_MAX after its last prompt or agent_start, a project learned partway applies
/// from then on, a turn or a window with no project counts only with work that has none either, heartbeats sent long
/// after the time they are for are ignored, and a pause lasts at most PAUSE_MAX.
pub fn credit_v7(events: &[Event]) -> Vec<Credit> {
    credit_v7_with(events, &V6Params::default())
}

pub fn credit_v7_with(events: &[Event], params: &V6Params) -> Vec<Credit> {
    credit_with(events, params, true, false, false, false, false, false, false, false, false, false, None, false)
}

/// credit_v7 with what proves the person edited by hand while an agent runs taken from their editor: a file it saved (the
/// WakaTime plugin's write heartbeat). A file changing on disk proves nothing, since agents write through their shells too,
/// and it no longer depends on every agent's log naming every file it changed. An editor window in front takes its project
/// from the editor's own heartbeats near it, and a short gap between work on one project, with the person active in its
/// windows on both sides, counts: as bridging time where that project's windows stayed in front, and as trips where the
/// person looked away and came straight back. While an agent works in the project, only the moments right after the
/// person's own input count.
pub fn credit_v8(events: &[Event]) -> Vec<Credit> {
    credit_v8_with(events, &V6Params::default())
}

pub fn credit_v8_with(events: &[Event], params: &V6Params) -> Vec<Credit> {
    credit_with(events, params, true, true, false, false, false, false, false, false, false, false, None, false)
}

/// credit_v8 where an agent app window that shows many projects fits the prompts typed in it: one whose log says the person
/// typed it in that app, while that app's window was in front with their input in the TYPED_HERE_SECS before it. The
/// window then fits that prompt's typing, its replies' reading and the answers in its session, whatever project it shows.
pub fn credit_v9(events: &[Event]) -> Vec<Credit> {
    credit_v9_with(events, &V6Params::default())
}

pub fn credit_v9_with(events: &[Event], params: &V6Params) -> Vec<Credit> {
    credit_with(events, params, true, true, true, false, false, false, false, false, false, false, None, false)
}

/// credit_v9 where watching the agent work earns nothing in a terminal or test window either: while a turn runs in the
/// project, those seconds count only up to BRIDGE_WAIT_SECS after the person's last input, as bridging already does. And
/// one reply is read for at most READ_MAX_SECS.
pub fn credit_v10(events: &[Event]) -> Vec<Credit> {
    credit_v10_with(events, &V6Params::default())
}

pub fn credit_v10_with(events: &[Event], params: &V6Params) -> Vec<Credit> {
    credit_with(events, params, true, true, true, true, false, false, false, false, false, false, None, false)
}

/// credit_v10 with the typing, answering and reading of an agent event that names no project labeled with the one its
/// session's edits prove (see `filled_projects`). A label only: every interval and class is credit_v10's, and what decides
/// seconds (which windows fit, the gating, bridging) still goes by the event's own project, so a credit's project goes
/// from none to a name and nothing more.
pub fn credit_v11(events: &[Event]) -> Vec<Credit> {
    credit_v11_with(events, &V6Params::default())
}

pub fn credit_v11_with(events: &[Event], params: &V6Params) -> Vec<Credit> {
    credit_with(events, params, true, true, true, true, true, false, false, false, false, false, None, false)
}

/// credit_v11 where an agent turn that names no project runs in every project, so an agent started outside the folder it
/// works in is watched the same as one started inside it: editor time needs the person's own saves, and terminal, test and
/// bridged seconds count only up to BRIDGE_WAIT_SECS after their last input, whichever project those windows show.
pub fn credit_v12(events: &[Event]) -> Vec<Credit> {
    credit_v12_with(events, &V6Params::default())
}

pub fn credit_v12_with(events: &[Event], params: &V6Params) -> Vec<Credit> {
    credit_with(events, params, true, true, true, true, true, true, false, false, false, false, None, false)
}

/// credit_v12 where a prompt's typing window ends when the person sent it, not when the harness wrote it, for a harness whose
/// log says (a prompt sent while the agent works can wait in a queue and be written long after). A window still starts no
/// earlier than the previous prompt's of its session, so a burst of queued prompts gets a window each.
pub fn credit_v13(events: &[Event]) -> Vec<Credit> {
    credit_v13_with(events, &V6Params::default())
}

pub fn credit_v13_with(events: &[Event], params: &V6Params) -> Vec<Credit> {
    credit_with(events, params, true, true, true, true, true, true, true, false, false, false, None, false)
}

/// credit_v13 where a reply gets THINK_SECS only when the person's prompt came before it: a reply that follows another of its
/// session with no prompt between (an agent woken by a background command, answering again) earns the reading time of its
/// words alone. Only the previous reply within TURN_MAX_SECS counts, so credit never depends on older events.
pub fn credit_v14(events: &[Event]) -> Vec<Credit> {
    credit_v14_with(events, &V6Params::default())
}

pub fn credit_v14_with(events: &[Event], params: &V6Params) -> Vec<Credit> {
    credit_with(events, params, true, true, true, true, true, true, true, true, false, false, None, false)
}

/// credit_v14 plus making time: the seconds a frame covers while the person was present, from when its window came to
/// front (at most FRAME_SECS before it) to the frame. Only frames whose picture was kept and not deleted, in the project
/// the person put them in, else their own. A making window in a project is one of its windows for bridging.
pub fn credit_v15(events: &[Event]) -> Vec<Credit> {
    credit_v15_with(events, &V6Params::default())
}

pub fn credit_v15_with(events: &[Event], params: &V6Params) -> Vec<Credit> {
    credit_with(events, params, true, true, true, true, true, true, true, true, true, false, None, false)
}

/// credit_v15 where an agent terminal that shows no project fits the prompts typed in it, as an agent app does in credit_v9:
/// a prompt that names a project and no app, sent while such a terminal was in front with the person's input in the
/// TYPED_HERE_SECS before it. Any agent terminal that shows no project then fits that prompt's typing, its replies'
/// reading and the answers in its session, after the replies whose project that window fits. A terminal can show no
/// project while its agent works in one, when Kairos can't read the folder the agent runs in. For both, the seconds
/// checked are those before the person sent the prompt where its log says, and a reply or answer fits only within
/// HERE_CARRY_SECS of its session's prompt.
pub fn credit_v16(events: &[Event]) -> Vec<Credit> {
    credit_v16_with(events, &V6Params::default())
}

pub fn credit_v16_with(events: &[Event], params: &V6Params) -> Vec<Credit> {
    credit_with(events, params, true, true, true, true, true, true, true, true, true, true, None, false)
}

/// credit_v16 where a prompt typed in T3 Code here counts when its agent runs on another of the person's devices, whose log
/// has it. `elsewhere` has each other device's events. See `joined` for which of them count here. With none it is
/// credit_v16.
pub fn credit_v17(events: &[Event], elsewhere: &[Vec<Event>]) -> Vec<Credit> {
    credit_v17_with(events, elsewhere, &V6Params::default())
}

pub fn credit_v17_with(events: &[Event], elsewhere: &[Vec<Event>], params: &V6Params) -> Vec<Credit> {
    let (told, theirs, typed_here) = joined(events, elsewhere, params);
    let all = events.iter().enumerate().map(|(i, e)| told.get(&i).unwrap_or(e)).chain(&theirs);
    credit_with(all, params, true, true, true, true, true, true, true, true, true, true, Some(&typed_here), false)
}

/// credit_v17 where a prompt sent from a phone or the web earns the typing its words take, and REMOTE_READ_SHARE of what
/// the reply before it takes to read. Both end when it was sent and fit in the time since that reply (or the session's
/// prompt before it). They're a kind of their own, give way to anything measured here, and bridge nothing.
pub fn credit_v18(events: &[Event], elsewhere: &[Vec<Event>]) -> Vec<Credit> {
    credit_v18_with(events, elsewhere, &V6Params::default())
}

pub fn credit_v18_with(events: &[Event], elsewhere: &[Vec<Event>], params: &V6Params) -> Vec<Credit> {
    let (told, theirs, typed_here) = joined(events, elsewhere, params);
    let all = events.iter().enumerate().map(|(i, e)| told.get(&i).unwrap_or(e)).chain(&theirs);
    credit_with(all, params, true, true, true, true, true, true, true, true, true, true, Some(&typed_here), true)
}

/// The prompts credit_v17 found were typed here though another device has them, by session and time.
type TypedHere = HashSet<(String, u64)>;

// The session of an event that says how a turn went, not what it changed.
fn turn_session(kind: &Kind) -> Option<&str> {
    kind.session().filter(|_| !matches!(kind, Kind::AgentEdit { .. } | Kind::AgentCommit { .. }))
}

/// This device's events with the turns of other devices the person worked on from this one, or none when there are none. A
/// prompt whose log says it was sent from the T3 Code app is typed here when T3 Code was in front with input in the
/// TYPED_HERE_SECS before it. Its turn counts here, and so do the session's turns that begin within HERE_CARRY_SECS of it,
/// though a prompt sent from elsewhere has no words to type. One that names no project is labeled by that device's edits
/// (see `fills`). A turn two devices have counts once. When this is one of them (it copies the other's agent logs over ssh)
/// it is this one's, which learns from the other that T3 Code sent the prompt: those come first, by their place in `events`.
fn joined(events: &[Event], elsewhere: &[Vec<Event>], params: &V6Params) -> (HashMap<usize, Event>, Vec<Event>, TypedHere) {
    let from_t3 = |e: &Event| matches!(&e.kind, Kind::Prompt { via: Some(App::T3Code), .. });
    let mut typed_here = TypedHere::new();
    if !elsewhere.iter().flatten().any(from_t3) {
        return (HashMap::new(), Vec::new(), typed_here);
    }
    let mut ev: Vec<&Event> = events.iter().collect();
    ev.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    let spans = focus_spans(&focuses(&ev), &apps(&ev));
    let presents = presents(&ev);
    let input = typing_base(&presents, &union(presents.iter().map(|p| (p.0, p.1)).collect()));
    // Each session's prompts, and which of this device's own the other device says T3 Code sent, and when.
    let mut have: HashMap<&str, Vec<f64>> = HashMap::new();
    let mut told: HashMap<(&str, u64), Option<f64>> = HashMap::new();
    for e in &ev {
        if let Kind::Prompt { session, .. } = &e.kind {
            have.entry(session).or_default().push(e.ts);
        }
    }
    let mut out = Vec::new();
    for theirs in elsewhere {
        let mut theirs: Vec<&Event> = theirs.iter().collect();
        theirs.sort_by(|a, b| a.ts.total_cmp(&b.ts));
        let labels = fills(&theirs);
        // Each session's last prompt typed here, and its last prompt when that one's turn counts here.
        let mut state: HashMap<&str, (f64, Option<f64>)> = HashMap::new();
        let mut new: Vec<(&str, f64)> = Vec::new();
        for (e, label) in theirs.into_iter().zip(labels) {
            let Some(id) = turn_session(&e.kind) else { continue };
            let (last, turn) = state.entry(id).or_insert((f64::NEG_INFINITY, None));
            let mut here = false;
            if let Kind::Prompt { sent, .. } = &e.kind {
                if let Some(at) = have.get(id).and_then(|h| h.iter().find(|at| (*at - e.ts).abs() <= CLOCK_SLACK_SECS)) {
                    if from_t3(e) {
                        told.insert((id, at.to_bits()), *sent);
                    }
                    *turn = None;
                    continue;
                }
                let at = sent_at(*sent, e.ts, params.lookback_secs);
                here = from_t3(e) && input_in(&spans, &input, at - TYPED_HERE_SECS - CLOCK_SLACK_SECS, at + CLOCK_SLACK_SECS, |s| s.app == Some(App::T3Code));
                if here {
                    *last = e.ts;
                    typed_here.insert((id.to_string(), e.ts.to_bits()));
                }
                *turn = (e.ts - *last <= HERE_CARRY_SECS).then_some(e.ts);
                if turn.is_some() {
                    new.push((id, e.ts));
                }
            }
            if turn.is_none_or(|at| e.ts - at > TURN_MAX_SECS) {
                continue;
            }
            let mut e = Event { project: label.map(str::to_string), ..e.clone() };
            if let Kind::Prompt { words, via, sent_from, .. } = &mut e.kind {
                if !here {
                    (*words, *via, *sent_from) = (0, None, None);
                }
            }
            out.push(e);
        }
        for (id, at) in new {
            have.entry(id).or_default().push(at);
        }
    }
    let own = events.iter().enumerate().filter_map(|(i, e)| {
        let Kind::Prompt { session, via: None, .. } = &e.kind else { return None };
        let at = told.get(&(session.as_str(), e.ts.to_bits()))?;
        let mut e = e.clone();
        if let Kind::Prompt { via, sent, .. } = &mut e.kind {
            (*via, *sent) = (Some(App::T3Code), sent.or(*at));
        }
        Some((i, e))
    });
    (own.collect(), out, typed_here)
}

#[allow(clippy::too_many_arguments)]
fn credit_with<'a>(events: impl IntoIterator<Item = &'a Event>, params: &V6Params, v7: bool, v8: bool, v9: bool, v10: bool, v11: bool, v12: bool, v13: bool, v14: bool, v15: bool, v16: bool, v17: Option<&TypedHere>, v18: bool) -> Vec<Credit> {
    let mut ev: Vec<&Event> = events.into_iter().collect();
    ev.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    let labels = if v11 { fills(&ev) } else { ev.iter().map(|e| e.project.as_deref()).collect() };
    let filled = ev.iter().zip(&labels).any(|(e, l)| e.project.as_deref() != *l);
    let mut focus = focuses(&ev);
    if v8 {
        focus = refocus(&focus, &editor_marks(ev.iter().map(|e| (e.ts, e.project.as_deref(), &e.kind))));
    }
    let presents = presents(&ev);
    let presence = union(presents.iter().map(|p| (p.0, p.1)).collect());
    let spans = focus_spans(&focus, &if v9 { apps(&ev) } else { Vec::new() });
    let input = typing_base(&presents, &presence);
    let typed = if v9 { typed_in_apps(&ev, &spans, &input, params.lookback_secs, v16, v17, v18) } else { Typed::new() };
    let turns = running_turns(&ev, params, v7);
    let evidence = if v8 { editor_evidence(&ev, &turns, params, v12) } else { edit_evidence(&ev, &turns, params, v7) };
    let v5 = presence_credits(&focus, &presence, class_v5);
    let of = |class: CreditClass| -> Vec<Credit> { v5.iter().filter(|c| c.class == class).cloned().collect() };
    let (typing, typing_l) = by_own_and_label(typing_credits_v6(&ev, &labels, &spans, &input, &typed, params, v7, v13, v18), filled);
    let (answers, answers_l) = by_own_and_label(answered_credits(&ev, &labels, &spans, &presence, &typed, params, v7, v16), filled);
    let (reading, reading_l) = by_own_and_label(reading_credits_v6(&ev, &labels, &spans, &presence, &typed, params, v7, v10, v14, v16), filled);
    let in_project = |turn: Option<&str>, work: Option<&str>| turn == work || (v12 && turn.is_none());
    let editing = editing_credits_v6(of(CreditClass::Editing), &turns, &evidence, params.edit_evidence_secs, v7, v12);
    let terminal = waited(of(CreditClass::Terminal), &turns, &input, v10, in_project);
    let testing = waited(of(CreditClass::Testing), &turns, &input, v10, in_project);
    let making = if v15 { waited(making_credits(&ev, &presence), &turns, &input, v10, in_project) } else { Vec::new() };
    let pauses = pause_windows(&ev, v7);
    // The same seconds as `credited`: which credit owns a second never depends on its project.
    let labeled = filled.then(|| {
        without(resolve(vec![typing_l, answers_l, editing.clone(), terminal.clone(), testing.clone(), making.clone(), reading_l]), &pauses)
    });
    let credited = without(resolve(vec![typing, answers, editing, terminal, testing, making, reading]), &pauses);
    let shown = v17.map(|_| shown(&credited, &spans)).unwrap_or_default();
    let spans = if shown.is_empty() { spans } else { named_by(spans, &shown) };
    let out = if v8 {
        bridged(credited, &spans, &pauses, &input, &turns, &evidence, params.edit_evidence_secs, v12, v15)
    } else {
        credited
    };
    let out = match labeled {
        Some(labeled) => relabel(out, &labeled),
        None => out,
    };
    let remote = if v18 { without(remote_credits(&ev, &labels, &typed, params), &pauses) } else { Vec::new() };
    if remote.is_empty() {
        return out;
    }
    resolve(vec![out, remote])
}

/// Puts prompts found later among `events` as if they had been recorded right away: one that was recorded gets where it was
/// sent from, one that wasn't is added with the reply before it and the one that ended its turn.
pub fn with_late(events: &mut Vec<Event>, late: &[Event]) {
    if late.is_empty() {
        return;
    }
    let mut known: HashMap<(bool, String), Vec<(f64, usize)>> = HashMap::new();
    for (i, e) in events.iter().enumerate() {
        if let Kind::Prompt { session, .. } | Kind::ReplyDone { session, .. } = &e.kind {
            known.entry((matches!(e.kind, Kind::Prompt { .. }), session.clone())).or_default().push((e.ts, i));
        }
    }
    for l in late {
        let Kind::LatePrompt { at, session, words, pasted, sent, sent_from, reply_at, reply_words, done_at, done_words } = &l.kind else { continue };
        if !at.is_finite() || *at >= l.ts {
            continue;
        }
        let find = |prompt: bool, ts: f64| {
            known.get(&(prompt, session.clone())).and_then(|k| k.iter().find(|k| (k.0 - ts).abs() < LATE_SAME_SECS)).map(|k| k.1)
        };
        if let Some(i) = find(true, *at) {
            if let Kind::Prompt { sent: s, sent_from: f, .. } = &mut events[i].kind {
                *f = f.or(Some(*sent_from));
                *s = s.or(*sent);
            }
            continue;
        }
        let reply = reply_at.filter(|t| t < at && find(false, *t).is_none()).zip(*reply_words);
        // Without an end nothing shows the turn ran, and left open it would take away time measured in the hours after it.
        let done = done_at.map_or(Some(*at), |t| Some(t).filter(|t| t > at && *t < l.ts && find(false, *t).is_none()));
        let mut add = |ts: f64, kind: Kind| {
            known.entry((matches!(kind, Kind::Prompt { .. }), session.clone())).or_default().push((ts, events.len()));
            events.push(Event { harness: l.harness.clone(), ..Event::new(ts, l.project.clone(), kind) });
        };
        let replied = |reply_words: usize| Kind::ReplyDone { session: session.clone(), reply_words, tools: 0, files_changed: 0, model: None };
        if let Some((ts, words)) = reply {
            add(ts, replied(words));
        }
        add(
            *at,
            Kind::Prompt {
                words: *words,
                pasted: *pasted,
                model: None,
                session: session.clone(),
                shape: None,
                version: None,
                via: None,
                permissions: None,
                text_hash: None,
                sent: *sent,
                sent_from: Some(*sent_from),
            },
        );
        if let Some(ts) = done {
            add(ts, replied(done_words.unwrap_or(0)));
        }
    }
}

// A prompt whose log says it came from another device or app, and nothing here shows it was typed in that app's own window.
fn sent_elsewhere(typed: &Typed, e: &Event) -> bool {
    matches!(&e.kind, Kind::Prompt { sent_from: Some(_), .. }) && typed_in(typed, e).is_none()
}

fn remote_credits(ev: &[&Event], labels: &[Option<&str>], typed: &Typed, params: &V6Params) -> Vec<Credit> {
    // Each session's replies, and when its last prompt was sent.
    let mut replies: HashMap<&str, Vec<(f64, usize)>> = HashMap::new();
    let mut last: HashMap<&str, f64> = HashMap::new();
    let mut out = Vec::new();
    for (i, e) in ev.iter().enumerate() {
        match &e.kind {
            Kind::ReplyDone { session, reply_words, .. } => replies.entry(session).or_default().push((e.ts, *reply_words)),
            Kind::Prompt { session, words, pasted, sent, .. } => {
                let at = sent_at(*sent, e.ts, params.lookback_secs);
                let before = last.insert(session, at).unwrap_or(f64::MIN);
                if !sent_elsewhere(typed, e) {
                    continue;
                }
                let reply = replies.get(session.as_str()).and_then(|r| r.iter().rfind(|r| r.0 < at)).filter(|r| r.0 > before);
                let count = match *words {
                    w if w < MIN_PROMPT_WORDS => 0,
                    w if *pasted => w.min(PASTE_TYPED_WORDS_CAP),
                    w => w,
                };
                let typing = (60.0 * count as f64 / params.type_wpm).min(params.lookback_secs);
                let reading = reply
                    .filter(|r| at - r.0 <= params.read_expiry_secs)
                    .map_or(0.0, |r| (60.0 * r.1 as f64 / READ_WPM).min(READ_MAX_SECS) * REMOTE_READ_SHARE);
                let start = (at - typing - reading).max(reply.map_or(before, |r| r.0));
                if at - start > EPS {
                    out.push(Credit { start, end: at, project: labels[i].map(str::to_string), class: CreditClass::Remote });
                }
            }
            _ => {}
        }
    }
    out
}

// Whether it is a T3 Code window that names no project.
fn unnamed(s: &Span) -> bool {
    s.app == Some(App::T3Code) && s.project.is_none()
}

/// Which project T3 Code's windows that name none showed when, as far as the credit earned in them says: one fits a prompt
/// or a reply only when it's where that was typed, so it shows that one's project then, and between two of the same
/// project at most SHOWN_SECS apart. For credit_v17's bridging.
fn shown(credited: &[Credit], spans: &[Span]) -> Vec<(f64, f64, String)> {
    let mut out: Vec<(f64, f64, Option<&str>)> = Vec::new();
    for s in spans.iter().filter(|s| unnamed(s)) {
        for c in credited[credited.partition_point(|c| c.end <= s.start)..].iter().take_while(|c| c.start < s.end) {
            if !matches!(c.class, CreditClass::Typing | CreditClass::Reading) {
                continue;
            }
            let (start, end) = (c.start.max(s.start), c.end.min(s.end));
            match out.last_mut() {
                Some(l) if l.2 == c.project.as_deref() && start - l.1 <= SHOWN_SECS => l.1 = l.1.max(end),
                _ => out.push((start, end, c.project.as_deref())),
            }
        }
    }
    out.into_iter().filter_map(|(start, end, p)| Some((start, end, p?.to_string()))).collect()
}

fn named_by<'a>(spans: Vec<Span<'a>>, shown: &'a [(f64, f64, String)]) -> Vec<Span<'a>> {
    let mut out = Vec::with_capacity(spans.len());
    for s in spans {
        if !unnamed(&s) {
            out.push(s);
            continue;
        }
        let mut cur = s.start;
        for (start, end, project) in shown[shown.partition_point(|x| x.1 <= s.start)..].iter().take_while(|x| x.0 < s.end) {
            let (start, end) = (start.max(cur), end.min(s.end));
            if start > cur {
                out.push(Span { start: cur, end: start, ..s });
            }
            out.push(Span { start, end, project: Some(project), ..s });
            cur = end;
        }
        if cur < s.end {
            out.push(Span { start: cur, ..s });
        }
    }
    out
}

type Labeled<'a> = Vec<(Credit, Option<&'a str>)>;

/// Credits as the rule decides them, and (when some event was filled) the same credits with each one's label as its
/// project.
fn by_own_and_label(list: Labeled, filled: bool) -> (Vec<Credit>, Vec<Credit>) {
    if !filled {
        return (list.into_iter().map(|c| c.0).collect(), Vec::new());
    }
    let labeled = list.iter().map(|(c, l)| Credit { project: l.map(str::to_string), ..c.clone() }).collect();
    (list.into_iter().map(|c| c.0).collect(), labeled)
}

/// Typing and reading credits that name no project take the project `labeled` (the credits before bridging, labeled)
/// gives the same seconds.
fn relabel(credits: Vec<Credit>, labeled: &[Credit]) -> Vec<Credit> {
    let named: Vec<&Credit> = labeled.iter().filter(|c| c.project.is_some() && matches!(c.class, CreditClass::Typing | CreditClass::Reading)).collect();
    let mut out: Vec<Credit> = Vec::with_capacity(credits.len());
    for c in credits {
        if c.project.is_some() || !matches!(c.class, CreditClass::Typing | CreditClass::Reading) {
            out.push(c);
            continue;
        }
        let mut cur = c.start;
        for n in named[named.partition_point(|n| n.end <= c.start)..].iter().take_while(|n| n.start < c.end).filter(|n| n.class == c.class) {
            let (start, end) = (n.start.max(cur), n.end.min(c.end));
            if start > cur {
                out.push(Credit { start: cur, end: start, ..c.clone() });
            }
            if end > start {
                out.push(Credit { start, end, project: n.project.clone(), class: c.class });
                cur = end;
            }
        }
        if c.end > cur {
            out.push(Credit { start: cur, ..c });
        }
    }
    let mut merged: Vec<Credit> = Vec::with_capacity(out.len());
    for c in out {
        match merged.last_mut() {
            Some(l) if l.project == c.project && l.class == c.class && c.start - l.end < EPS => l.end = l.end.max(c.end),
            _ => merged.push(c),
        }
    }
    merged
}

/// credit_v10: the seconds of `list` while a turn runs in their project (`runs_in(turn's, credit's)`) and the person's
/// last input is more than BRIDGE_WAIT_SECS back are taken out.
fn waited(list: Vec<Credit>, turns: &[Running], input: &[Interval], on: bool, runs_in: impl Fn(Option<&str>, Option<&str>) -> bool) -> Vec<Credit> {
    if !on {
        return list;
    }
    let recent = union(input.iter().map(|&(s, e)| (s, e + BRIDGE_WAIT_SECS)).collect());
    let mut blocked: HashMap<Option<String>, Vec<Interval>> = HashMap::new();
    let mut out = Vec::with_capacity(list.len());
    for c in list {
        let holes = blocked.entry(c.project.clone()).or_insert_with(|| {
            let running = union(turns.iter().filter(|t| runs_in(t.project, c.project.as_deref())).map(|t| (t.from, t.until)).collect());
            minus(&running, &recent)
        });
        out.extend(without(vec![c], holes));
    }
    out
}

fn apps(ev: &[&Event]) -> Vec<(f64, Option<App>)> {
    ev.iter()
        .filter_map(|e| match &e.kind {
            Kind::Focus { app, .. } => Some((e.ts, app.filter(|a| *a != App::Unknown))),
            _ => None,
        })
        .collect()
}

/// Where a prompt was typed: the agent app its log names (credit_v9), or an agent terminal that shows no project (credit_v16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Here {
    App(App),
    Terminal,
    /// T3 Code while its window names no project (credit_v17).
    Unnamed,
}

// Where each prompt typed in such a window was typed, by session and time.
type Typed<'a> = HashMap<(&'a str, u64), Here>;

// When the person sent a prompt that came at `ts`, where its log says (see credit_v13).
fn sent_at(sent: Option<f64>, ts: f64, lookback: f64) -> f64 {
    sent.filter(|s| *s >= ts - lookback && *s <= ts).unwrap_or(ts)
}

// Whether there was input in [lo, hi) with a window in front that `fits`.
fn input_in(spans: &[Span], input: &[Interval], lo: f64, hi: f64, fits: impl Fn(&Span) -> bool) -> bool {
    let first = spans.partition_point(|s| s.end <= lo);
    spans[first..].iter().take_while(|s| s.start < hi).any(|s| fits(s) && !within(input, s.start.max(lo), s.end.min(hi)).is_empty())
}

// credit_v16 looks at the seconds before the person sent the prompt. `v17` has the prompts from other devices it
// checked already. A window that names its project fits T3 Code's prompts on this device by that.
fn typed_in_apps<'a>(ev: &[&'a Event], spans: &[Span], input: &[Interval], lookback: f64, v16: bool, v17: Option<&TypedHere>, v18: bool) -> Typed<'a> {
    let mut out = Typed::new();
    for e in ev {
        let Kind::Prompt { session, via, sent, sent_from, .. } = &e.kind else { continue };
        if v17.is_some_and(|t| !t.is_empty() && t.contains(&(session.clone(), e.ts.to_bits()))) {
            out.insert((session.as_str(), e.ts.to_bits()), Here::App(App::T3Code));
            continue;
        }
        let here = match via {
            Some(App::T3Code) if v17.is_some() => Here::Unnamed,
            Some(app) if *app != App::T3Code => Here::App(*app),
            _ if v16 && e.project.is_some() && !(v18 && sent_from.is_some()) => Here::Terminal,
            _ => continue,
        };
        let at = if v16 { sent_at(*sent, e.ts, lookback) } else { e.ts };
        let window = match here {
            Here::Terminal => Class::AgentTerminal,
            _ => Class::AgentApp,
        };
        if input_in(spans, input, at - TYPED_HERE_SECS, at, |s| s.class == window && is_here(s, Some(here))) {
            out.insert((session.as_str(), e.ts.to_bits()), here);
        }
    }
    out
}

fn typed_in(typed: &Typed, e: &Event) -> Option<Here> {
    let Kind::Prompt { session, .. } = &e.kind else { return None };
    typed.get(&(session.as_str(), e.ts.to_bits())).copied()
}

// Where each session's latest prompt was typed, and when it came.
type HereOf<'a> = HashMap<&'a str, (Option<Here>, f64)>;

// Where the session's latest prompt was typed, for something of that session at `at` (credit_v16: at most HERE_CARRY_SECS
// after it).
fn carried(here_of: &HereOf, session: &str, at: f64, v16: bool) -> Option<Here> {
    here_of.get(session).and_then(|&(here, prompt)| if v16 && at - prompt > HERE_CARRY_SECS { None } else { here })
        .map(|here| if here == Here::App(App::T3Code) { Here::Unnamed } else { here })
}

// The window is the kind a prompt was typed in.
fn is_here(s: &Span, here: Option<Here>) -> bool {
    match here {
        Some(Here::App(app)) => s.app == Some(app),
        Some(Here::Terminal) => s.class == Class::AgentTerminal && s.project.is_none(),
        Some(Here::Unnamed) => unnamed(s),
        None => false,
    }
}

fn focuses<'a>(ev: &[&'a Event]) -> Vec<(f64, Class, Option<&'a str>)> {
    ev.iter()
        .filter_map(|e| match &e.kind {
            Kind::Focus { class, .. } => Some((e.ts, *class, e.project.as_deref())),
            _ => None,
        })
        .collect()
}

/// Where editor heartbeats put the person: (time, project) for each the WakaTime plugin sent within HEARTBEAT_LAG_SECS
/// of the time it is for, leaving out new lines it put down to AI (an agent writing in a window, maybe one behind).
pub fn editor_marks<'a>(events: impl IntoIterator<Item = (f64, Option<&'a str>, &'a Kind)>) -> Vec<(f64, &'a str)> {
    let mut out: Vec<(f64, &str)> = events
        .into_iter()
        .filter_map(|(ts, project, kind)| {
            let Kind::Heartbeat { at, ai_lines, human_lines, .. } = kind else { return None };
            let typed = human_lines.is_some_and(|n| n > 0);
            let ok = (ts - at).abs() <= HEARTBEAT_LAG_SECS && (typed || !ai_lines.is_some_and(|n| n > 0));
            ok.then_some((*at, project?))
        })
        .collect();
    out.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)));
    out
}

/// Focus changes with each editor window in front split by the projects `marks` (sorted, from `editor_marks`) name near
/// it: on Linux and macOS an editor's window doesn't say which folder it shows, so its focus event can name another of the
/// editor's folders. A moment takes the project of the nearest mark at most EDITOR_PROJECT_SECS away of those made while
/// that window was in front (a heartbeat from a window behind, like an agent's change landing in an open file, says
/// nothing about the one in front), or keeps its own.
pub fn refocus<P: Clone + PartialEq>(focus: &[(f64, Class, Option<P>)], marks: &[(f64, P)]) -> Vec<(f64, Class, Option<P>)> {
    let mut out = Vec::with_capacity(focus.len());
    for (i, (start, class, own)) in focus.iter().enumerate() {
        let (start, end) = (*start, focus.get(i + 1).map_or(f64::INFINITY, |f| f.0));
        if *class != Class::Editor {
            out.push((start, *class, own.clone()));
            continue;
        }
        let first = marks.partition_point(|m| m.0 < start);
        let near = &marks[first..marks.partition_point(|m| m.0 < end).max(first)];
        let mut pieces: Vec<(f64, Option<P>)> = Vec::new();
        let mut put = |t: f64, p: Option<P>| {
            if pieces.last().map_or(true, |l| l.1 != p) {
                pieces.push((t, p));
            }
        };
        let mut t = start;
        for (j, (at, p)) in near.iter().enumerate() {
            let lo = (at - EDITOR_PROJECT_SECS).max(j.checked_sub(1).map_or(f64::MIN, |k| (near[k].0 + at) / 2.0)).max(start);
            let hi = (at + EDITOR_PROJECT_SECS).min(near.get(j + 1).map_or(f64::INFINITY, |n| (at + n.0) / 2.0)).min(end);
            if hi > lo {
                if lo > t {
                    put(t, own.clone());
                }
                put(lo, Some(p.clone()));
                t = hi;
            }
        }
        if t < end {
            put(t, own.clone());
        }
        if pieces.is_empty() {
            pieces.push((start, own.clone()));
        }
        out.extend(pieces.into_iter().map(|(t, p)| (t, Class::Editor, p)));
    }
    out
}

/// credit_v8's bridging time and trips, added to what is credited. A gap of at most BRIDGE_MAX_SECS between two moments
/// credited to the same project, with no pause in it and the person active in that project's windows for
/// BRIDGE_ANCHOR_SECS both in the BRIDGE_MAX_SECS before it and in those after it, is bridged: a second one of the
/// project's windows stayed in front is bridging time (thinking), and a stretch away from them of at most TRIP_MAX_SECS
/// is a trip (a quick look elsewhere). While an agent turn runs in the project only seconds at most BRIDGE_WAIT_SECS after
/// the person's last input count (watching it work is the agent's time), and never an editor window the editing gate
/// refused. Only seconds nothing else has count, bridging time before trips and an earlier trip before a later one.
fn bridged(
    credited: Vec<Credit>,
    spans: &[Span],
    pauses: &[Interval],
    input: &[Interval],
    turns: &[Running],
    evidence: &[(f64, Option<&str>)],
    reach: f64,
    v12: bool,
    v15: bool,
) -> Vec<Credit> {
    let mut by_project: BTreeMap<&str, Vec<Interval>> = BTreeMap::new();
    for c in &credited {
        if let Some(p) = c.project.as_deref() {
            by_project.entry(p).or_default().push((c.start, c.end));
        }
    }
    let mut spans_work: HashMap<&str, Vec<Interval>> = HashMap::new();
    let mut spans_editor: HashMap<&str, Vec<Interval>> = HashMap::new();
    for s in spans {
        if let Some(p) = s.project {
            if is_work(s.class) || (v15 && s.class == Class::Making) {
                spans_work.entry(p).or_default().push((s.start, s.end));
            }
            if s.class == Class::Editor {
                spans_editor.entry(p).or_default().push((s.start, s.end));
            }
        }
    }
    let mut turns_by: HashMap<&str, Vec<Interval>> = HashMap::new();
    let mut turns_none: Vec<Interval> = Vec::new();
    for t in turns {
        match t.project {
            Some(p) => turns_by.entry(p).or_default().push((t.from, t.until)),
            None if v12 => turns_none.push((t.from, t.until)),
            None => {}
        }
    }
    let mut ev_by: HashMap<&str, Vec<Interval>> = HashMap::new();
    for &(t, p) in evidence {
        if let Some(p) = p {
            ev_by.entry(p).or_default().push((t - reach, t + reach));
        }
    }
    let recent = union(input.iter().map(|&(s, e)| (s, e + BRIDGE_WAIT_SECS)).collect());
    let (mut bridges, mut trips) = (Vec::new(), Vec::new());
    for (project, list) in by_project {
        let home = union(spans_work.remove(project).unwrap_or_default());
        let active = meet(&home, input);
        let mut r_list = turns_by.remove(project).unwrap_or_default();
        if v12 && !turns_none.is_empty() {
            r_list.extend_from_slice(&turns_none);
        }
        let running = union(r_list);
        let vouched = union(ev_by.remove(project).unwrap_or_default());
        let editor_win = union(spans_editor.remove(project).unwrap_or_default());
        let gated = minus(&meet(&editor_win, &running), &vouched);
        let blocked = union([minus(&running, &recent), gated].concat());
        let anchored = |lo: f64, hi: f64| within_secs(&active, lo, hi) >= BRIDGE_ANCHOR_SECS;
        for w in union(list).windows(2) {
            let (lo, hi) = (w[0].1, w[1].0);
            if hi - lo > BRIDGE_MAX_SECS || has_overlap(pauses, lo, hi) || !anchored(lo - BRIDGE_MAX_SECS, lo) || !anchored(hi, hi + BRIDGE_MAX_SECS) {
                continue;
            }
            let stay = within(&home, lo, hi);
            let away: Vec<Interval> = outside(&stay, lo, hi).into_iter().filter(|a| a.1 - a.0 <= TRIP_MAX_SECS).collect();
            let credit = |(start, end): Interval, class| Credit { start, end, project: Some(project.to_string()), class };
            trips.extend(minus(&away, &blocked).into_iter().map(|a| credit(a, CreditClass::Trip)));
            bridges.extend(minus(&stay, &blocked).into_iter().map(|h| credit(h, CreditClass::Bridge)));
        }
    }
    resolve(vec![credited, bridges, trips])
}

/// A sorted, disjoint list less another.
fn minus(list: &[Interval], holes: &[Interval]) -> Vec<Interval> {
    let Some(first) = list.first() else { return Vec::new() };
    let mut out = Vec::with_capacity(list.len());
    let mut j = holes.partition_point(|h| h.1 <= first.0);
    for &(lo, hi) in list {
        let mut cur = lo;
        while j < holes.len() && holes[j].1 <= cur {
            j += 1;
        }
        let mut k = j;
        while k < holes.len() && holes[k].0 < hi {
            if holes[k].0 > cur {
                out.push((cur, holes[k].0));
            }
            cur = cur.max(holes[k].1);
            k += 1;
        }
        if hi > cur {
            out.push((cur, hi));
        }
    }
    out
}

/// [lo, hi) less a sorted, disjoint list inside it.
fn outside(list: &[Interval], lo: f64, hi: f64) -> Vec<Interval> {
    let mut out = Vec::new();
    let mut cur = lo;
    for &(s, e) in list {
        if s > cur {
            out.push((cur, s));
        }
        cur = cur.max(e);
    }
    if hi > cur {
        out.push((cur, hi));
    }
    out
}

#[derive(Clone, Copy)]
struct Span<'a> {
    start: f64,
    end: f64,
    class: Class,
    project: Option<&'a str>,
    app: Option<App>,
}

fn focus_spans<'a>(focus: &[(f64, Class, Option<&'a str>)], apps: &[(f64, Option<App>)]) -> Vec<Span<'a>> {
    focus
        .iter()
        .enumerate()
        .map(|(i, &(start, class, project))| {
            let app = apps.partition_point(|a| a.0 <= start).checked_sub(1).and_then(|j| apps[j].1);
            Span { start, end: focus.get(i + 1).map_or(f64::MAX, |f| f.0), class, project, app }
        })
        .collect()
}

fn is_agent(class: Class) -> bool {
    matches!(class, Class::AgentTerminal | Class::AgentApp | Class::WebAgent | Class::Editor)
}

pub fn is_work(class: Class) -> bool {
    is_agent(class) || matches!(class, Class::Terminal | Class::Testing | Class::Docs)
}

fn same_project(a: Option<&str>, b: Option<&str>) -> bool {
    a.is_none() || b.is_none() || a == b
}

// In v7 only `open` with no project fits any project; `exact` with none fits only none.
fn project_fits(open: Option<&str>, exact: Option<&str>, v7: bool) -> bool {
    if v7 {
        open.is_none() || open == exact
    } else {
        same_project(open, exact)
    }
}

// The window shows the work's project, or (credit_v9, credit_v16) is the kind it was typed in.
fn fits(s: &Span, project: Option<&str>, here: Option<Here>, v7: bool) -> bool {
    project_fits(project, s.project, v7) || is_here(s, here)
}

/// The part of a sorted, disjoint list inside [lo, hi).
fn within(list: &[Interval], lo: f64, hi: f64) -> Vec<Interval> {
    let first = list.partition_point(|w| w.1 <= lo);
    list[first..].iter().take_while(|w| w.0 < hi).map(|w| (w.0.max(lo), w.1.min(hi))).collect()
}

fn within_secs(list: &[Interval], lo: f64, hi: f64) -> f64 {
    let first = list.partition_point(|w| w.1 <= lo);
    let mut sum = 0.0;
    for &(s, e) in &list[first..] {
        if s >= hi {
            break;
        }
        sum += e.min(hi) - s.max(lo);
    }
    sum
}

fn has_overlap(list: &[Interval], lo: f64, hi: f64) -> bool {
    let first = list.partition_point(|w| w.1 <= lo);
    list.get(first).is_some_and(|w| w.0 < hi)
}

fn contains_point(list: &[Interval], at: f64) -> bool {
    let i = list.partition_point(|w| w.1 <= at);
    list.get(i).is_some_and(|w| w.0 <= at && at < w.1)
}

fn meet(a: &[Interval], b: &[Interval]) -> Vec<Interval> {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() && j < b.len() {
        let (s, e) = (a[i].0.max(b[j].0), a[i].1.min(b[j].1));
        if e > s {
            out.push((s, e));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// Time inside [lo, hi) that is in `base` while an agent window that `fits` was in front.
fn in_front(spans: &[Span], base: &[Interval], project: Option<&str>, here: Option<Here>, lo: f64, hi: f64, v7: bool) -> Vec<Interval> {
    let mut i = spans.partition_point(|s| s.end <= lo);
    let mut j = base.partition_point(|w| w.1 <= lo);
    let mut out = Vec::new();
    while i < spans.len() && j < base.len() {
        let s = &spans[i];
        if s.start >= hi {
            break;
        }
        if !(is_agent(s.class) && fits(s, project, here, v7)) {
            i += 1;
            continue;
        }
        let (bs, be) = base[j];
        if bs >= hi {
            break;
        }
        let (fs, fe) = (s.start.max(lo), s.end.min(hi));
        let (ws, we) = (bs.max(lo), be.min(hi));
        let (a, b) = (fs.max(ws), fe.min(we));
        if b > a {
            out.push((a, b));
        }
        if fe < we {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// The latest `budget` seconds of a sorted, disjoint list.
fn latest(list: &[Interval], budget: f64) -> Vec<Interval> {
    let mut left = budget;
    let mut out = Vec::new();
    for &(s, e) in list.iter().rev() {
        if left <= EPS {
            break;
        }
        let take = (e - s).min(left);
        out.push((e - take, e));
        left -= take;
    }
    out
}

fn typing_credits_v6<'a>(ev: &[&Event], labels: &[Option<&'a str>], spans: &[Span], base: &[Interval], typed: &Typed, params: &V6Params, v7: bool, v13: bool, v18: bool) -> Labeled<'a> {
    let mut last: HashMap<&str, (f64, f64)> = HashMap::new();
    let mut out = Vec::new();
    for (i, e) in ev.iter().enumerate() {
        let Kind::Prompt { session, words, pasted, sent, .. } = &e.kind else { continue };
        let hi = sent.filter(|s| v13 && *s >= e.ts - params.lookback_secs && *s <= e.ts).unwrap_or(e.ts);
        // From where the previous prompt arrived, or where it was sent when this one was sent before that (a burst of queued
        // prompts): between sending a prompt and its arrival nobody types it.
        let previous = last.insert(session, (e.ts, hi)).map(|(arrived, sent)| if arrived <= hi { arrived } else { sent });
        if *words < MIN_PROMPT_WORDS || (v18 && sent_elsewhere(typed, e)) {
            continue;
        }
        let count = if *pasted { (*words).min(PASTE_TYPED_WORDS_CAP) } else { *words };
        let lo = (e.ts - params.lookback_secs).max(previous.unwrap_or(f64::MIN));
        if hi < e.ts && hi <= lo {
            continue;
        }
        let seconds = in_front(spans, base, e.project.as_deref(), typed_in(typed, e), lo, hi, v7);
        for (start, end) in latest(&seconds, 60.0 * count as f64 / params.type_wpm) {
            out.push((Credit { start, end, project: e.project.clone(), class: CreditClass::Typing }, labels[i]));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn answered_credits<'a>(ev: &[&Event], labels: &[Option<&'a str>], spans: &[Span], presence: &[Interval], typed: &Typed, params: &V6Params, v7: bool, v16: bool) -> Labeled<'a> {
    let mut here_of = HereOf::new();
    let mut out = Vec::new();
    for (i, e) in ev.iter().enumerate() {
        if let Kind::Prompt { session, .. } = &e.kind {
            here_of.insert(session, (typed_in(typed, e), e.ts));
        }
        let Kind::Answered { session, asked, shown_words, answer_words, .. } = &e.kind else { continue };
        if !(*asked < e.ts) {
            continue;
        }
        let budget = 60.0 * (*shown_words as f64 / READ_WPM + *answer_words as f64 / params.type_wpm) + params.answer_think_secs;
        let here = carried(&here_of, session, e.ts, v16);
        let seconds = in_front(spans, presence, e.project.as_deref(), here, asked.max(e.ts - params.answer_window_secs), e.ts, v7);
        for (start, end) in latest(&seconds, budget.min(params.answer_max_secs)) {
            out.push((Credit { start, end, project: e.project.clone(), class: CreditClass::Reading }, labels[i]));
        }
    }
    out
}

struct Reply<'a> {
    session: &'a str,
    from: f64,
    until: f64,
    budget: f64,
    project: Option<&'a str>,
    label: Option<&'a str>,
    here: Option<Here>,
}

type Pending<'a> = (f64, usize, Option<&'a str>, Option<&'a str>, Option<Here>, f64);

#[allow(clippy::too_many_arguments)]
fn replies<'a>(ev: &[&'a Event], labels: &[Option<&'a str>], typed: &Typed, params: &V6Params, v7: bool, v10: bool, v14: bool, v16: bool) -> Vec<Reply<'a>> {
    let cap = if v10 { READ_MAX_SECS } else { f64::INFINITY };
    let mut pending: HashMap<&'a str, Pending<'a>> = HashMap::new();
    let mut here_of = HereOf::new();
    let mut out = Vec::new();
    let mut unprompted: HashMap<&'a str, f64> = HashMap::new();
    let mut close = |session: &'a str, (from, reply_words, project, label, here, think): Pending<'a>, until: f64| {
        let until = until.min(from + params.read_expiry_secs);
        out.push(Reply { session, from, until, budget: (60.0 * reply_words as f64 / READ_WPM + think).min(cap), project, label, here });
    };
    for (i, e) in ev.iter().enumerate() {
        match &e.kind {
            Kind::ReplyDone { session, reply_words, .. } => {
                let here = carried(&here_of, session, e.ts, v16);
                let woken = v14 && unprompted.insert(session, e.ts).is_some_and(|before| e.ts - before <= params.turn_max_secs);
                let think = if woken { 0.0 } else { params.think_secs };
                if let Some(old) = pending.insert(session, (e.ts, *reply_words, e.project.as_deref(), labels[i], here, think)) {
                    close(session, old, e.ts);
                }
            }
            Kind::Prompt { session, .. } => {
                here_of.insert(session, (typed_in(typed, e), e.ts));
                unprompted.remove(session.as_str());
                if let Some((from, words, project, label, here, think)) = pending.remove(session.as_str()) {
                    let project = if v7 { project } else { project.or(e.project.as_deref()) };
                    close(session, (from, words, project, if v7 { label } else { project }, here, think), e.ts);
                }
            }
            _ => {}
        }
    }
    for (session, reply) in pending {
        close(session, reply, f64::MAX);
    }
    out.sort_by(|a, b| a.from.total_cmp(&b.from).then(a.session.cmp(b.session)));
    out
}

fn is_t3_typed(r: &Reply) -> bool {
    matches!(r.here, Some(Here::App(App::T3Code) | Here::Unnamed))
}

#[derive(Default)]
struct UnnamedBuckets {
    t3_typed: BTreeSet<usize>,
    proj_none: BTreeSet<usize>,
    term_borrowed: BTreeSet<usize>,
    all: BTreeSet<usize>,
}

impl UnnamedBuckets {
    fn insert(&mut self, i: usize, r: &Reply, v7: bool) {
        if is_t3_typed(r) {
            self.t3_typed.insert(i);
        } else if r.project.is_none() {
            if v7 {
                self.proj_none.insert(i);
            }
        } else if v7 && r.here == Some(Here::Terminal) {
            self.term_borrowed.insert(i);
        }
        if !v7 {
            self.all.insert(i);
        }
    }

    fn remove(&mut self, i: usize, r: &Reply, v7: bool) {
        if is_t3_typed(r) {
            self.t3_typed.remove(&i);
        } else if r.project.is_none() {
            if v7 {
                self.proj_none.remove(&i);
            }
        } else if v7 && r.here == Some(Here::Terminal) {
            self.term_borrowed.remove(&i);
        }
        if !v7 {
            self.all.remove(&i);
        }
    }

    fn is_empty(&self) -> bool {
        self.t3_typed.is_empty() && self.proj_none.is_empty() && self.term_borrowed.is_empty() && self.all.is_empty()
    }

    fn best(&self, span_class: Class, v7: bool) -> Option<(u8, usize)> {
        if let Some(&i) = self.t3_typed.first() {
            return Some((0, i));
        }
        if !v7 {
            return self.all.first().map(|&i| (1, i));
        }
        if let Some(&i) = self.proj_none.first() {
            return Some((1, i));
        }
        if span_class == Class::AgentTerminal {
            return self.term_borrowed.first().map(|&i| (2, i));
        }
        None
    }
}

struct LiveReplies<'a> {
    v7: bool,
    has_unnamed: bool,
    by_until: BTreeSet<(crate::OrdF64, usize)>,
    all: BTreeSet<usize>,
    proj_none: BTreeSet<usize>,
    by_project: HashMap<&'a str, BTreeSet<usize>>,
    by_app: HashMap<App, BTreeSet<usize>>,
    by_app_project: HashMap<(App, &'a str), BTreeSet<usize>>,
    term_borrowed: BTreeSet<usize>,
    unnamed: UnnamedBuckets,
    by_session: HashMap<&'a str, UnnamedBuckets>,
    by_label: HashMap<&'a str, UnnamedBuckets>,
}

impl<'a> LiveReplies<'a> {
    fn new(v7: bool, has_unnamed: bool) -> Self {
        Self {
            v7,
            has_unnamed,
            by_until: BTreeSet::new(),
            all: BTreeSet::new(),
            proj_none: BTreeSet::new(),
            by_project: HashMap::new(),
            by_app: HashMap::new(),
            by_app_project: HashMap::new(),
            term_borrowed: BTreeSet::new(),
            unnamed: UnnamedBuckets::default(),
            by_session: HashMap::new(),
            by_label: HashMap::new(),
        }
    }

    fn remove_from<K: Eq + std::hash::Hash>(map: &mut HashMap<K, BTreeSet<usize>>, key: &K, i: usize) {
        if let Some(set) = map.get_mut(key) {
            set.remove(&i);
            if set.is_empty() {
                map.remove(key);
            }
        }
    }

    fn min_first(a: Option<&BTreeSet<usize>>, b: Option<&BTreeSet<usize>>) -> Option<usize> {
        match (a.and_then(|s| s.first().copied()), b.and_then(|s| s.first().copied())) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (x, y) => x.or(y),
        }
    }

    fn insert(&mut self, i: usize, r: &Reply<'a>) {
        self.by_until.insert((crate::OrdF64(r.until), i));
        if !self.v7 {
            self.all.insert(i);
        }
        match r.project {
            None => {
                self.proj_none.insert(i);
            }
            Some(p) => {
                self.by_project.entry(p).or_default().insert(i);
            }
        }
        match r.here {
            Some(Here::App(app)) => {
                self.by_app.entry(app).or_default().insert(i);
                if let Some(p) = r.project {
                    self.by_app_project.entry((app, p)).or_default().insert(i);
                }
            }
            Some(Here::Terminal) if r.project.is_some() => {
                self.term_borrowed.insert(i);
            }
            _ => {}
        }
        if self.has_unnamed {
            self.unnamed.insert(i, r, self.v7);
            self.by_session.entry(r.session).or_default().insert(i, r, self.v7);
            if let Some(l) = r.label {
                self.by_label.entry(l).or_default().insert(i, r, self.v7);
            }
        }
    }

    fn remove(&mut self, i: usize, r: &Reply<'a>) {
        self.by_until.remove(&(crate::OrdF64(r.until), i));
        if !self.v7 {
            self.all.remove(&i);
        }
        match r.project {
            None => {
                self.proj_none.remove(&i);
            }
            Some(p) => Self::remove_from(&mut self.by_project, &p, i),
        }
        match r.here {
            Some(Here::App(app)) => {
                Self::remove_from(&mut self.by_app, &app, i);
                if let Some(p) = r.project {
                    Self::remove_from(&mut self.by_app_project, &(app, p), i);
                }
            }
            Some(Here::Terminal) if r.project.is_some() => {
                self.term_borrowed.remove(&i);
            }
            _ => {}
        }
        if self.has_unnamed {
            self.unnamed.remove(i, r, self.v7);
            if let Some(b) = self.by_session.get_mut(r.session) {
                b.remove(i, r, self.v7);
                if b.is_empty() {
                    self.by_session.remove(r.session);
                }
            }
            if let Some(l) = r.label {
                if let Some(b) = self.by_label.get_mut(l) {
                    b.remove(i, r, self.v7);
                    if b.is_empty() {
                        self.by_label.remove(l);
                    }
                }
            }
        }
    }

    fn min_until(&self) -> Option<f64> {
        self.by_until.first().map(|&(crate::OrdF64(u), _)| u)
    }

    fn pop_expired(&mut self, x: f64, replies: &[Reply<'a>]) {
        while let Some(&(crate::OrdF64(until), i)) = self.by_until.first() {
            if until > x {
                break;
            }
            self.remove(i, &replies[i]);
        }
    }

    fn best(&self, span: &Span, last: Option<(&str, Option<&str>)>) -> Option<usize> {
        if unnamed(span) {
            if let Some((s, p)) = last {
                let by_s = self.by_session.get(s).and_then(|b| b.best(span.class, self.v7));
                let by_p = p.and_then(|l| self.by_label.get(l)).and_then(|b| b.best(span.class, self.v7));
                if let Some((_, i)) = [by_s, by_p].into_iter().flatten().min() {
                    return Some(i);
                }
            }
            return self.unnamed.best(span.class, self.v7).map(|(_, i)| i);
        }
        let app = span.app;
        if let Some(sp) = span.project {
            let agent = is_agent(span.class);
            if let Some(app) = app {
                if agent {
                    if let Some(&i) = self.by_app_project.get(&(app, sp)).and_then(|s| s.first()) {
                        return Some(i);
                    }
                }
                if let Some(&i) = self.by_app.get(&app).and_then(|s| s.first()) {
                    return Some(i);
                }
            }
            if agent {
                if let Some(&i) = self.by_project.get(sp).and_then(|s| s.first()) {
                    return Some(i);
                }
            }
            return Self::min_first(self.by_project.get(sp), Some(&self.proj_none));
        }
        if let Some(app) = app {
            if let Some(&i) = self.by_app.get(&app).and_then(|s| s.first()) {
                return Some(i);
            }
        }
        if !self.v7 {
            return self.all.first().copied();
        }
        if let Some(&i) = self.proj_none.first() {
            return Some(i);
        }
        if span.class == Class::AgentTerminal {
            return self.term_borrowed.first().copied();
        }
        None
    }
}

// Each second goes to one reply. A reply's budget is spent only by seconds a work window showing its project was in
// front, so time elsewhere pauses it. Where several want a second, the one whose project the agent window in front
// shows comes first, then the oldest. In a T3 Code window that names no project (credit_v17) the thread the person last
// sent a prompt to there, at most HERE_CARRY_SECS ago, and its project come before the rest.
fn reading_credits_v6<'a>(
    ev: &[&'a Event],
    labels: &[Option<&'a str>],
    spans: &[Span],
    presence: &[Interval],
    typed: &Typed,
    params: &V6Params,
    v7: bool,
    v10: bool,
    v14: bool,
    v16: bool,
) -> Labeled<'a> {
    let replies = replies(ev, labels, typed, params, v7, v10, v14, v16);
    let sends = t3_sends(ev, labels, typed, params.lookback_secs);
    let mut left: Vec<f64> = replies.iter().map(|r| r.budget).collect();
    let mut next = 0;
    let mut live = LiveReplies::new(v7, spans.iter().any(|s| is_work(s.class) && unnamed(s)));
    let mut out = Vec::new();
    for span in spans.iter().filter(|s| is_work(s.class)) {
        for (start, end) in within(presence, span.start, span.end) {
            let mut x = start;
            while x < end {
                while next < replies.len() && replies[next].from <= x {
                    if replies[next].until > x && left[next] > EPS {
                        live.insert(next, &replies[next]);
                    }
                    next += 1;
                }
                live.pop_expired(x, &replies);
                let upcoming = replies.get(next).map_or(f64::MAX, |r| r.from);
                let mut stop = live.min_until().map_or(end.min(upcoming), |u| end.min(upcoming).min(u));
                let mut last = None;
                if unnamed(span) {
                    let sent = sends.partition_point(|s| s.0 <= x);
                    stop = sends.get(sent).map_or(stop, |s| stop.min(s.0));
                    if let Some(&(at, session, project)) = sent.checked_sub(1).map(|i| &sends[i]).filter(|s| x < s.0 + HERE_CARRY_SECS) {
                        last = Some((session, project));
                        stop = stop.min(at + HERE_CARRY_SECS);
                    }
                }
                let mut at = x;
                while at < stop {
                    let Some(i) = live.best(span, last) else {
                        break;
                    };
                    let take = left[i].min(stop - at);
                    let credit = Credit { start: at, end: at + take, project: replies[i].project.map(str::to_string), class: CreditClass::Reading };
                    out.push((credit, replies[i].label));
                    left[i] -= take;
                    if left[i] <= EPS {
                        live.remove(i, &replies[i]);
                    }
                    at += take;
                }
                x = stop;
            }
        }
    }
    out
}

// When the person sent each prompt from a T3 Code window that named no project, and to which thread and project (credit_v17).
fn t3_sends<'a>(ev: &[&'a Event], labels: &[Option<&'a str>], typed: &Typed, lookback: f64) -> Vec<(f64, &'a str, Option<&'a str>)> {
    let sent = ev.iter().zip(labels).filter_map(|(e, label)| match &e.kind {
        Kind::Prompt { session, sent, .. } if matches!(typed_in(typed, e), Some(Here::Unnamed | Here::App(App::T3Code))) => Some((sent_at(*sent, e.ts, lookback), session.as_str(), *label)),
        _ => None,
    });
    let mut out: Vec<_> = sent.collect();
    out.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)));
    out
}

struct Running<'a> {
    from: f64,
    until: f64,
    project: Option<&'a str>,
    harness: Option<&'a str>,
}

// A turn runs from a session's first prompt or agent_start after its last reply_done to the next reply_done, or to
// the end of the log. Some sources emit no agent_start (gemini) and the rest only on the first tool call, so the
// prompt is what starts those.
fn running_turns<'a>(ev: &[&'a Event], params: &V6Params, v7: bool) -> Vec<Running<'a>> {
    if v7 {
        let own: Vec<Option<&str>> = ev.iter().map(|e| e.project.as_deref()).collect();
        return turns_v7(ev, &own, prompt_or_start, params.turn_max_secs);
    }
    let mut open: HashMap<&str, Running> = HashMap::new();
    let mut out = Vec::new();
    for e in ev {
        match &e.kind {
            Kind::Prompt { session, .. } | Kind::AgentStart { session } => {
                let t = open.entry(session).or_insert(Running { from: e.ts, until: f64::MAX, project: None, harness: None });
                t.project = t.project.or(e.project.as_deref());
                t.harness = t.harness.or(e.harness.as_deref());
            }
            Kind::ReplyDone { session, .. } => {
                if let Some(t) = open.remove(session.as_str()) {
                    out.push(Running { until: e.ts, ..t });
                }
            }
            _ => {}
        }
    }
    out.extend(open.into_values());
    out.retain(|t| t.until > t.from);
    out.sort_by(|a, b| a.from.total_cmp(&b.from));
    out
}

fn prompt_or_start(kind: &Kind) -> Option<&str> {
    match kind {
        Kind::Prompt { session, .. } | Kind::AgentStart { session } => Some(session),
        _ => None,
    }
}

fn agent_start(kind: &Kind) -> Option<&str> {
    match kind {
        Kind::AgentStart { session } => Some(session),
        _ => None,
    }
}

// v7's turns, in pieces: each start (prompt or agent_start, as `starts` says) runs until the session's next start, its
// reply_done or `turn_max` after it, whichever comes first. So whether a turn runs at a time depends only on the
// `turn_max` before it. A project or harness counts from the start that names it, and later starts without one keep
// it while that start is less than `turn_max` old. `projects` are the starts' projects, one per event.
fn turns_v7<'a>(ev: &[&'a Event], projects: &[Option<&'a str>], starts: fn(&Kind) -> Option<&str>, turn_max: f64) -> Vec<Running<'a>> {
    struct Open<'a> {
        from: f64,
        project: Option<(&'a str, f64)>,
        harness: Option<(&'a str, f64)>,
    }
    let close = |o: &Open<'a>, at: f64| Running { from: o.from, until: at.min(o.from + turn_max), project: o.project.map(|p| p.0), harness: o.harness.map(|h| h.0) };
    let mut open: HashMap<&str, Open> = HashMap::new();
    let mut out = Vec::new();
    for (i, e) in ev.iter().enumerate() {
        if let Kind::ReplyDone { session, .. } = &e.kind {
            if let Some(o) = open.remove(session.as_str()) {
                out.push(close(&o, e.ts));
            }
        } else if let Some(session) = starts(&e.kind) {
            let last = open.remove(session);
            let named = |now: Option<&'a str>, before: Option<(&'a str, f64)>| now.map(|x| (x, e.ts)).or(before.filter(|b| e.ts < b.1 + turn_max));
            let next = Open {
                from: e.ts,
                project: named(projects[i], last.as_ref().and_then(|o| o.project)),
                harness: named(e.harness.as_deref(), last.as_ref().and_then(|o| o.harness)),
            };
            out.extend(last.map(|o| close(&o, e.ts)));
            open.insert(session, next);
        }
    }
    out.extend(open.values().map(|o| close(o, f64::INFINITY)));
    out.retain(|t| t.until > t.from);
    out.sort_by(|a, b| a.from.total_cmp(&b.from));
    out
}

// When the person edited something themselves: an editor heartbeat that wrote lines by hand, or a saved file no
// agent_edit of that project touched nearby (only where every turn running then comes from a harness that makes them).
fn edit_evidence<'a>(ev: &[&'a Event], turns: &[Running], params: &V6Params, v7: bool) -> Vec<(f64, Option<&'a str>)> {
    let agent_edits: Vec<(f64, Option<&str>, &str)> = ev
        .iter()
        .filter_map(|e| match &e.kind {
            Kind::AgentEdit { path, .. } => Some((e.ts, e.project.as_deref(), path.as_str())),
            _ => None,
        })
        .collect();
    let mut untraced_all: Vec<Interval> = Vec::new();
    let mut untraced_none: Vec<Interval> = Vec::new();
    let mut untraced_by: HashMap<&str, Vec<Interval>> = HashMap::new();
    for t in turns {
        if !t.harness.is_some_and(|h| EDIT_TRACED.contains(&h)) {
            untraced_all.push((t.from, t.until));
            match t.project {
                Some(p) => untraced_by.entry(p).or_default().push((t.from, t.until)),
                None => untraced_none.push((t.from, t.until)),
            }
        }
    }
    let untraced_all = union(untraced_all);
    let untraced_none = union(untraced_none);
    let untraced_by: HashMap<&str, Vec<Interval>> = untraced_by.into_iter().map(|(k, v)| (k, union(v))).collect();
    let mut out = Vec::new();
    for e in ev {
        match &e.kind {
            Kind::Heartbeat { at, write: true, human_lines: Some(lines), .. } if *lines > 0 && (!v7 || (e.ts - at).abs() <= HEARTBEAT_LAG_SECS) => {
                out.push((*at, e.project.as_deref()))
            }
            Kind::FileSave { paths, .. } => {
                let untraced = match e.project.as_deref() {
                    None => contains_point(&untraced_all, e.ts),
                    Some(p) => {
                        untraced_by.get(p).is_some_and(|iv| contains_point(iv, e.ts))
                            || (!v7 && contains_point(&untraced_none, e.ts))
                    }
                };
                if untraced {
                    continue;
                }
                let first = agent_edits.partition_point(|a| a.0 < e.ts - params.edit_evidence_secs);
                let near: Vec<_> = agent_edits[first..]
                    .iter()
                    .take_while(|a| a.0 <= e.ts + params.edit_evidence_secs)
                    .filter(|a| a.1 == e.project.as_deref())
                    .collect();
                if paths.iter().any(|p| !near.iter().any(|a| a.2 == p)) {
                    out.push((e.ts, e.project.as_deref()));
                }
            }
            _ => {}
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out
}

// credit_v8's: a file the person's editor saved, unless an agent edited that file nearby (the editor saving its change), or
// the plugin put the new lines down to AI, or an agent that saves through the editor was running in that project and the
// plugin didn't see the person type new lines.
fn editor_evidence<'a>(ev: &[&'a Event], turns: &[Running], params: &V6Params, v12: bool) -> Vec<(f64, Option<&'a str>)> {
    let agent_edits: Vec<(f64, Option<&str>, &str)> = ev
        .iter()
        .filter_map(|e| match &e.kind {
            Kind::AgentEdit { path, .. } => Some((e.ts, e.project.as_deref(), path.as_str())),
            _ => None,
        })
        .collect();
    let mut ed_all: Vec<Interval> = Vec::new();
    let mut ed_none: Vec<Interval> = Vec::new();
    let mut ed_by: HashMap<&str, Vec<Interval>> = HashMap::new();
    for t in turns {
        if t.harness.is_some_and(|h| IN_EDITOR.contains(&h)) {
            ed_all.push((t.from, t.until));
            match t.project {
                Some(p) => ed_by.entry(p).or_default().push((t.from, t.until)),
                None => ed_none.push((t.from, t.until)),
            }
        }
    }
    let ed_all = union(ed_all);
    let ed_none = union(ed_none);
    let ed_by: HashMap<&str, Vec<Interval>> = ed_by.into_iter().map(|(k, v)| (k, union(v))).collect();
    let mut out = Vec::new();
    for e in ev {
        let Kind::Heartbeat { at, write: true, path, ai_lines, human_lines, .. } = &e.kind else { continue };
        if (e.ts - at).abs() > HEARTBEAT_LAG_SECS {
            continue;
        }
        let project = e.project.as_deref();
        let typed = human_lines.is_some_and(|n| n > 0);
        if ai_lines.is_some_and(|n| n > 0) && !typed {
            continue;
        }
        let first = agent_edits.partition_point(|a| a.0 < at - params.edit_evidence_secs);
        let agent = path.as_deref().is_some_and(|p| {
            agent_edits[first..].iter().take_while(|a| a.0 <= at + params.edit_evidence_secs).any(|a| a.1 == project && a.2 == p)
        });
        let in_editor = !typed
            && match project {
                None => contains_point(&ed_all, *at),
                Some(p) => ed_by.get(p).is_some_and(|iv| contains_point(iv, *at)) || (v12 && contains_point(&ed_none, *at)),
            };
        if !agent && (typed || !in_editor) {
            out.push((*at, project));
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out
}

fn editing_credits_v6(edits: Vec<Credit>, turns: &[Running], evidence: &[(f64, Option<&str>)], reach: f64, v7: bool, v12: bool) -> Vec<Credit> {
    let busy = union(turns.iter().map(|t| (t.from, t.until)).collect());
    let mut running_cache: HashMap<Option<String>, Vec<Interval>> = HashMap::new();
    let mut out = Vec::with_capacity(edits.len());
    for c in edits {
        if !has_overlap(&busy, c.start, c.end) {
            out.push(c);
            continue;
        }
        let project = c.project.as_deref();
        let all_running = running_cache.entry(c.project.clone()).or_insert_with(|| {
            union(
                turns
                    .iter()
                    .filter(|t| project_fits(project, t.project, v7) || (v12 && t.project.is_none()))
                    .map(|t| (t.from, t.until))
                    .collect(),
            )
        });
        let running = within(all_running, c.start, c.end);
        let first = evidence.partition_point(|x| x.0 < c.start - reach);
        let vouched = union(
            evidence[first..]
                .iter()
                .take_while(|x| x.0 <= c.end + reach)
                .filter(|x| project.is_none() || x.1 == project)
                .map(|x| (x.0 - reach, x.0 + reach))
                .collect(),
        );
        out.extend(without(vec![c.clone()], &running));
        out.extend(meet(&running, &vouched).into_iter().map(|(start, end)| Credit { start, end, ..c.clone() }));
    }
    out
}

/// Seconds a typing credit may stand on: presence, and where the log says so, only seconds with input.
fn typing_base(presents: &[(f64, f64, Option<u64>)], presence: &[Interval]) -> Vec<Interval> {
    let mut seconds = Vec::with_capacity(presents.len() * 4);
    let mask = (1u64 << PRESENT_SECS as u32) - 1;
    for &(lo, hi, bits) in presents {
        match bits {
            Some(bits) => {
                let mut b = bits & mask;
                let start = hi - PRESENT_SECS;
                let mut pos = 0u32;
                while b != 0 {
                    let skip = b.trailing_zeros();
                    pos += skip;
                    b >>= skip;
                    let run = b.trailing_ones();
                    seconds.push((start + f64::from(pos), start + f64::from(pos + run)));
                    pos += run;
                    b >>= run;
                }
            }
            None => seconds.push((lo, hi)),
        }
    }
    meet(presence, &union(seconds))
}

fn borrow_projects(mut credits: Vec<Credit>, anchors: &[(f64, &str)]) -> Vec<Credit> {
    for c in credits.iter_mut().filter(|c| c.project.is_none()) {
        let before = anchors.partition_point(|a| a.0 < c.end);
        if let Some(&(ts, project)) = before.checked_sub(1).map(|i| &anchors[i]) {
            if c.start - ts <= INFER_SECS {
                c.project = Some(project.to_string());
            }
        }
    }
    credits
}

fn pause_windows(ev: &[&Event], v7: bool) -> Vec<Interval> {
    let mut out = Vec::new();
    let mut next_resume = f64::MAX;
    for e in ev.iter().rev() {
        match e.kind {
            Kind::Pause { until } => {
                let end = if v7 { until.min(next_resume).min(e.ts + PAUSE_MAX_SECS) } else { until.min(next_resume) };
                if end > e.ts {
                    out.push((e.ts, end));
                }
            }
            Kind::Resume {} => next_resume = e.ts,
            _ => {}
        }
    }
    out.reverse();
    union(out)
}

fn without(credits: Vec<Credit>, holes: &[Interval]) -> Vec<Credit> {
    if holes.is_empty() {
        return credits;
    }
    let mut out = Vec::with_capacity(credits.len());
    for c in credits {
        let mut cur = c.start;
        let first = holes.partition_point(|h| h.1 <= c.start);
        for &(hs, he) in &holes[first..] {
            if hs >= c.end {
                break;
            }
            if hs > cur {
                out.push(Credit { start: cur, end: hs, ..c.clone() });
            }
            cur = cur.max(he);
        }
        if c.end - cur > EPS {
            out.push(Credit { start: cur, ..c });
        }
    }
    out
}

pub fn unattributed_ai_secs(events: &[Event]) -> f64 {
    let mut ev: Vec<&Event> = events.iter().collect();
    ev.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    let windows = present_windows(&ev);
    let iv = reading_credits_v3(&ev, &windows).into_iter().filter(|c| c.project.is_none()).map(|c| (c.start, c.end));
    total_secs(&union(iv.collect()))
}

/// Each event's project the way credit_v11 labels it, in the order of `events`: its own, or for a prompt, agent_start,
/// reply_done or answered with a session and no project, the project its session's agent_edit events prove.
///
/// An agent started in a folder that is no project (home, a projects folder) works in repos inside it, and only its
/// edits name them. The event's turn runs from its session's latest prompt at or before it (the event itself when it is
/// a prompt, or when that prompt is TURN_MAX_SECS or more back) to the session's next prompt, at most TURN_MAX_SECS. If
/// all the turn's edits that name a project name the same one, that is the project. Else, when none of the turn's edits
/// names one, the single project all the session's edits within FILL_SECS of the turn's prompt name. An event with a
/// project keeps it.
pub fn filled_projects(events: &[Event]) -> Vec<Option<&str>> {
    let mut order: Vec<usize> = (0..events.len()).collect();
    order.sort_by(|&a, &b| events[a].ts.total_cmp(&events[b].ts));
    let ev: Vec<&Event> = order.iter().map(|&i| &events[i]).collect();
    let mut out = vec![None; events.len()];
    for (label, &i) in fills(&ev).into_iter().zip(&order) {
        out[i] = label;
    }
    out
}

/// The earliest times credit_v11's labels of events before `from` can still change when events at or after `from` arrive:
/// (the earliest second of credit they label, the earliest agent_start among them), infinity when none can. `events` need
/// hold only the prompts, replies, answers and agent_starts from 2 * TURN_MAX_SECS before `from` on.
pub fn unsettled_labels(events: &[Event], from: f64) -> (f64, f64) {
    let mut ev: Vec<&Event> = events.iter().collect();
    ev.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    let logs = session_logs(&ev);
    let params = V6Params::default();
    let reach = params.lookback_secs.max(params.answer_window_secs);
    let (mut credit, mut agent) = (f64::INFINITY, f64::INFINITY);
    for (i, e) in ev.iter().enumerate() {
        let Some(session) = fillable(&e.kind).filter(|_| e.project.is_none() && e.ts < from) else { continue };
        let Some((first, end)) = logs.get(session).and_then(|log| turn_of(&ev, log, i)) else { continue };
        if ev[first].ts + FILL_SECS >= from || end > from {
            if matches!(e.kind, Kind::AgentStart { .. }) {
                agent = agent.min(e.ts);
            } else {
                credit = credit.min(e.ts - reach);
            }
        }
    }
    (credit, agent)
}

/// A session's prompts and edits, as indices into the events sorted by time.
#[derive(Default)]
struct SessionLog {
    prompts: Vec<usize>,
    edits: Vec<usize>,
}

fn session_logs<'a>(ev: &[&'a Event]) -> HashMap<&'a str, SessionLog> {
    let mut logs: HashMap<&str, SessionLog> = HashMap::new();
    for (i, e) in ev.iter().enumerate() {
        match &e.kind {
            Kind::Prompt { session, .. } => logs.entry(session).or_default().prompts.push(i),
            Kind::AgentEdit { session, .. } if e.ts.is_finite() => logs.entry(session).or_default().edits.push(i),
            _ => {}
        }
    }
    logs
}

fn fillable(kind: &Kind) -> Option<&str> {
    match kind {
        Kind::Prompt { session, .. } | Kind::AgentStart { session } | Kind::ReplyDone { session, .. } | Kind::Answered { session, .. } => Some(session),
        _ => None,
    }
}

/// The index of the prompt that opens event `i`'s turn and the time the turn ends (see `filled_projects`).
fn turn_of(ev: &[&Event], log: &SessionLog, i: usize) -> Option<(usize, f64)> {
    let ts = ev[i].ts;
    if !ts.is_finite() {
        return None;
    }
    let first = match &ev[i].kind {
        Kind::Prompt { .. } => i,
        _ => log.prompts[..log.prompts.partition_point(|&p| p < i)].last().copied().filter(|&p| ts - ev[p].ts < TURN_MAX_SECS).unwrap_or(i),
    };
    let from = ev[first].ts;
    let next = log.prompts[log.prompts.partition_point(|&p| p <= first)..].first().map_or(f64::INFINITY, |&p| ev[p].ts);
    Some((first, next.min(from + TURN_MAX_SECS)))
}

/// The one project the session's edits from `lo` while `inside` name, or none when they name none or several.
fn edited<'a>(ev: &[&'a Event], log: &SessionLog, lo: f64, inside: impl Fn(f64) -> bool) -> (Option<&'a str>, bool) {
    let (mut one, mut many) = (None, false);
    for &k in log.edits[log.edits.partition_point(|&k| ev[k].ts < lo)..].iter().take_while(|&&k| inside(ev[k].ts)) {
        match (one, ev[k].project.as_deref()) {
            (_, None) => {}
            (None, name) => one = name,
            (Some(a), Some(b)) => many |= a != b,
        }
    }
    (one, many)
}

fn fills<'a>(ev: &[&'a Event]) -> Vec<Option<&'a str>> {
    let mut out: Vec<Option<&str>> = ev.iter().map(|e| e.project.as_deref()).collect();
    let logs = session_logs(ev);
    let mut turns: HashMap<(&str, usize), Option<&str>> = HashMap::new();
    for (i, e) in ev.iter().enumerate() {
        let Some(session) = fillable(&e.kind).filter(|_| e.project.is_none()) else { continue };
        let Some(log) = logs.get(session).filter(|log| !log.edits.is_empty()) else { continue };
        let Some((first, end)) = turn_of(ev, log, i) else { continue };
        out[i] = *turns.entry((session, first)).or_insert_with(|| {
            let from = ev[first].ts;
            match edited(ev, log, from, |t| t < end) {
                (_, true) => None,
                (Some(p), _) => Some(p),
                (None, _) => match edited(ev, log, from - FILL_SECS, |t| t <= from + FILL_SECS) {
                    (Some(p), false) => Some(p),
                    _ => None,
                },
            }
        });
    }
    out
}

pub fn agent_runtime(events: &[Event]) -> Vec<Interval> {
    union(agent_turns(events).into_iter().map(|t| t.0).collect())
}

/// The pieces of agent_runtime with their projects: credit_v7's turns, started by agent_start only, each in the
/// project its start names or keeps (a reply in another project doesn't move it). A start that names none takes the
/// project `filled_projects` gives it. A piece that neither the session's
/// next agent_start nor its reply_done ends runs until the last event at most TURN_MAX after it, so a turn still
/// running counts as far as the log goes and a later recompute extends it.
pub fn agent_turns(events: &[Event]) -> Vec<(Interval, Option<&str>)> {
    let mut ev: Vec<&Event> = events.iter().collect();
    ev.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    // These are written by kairosd about itself and the computer, not by anything the agent or the person did.
    let about_the_device = |k: &Kind| {
        matches!(
            k,
            Kind::Receipt { .. }
                | Kind::Slept { .. }
                | Kind::Screen { .. }
                | Kind::Machine { .. }
                | Kind::Uploads { .. }
                | Kind::Reader { .. }
                | Kind::Blocked { .. }
                | Kind::Exclusions { .. }
                | Kind::Frame { .. }
                | Kind::FrameDeleted { .. }
                | Kind::FrameProject { .. }
                | Kind::LatePrompt { .. }
        )
    };
    let times: Vec<f64> = ev.iter().filter(|e| !about_the_device(&e.kind)).map(|e| e.ts).collect();
    let projects = fills(&ev);
    turns_v7(&ev, &projects, agent_start, TURN_MAX_SECS)
        .into_iter()
        .filter_map(|t| {
            let last = times[..times.partition_point(|&x| x <= t.until)].last().copied()?;
            (last > t.from).then_some(((t.from, last), t.project))
        })
        .collect()
}

fn reading_credits(ev: &[&Event]) -> Vec<Credit> {
    let mut pending: HashMap<&str, (f64, usize, Option<&str>)> = HashMap::new();
    let mut out = Vec::new();
    for e in ev {
        match &e.kind {
            Kind::ReplyDone { session, reply_words, .. } => {
                pending.insert(session, (e.ts, *reply_words, e.project.as_deref()));
            }
            Kind::Prompt { session, words, pasted, .. } => {
                let Some((t0, reply_words, project)) = pending.remove(session.as_str()) else {
                    continue;
                };
                let gap = e.ts - t0;
                if gap <= 0.0 || *words < MIN_PROMPT_WORDS {
                    continue;
                }
                let typed = if *pasted { (*words).min(PASTE_TYPED_WORDS_CAP) } else { *words };
                let allowed = 60.0 * (reply_words as f64 / READ_WPM + typed as f64 / TYPE_WPM) + THINK_SECS;
                out.push(Credit {
                    start: t0,
                    end: t0 + gap.min(allowed),
                    project: project.or(e.project.as_deref()).map(str::to_string),
                    class: CreditClass::Reading,
                });
            }
            _ => {}
        }
    }
    out
}

fn class_v1(class: Class) -> Option<CreditClass> {
    match class {
        Class::Editor => Some(CreditClass::Editing),
        Class::Testing => Some(CreditClass::Testing),
        _ => None,
    }
}

fn class_v4(class: Class) -> Option<CreditClass> {
    match class {
        Class::Docs => Some(CreditClass::Docs),
        other => class_v3(other),
    }
}

fn class_v5(class: Class) -> Option<CreditClass> {
    match class {
        Class::Editor => Some(CreditClass::Editing),
        Class::Terminal => Some(CreditClass::Terminal),
        Class::Testing => Some(CreditClass::Testing),
        _ => None,
    }
}

fn class_v3(class: Class) -> Option<CreditClass> {
    match class {
        Class::Editor => Some(CreditClass::Editing),
        Class::Terminal => Some(CreditClass::Terminal),
        Class::Testing => Some(CreditClass::Testing),
        Class::WebAgent => Some(CreditClass::WebAgent),
        _ => None,
    }
}

fn present_windows(ev: &[&Event]) -> Vec<Interval> {
    presents(ev).into_iter().map(|p| (p.0, p.1)).collect()
}

// Each present event's window (cut at the last idle) and its input bits, if the log has them.
fn presents(ev: &[&Event]) -> Vec<(f64, f64, Option<u64>)> {
    let idles: Vec<f64> = ev.iter().filter(|e| matches!(e.kind, Kind::Idle {})).map(|e| e.ts).collect();
    let mut out = Vec::new();
    for p in ev {
        let Kind::Present { input, .. } = &p.kind else { continue };
        let last_idle = idles[..idles.partition_point(|&t| t <= p.ts)].last().copied();
        let lo = (p.ts - PRESENT_SECS).max(last_idle.unwrap_or(f64::MIN));
        if p.ts > lo {
            out.push((lo, p.ts, input.as_deref().and_then(|h| u64::from_str_radix(h, 16).ok())));
        }
    }
    out
}

/// credit_v15's making time (see credit_v15).
fn making_credits(ev: &[&Event], presence: &[Interval]) -> Vec<Credit> {
    let mut deleted: HashSet<&str> = HashSet::new();
    let mut put: HashMap<&str, &str> = HashMap::new();
    for e in ev {
        match &e.kind {
            Kind::FrameDeleted { picture, .. } => {
                deleted.insert(picture);
            }
            Kind::FrameProject { pictures, to, .. } => put.extend(pictures.iter().map(|h| (h.as_str(), to.as_str()))),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for e in ev {
        let Kind::Frame { picture: Some(picture), front: Some(front), change, .. } = &e.kind else { continue };
        if *change == Some(0.0) || deleted.contains(picture.as_str()) || !front.is_finite() {
            continue;
        }
        let project = put.get(picture.as_str()).copied().or(e.project.as_deref());
        for (start, end) in within(presence, e.ts - front.clamp(0.0, FRAME_SECS), e.ts) {
            if end > start {
                out.push(Credit { start, end, project: project.map(str::to_string), class: CreditClass::Making });
            }
        }
    }
    out
}

fn presence_credits(focus: &[(f64, Class, Option<&str>)], windows: &[Interval], map: fn(Class) -> Option<CreditClass>) -> Vec<Credit> {
    let mut out = Vec::new();
    for &(lo, hi) in windows {
        let first = focus.partition_point(|f| f.0 <= lo).saturating_sub(1);
        for (i, &(fs, class, project)) in focus.iter().enumerate().skip(first) {
            if fs >= hi {
                break;
            }
            let Some(class) = map(class) else { continue };
            let fe = focus.get(i + 1).map_or(f64::MAX, |f| f.0);
            let (s, e) = (fs.max(lo), fe.min(hi));
            if e > s {
                out.push(Credit { start: s, end: e, project: project.map(str::to_string), class });
            }
        }
    }
    out
}

fn typing_credits(ev: &[&Event], project_only: bool) -> Vec<Credit> {
    ev.iter()
        .filter_map(|e| match &e.kind {
            Kind::Prompt { words, pasted, .. }
                if *words >= MIN_PROMPT_WORDS && (e.project.is_some() || !project_only) =>
            {
                let typed = if *pasted { (*words).min(PASTE_TYPED_WORDS_CAP) } else { *words };
                Some(Credit {
                    start: e.ts - 60.0 * typed as f64 / TYPE_WPM,
                    end: e.ts,
                    project: e.project.clone(),
                    class: CreditClass::Typing,
                })
            }
            _ => None,
        })
        .collect()
}

fn reading_credits_v3(ev: &[&Event], windows: &[Interval]) -> Vec<Credit> {
    let windows = union(windows.to_vec());
    let mut pending: HashMap<&str, (f64, usize, Option<&str>)> = HashMap::new();
    let mut out = Vec::new();
    let mut close = |t0: f64, reply_words: usize, project: Option<&str>, until: f64| {
        let end = t0 + (until - t0).min(60.0 * reply_words as f64 / READ_WPM + THINK_SECS);
        let first = windows.partition_point(|w| w.1 <= t0);
        for &(ws, we) in &windows[first..] {
            if ws >= end {
                break;
            }
            let (s, e) = (ws.max(t0), we.min(end));
            if e > s {
                out.push(Credit { start: s, end: e, project: project.map(str::to_string), class: CreditClass::Reading });
            }
        }
    };
    for e in ev {
        match &e.kind {
            Kind::ReplyDone { session, reply_words, .. } => {
                if let Some((t0, rw, project)) = pending.insert(session, (e.ts, *reply_words, e.project.as_deref())) {
                    close(t0, rw, project, e.ts);
                }
            }
            Kind::Prompt { session, .. } => {
                if let Some((t0, rw, project)) = pending.remove(session.as_str()) {
                    close(t0, rw, project.or(e.project.as_deref()), e.ts);
                }
            }
            _ => {}
        }
    }
    // Replies still unread can overlap; the oldest claims the shared time, never the map's order.
    let mut left: Vec<(&str, (f64, usize, Option<&str>))> = pending.into_iter().collect();
    left.sort_by(|a, b| a.1 .0.total_cmp(&b.1 .0).then(a.0.cmp(b.0)));
    for (_, (t0, rw, project)) in left {
        close(t0, rw, project, f64::MAX);
    }
    out
}

fn merge_sorted_intervals(a: &[Interval], b: &[Interval]) -> Vec<Interval> {
    let mut out: Vec<Interval> = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let next = match (a.get(i), b.get(j)) {
            (Some(&x), Some(&y)) if x.0 <= y.0 => {
                i += 1;
                x
            }
            (_, Some(&y)) => {
                j += 1;
                y
            }
            (Some(&x), None) => {
                i += 1;
                x
            }
            (None, None) => break,
        };
        match out.last_mut() {
            Some(last) if next.0 <= last.1 => last.1 = last.1.max(next.1),
            _ => out.push(next),
        }
    }
    out
}

fn resolve(groups: Vec<Vec<Credit>>) -> Vec<Credit> {
    let total_in: usize = groups.iter().map(Vec::len).sum();
    let mut covered: Vec<Interval> = Vec::new();
    let mut out: Vec<Credit> = Vec::with_capacity(total_in);
    let mut added: Vec<Interval> = Vec::new();
    for mut group in groups {
        if group.is_empty() {
            continue;
        }
        group.sort_by(|a, b| a.start.total_cmp(&b.start));
        added.clear();
        let mut ci = 0usize;
        let mut group_end = f64::NEG_INFINITY;
        for c in group {
            let mut cur = c.start.max(group_end);
            if c.end - cur <= EPS {
                continue;
            }
            while ci < covered.len() && covered[ci].1 <= cur {
                ci += 1;
            }
            let mut k = ci;
            while k < covered.len() && covered[k].0 < c.end {
                let (cs, ce) = covered[k];
                if cs - cur > EPS {
                    out.push(Credit { start: cur, end: cs, project: c.project.clone(), class: c.class });
                    added.push((cur, cs));
                    group_end = group_end.max(cs);
                }
                cur = cur.max(ce);
                k += 1;
            }
            if c.end - cur > EPS {
                out.push(Credit { start: cur, end: c.end, project: c.project, class: c.class });
                added.push((cur, c.end));
                group_end = group_end.max(c.end);
            }
        }
        if !added.is_empty() {
            covered = if covered.is_empty() {
                let mut m: Vec<Interval> = Vec::with_capacity(added.len());
                for &iv in &added {
                    match m.last_mut() {
                        Some(last) if iv.0 <= last.1 => last.1 = last.1.max(iv.1),
                        _ => m.push(iv),
                    }
                }
                m
            } else {
                merge_sorted_intervals(&covered, &added)
            };
        }
    }
    out.sort_by(|a, b| a.start.total_cmp(&b.start));
    let mut merged: Vec<Credit> = Vec::with_capacity(out.len());
    for c in out {
        match merged.last_mut() {
            Some(l) if l.project == c.project && l.class == c.class && c.start - l.end < EPS => {
                l.end = l.end.max(c.end)
            }
            _ => merged.push(c),
        }
    }
    merged
}

pub fn total_credit_secs(credits: &[Credit]) -> f64 {
    credits.iter().fold(0.0, |acc, c| acc + (c.end - c.start))
}

#[cfg(test)]
mod parity {
    use super::*;

    const EPOCH: f64 = 1_773_100_800.0;
    const CLASSES: [Class; 10] = [
        Class::AgentTerminal,
        Class::Editor,
        Class::Testing,
        Class::BrowserUnknown,
        Class::Other,
        Class::Terminal,
        Class::AgentApp,
        Class::WebAgent,
        Class::Docs,
        Class::Unknown,
    ];
    const CREDIT_CLASSES: [CreditClass; 9] = [
        CreditClass::Typing,
        CreditClass::Reading,
        CreditClass::Editing,
        CreditClass::Terminal,
        CreditClass::Testing,
        CreditClass::WebAgent,
        CreditClass::Docs,
        CreditClass::Bridge,
        CreditClass::Trip,
    ];
    const PROJECTS: [Option<&str>; 3] = [None, Some("a"), Some("b")];
    const APPS: [Option<App>; 4] = [None, Some(App::ClaudeDesktop), Some(App::CodexApp), Some(App::Unknown)];
    const HERES: [Option<Here>; 5] = [None, Some(Here::App(App::ClaudeDesktop)), Some(Here::App(App::CodexApp)), Some(Here::App(App::Unknown)), Some(Here::Terminal)];

    struct Rng(u64);

    impl Rng {
        fn new(seed: u64) -> Rng {
            Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03)
        }

        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }

        fn chance(&mut self, p: f64) -> bool {
            ((self.next() >> 11) as f64 / (1u64 << 53) as f64) < p
        }

        fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
            xs[self.below(xs.len())]
        }
    }

    // Offsets that land just inside, on and just past EPS, plus ordinary fractions.
    const NUDGE: [f64; 9] = [0.0, 0.0, 1e-7, EPS * 0.5, EPS, EPS * 1.5, EPS * 2.0, 0.25, 1.0];

    fn pool(rng: &mut Rng, base: f64, n: usize) -> Vec<f64> {
        let mut t = base;
        let mut out = Vec::new();
        while out.len() < n {
            t += match rng.below(4) {
                0 => rng.below(5) as f64,
                1 => rng.below(40) as f64 * 0.25,
                2 => rng.below(1000) as f64 * 1e-3,
                _ => rng.below(300) as f64 + (rng.next() >> 11) as f64 / (1u64 << 53) as f64,
            };
            out.push(t);
            if rng.chance(0.5) {
                out.push(t + rng.pick(&NUDGE));
            }
            if rng.chance(0.2) {
                out.push(t - rng.pick(&NUDGE));
            }
        }
        out.sort_by(|a, b| a.total_cmp(b));
        out.dedup();
        out
    }

    // Sorted, disjoint intervals whose ends come from `pool`, so two lists made from one pool touch and straddle each other.
    fn list(rng: &mut Rng, pool: &[f64], keep: f64, touch: bool, zero: bool, to_max: bool) -> Vec<Interval> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < pool.len() {
            if !rng.chance(keep) {
                i += 1;
                continue;
            }
            let j = i + if zero && rng.chance(0.1) { 0 } else { 1 + rng.below(3) };
            if j >= pool.len() {
                if to_max && rng.chance(0.3) {
                    out.push((pool[i], f64::MAX));
                }
                break;
            }
            out.push((pool[i], pool[j]));
            i = if touch && rng.chance(0.5) { j } else { j + 1 };
            if i == j && out.last().is_some_and(|l| l.0 == l.1) {
                i = j + 1;
            }
        }
        out
    }

    fn bits(c: &[Credit]) -> Vec<(u64, u64, Option<String>, CreditClass)> {
        c.iter().map(|c| (c.start.to_bits(), c.end.to_bits(), c.project.clone(), c.class)).collect()
    }

    fn ibits(l: &[Interval]) -> Vec<(u64, u64)> {
        l.iter().map(|i| (i.0.to_bits(), i.1.to_bits())).collect()
    }

    fn minus_reference(list: &[Interval], holes: &[Interval]) -> Vec<Interval> {
        list.iter().flat_map(|&(lo, hi)| outside(&within(holes, lo, hi), lo, hi)).collect()
    }

    fn in_front_reference(spans: &[Span], base: &[Interval], project: Option<&str>, here: Option<Here>, lo: f64, hi: f64, v7: bool) -> Vec<Interval> {
        let first = spans.partition_point(|s| s.end <= lo);
        let front: Vec<Interval> = spans[first..]
            .iter()
            .take_while(|s| s.start < hi)
            .filter(|s| is_agent(s.class) && fits(s, project, here, v7))
            .map(|s| (s.start.max(lo), s.end.min(hi)))
            .collect();
        meet(&front, &within(base, lo, hi))
    }

    fn typing_base_reference(presents: &[(f64, f64, Option<u64>)], presence: &[Interval]) -> Vec<Interval> {
        let mut seconds = Vec::new();
        for &(lo, hi, bits) in presents {
            match bits {
                Some(bits) => {
                    let start = hi - PRESENT_SECS;
                    seconds.extend((0..PRESENT_SECS as u32).filter(|i| bits >> i & 1 == 1).map(|i| (start + f64::from(i), start + f64::from(i) + 1.0)));
                }
                None => seconds.push((lo, hi)),
            }
        }
        meet(presence, &union(seconds))
    }

    fn resolve_reference(groups: Vec<Vec<Credit>>) -> Vec<Credit> {
        let mut covered: Vec<Interval> = Vec::new();
        let mut out: Vec<Credit> = Vec::new();
        for mut group in groups {
            group.sort_by(|a, b| a.start.total_cmp(&b.start));
            for c in group {
                let mut pieces = Vec::new();
                let mut cur = c.start;
                let first = covered.partition_point(|iv| iv.1 <= c.start);
                for &(s, e) in &covered[first..] {
                    if s >= c.end {
                        break;
                    }
                    if s > cur {
                        pieces.push((cur, s));
                    }
                    cur = cur.max(e);
                }
                if cur < c.end {
                    pieces.push((cur, c.end));
                }
                for (s, e) in pieces.into_iter().filter(|(s, e)| e - s > EPS) {
                    let at = covered.partition_point(|iv| iv.0 < s);
                    covered.insert(at, (s, e));
                    out.push(Credit { start: s, end: e, project: c.project.clone(), class: c.class });
                }
            }
        }
        out.sort_by(|a, b| a.start.total_cmp(&b.start));
        let mut merged: Vec<Credit> = Vec::new();
        for c in out {
            match merged.last_mut() {
                Some(l) if l.project == c.project && l.class == c.class && c.start - l.end < EPS => {
                    l.end = l.end.max(c.end)
                }
                _ => merged.push(c),
            }
        }
        merged
    }

    fn bases() -> [f64; 2] {
        [EPOCH, 0.0]
    }

    #[test]
    fn minus_matches_reference() {
        let mut failed: Vec<(usize, bool, bool, String)> = Vec::new();
        for seed in 0..40_000u64 {
            let mut rng = Rng::new(seed);
            let base = bases()[seed as usize % 2];
            let n = 4 + rng.below(40);
            let p = pool(&mut rng, base, n);
            let (touch, zero) = (rng.chance(0.5), rng.chance(0.3));
            let keep = 0.3 + 0.6 * rng.below(2) as f64;
            let a = list(&mut rng, &p, keep, touch, zero, true);
            let keep = 0.3 + 0.6 * rng.below(2) as f64;
            let (touch, zero) = (rng.chance(0.5), rng.chance(0.3));
            let b = list(&mut rng, &p, keep, touch, zero, true);
            let (new, old) = (minus(&a, &b), minus_reference(&a, &b));
            if ibits(&new) != ibits(&old) {
                failed.push((a.len() + b.len(), a.iter().any(|i| i.1 <= i.0), b.is_empty(), format!("seed {seed}\nlist {a:?}\nholes {b:?}\nnew {new:?}\nold {old:?}")));
            }
        }
        failed.sort_by_key(|f| f.0);
        let clean = failed.iter().filter(|f| !f.1).count();
        let with_holes = failed.iter().filter(|f| !f.2).count();
        assert!(
            failed.is_empty(),
            "{} failures, {clean} without an empty or inverted interval in the list, {with_holes} with non-empty holes\nsmallest: {}",
            failed.len(),
            failed.first().map_or("", |f| f.3.as_str())
        );
    }

    #[test]
    fn resolve_matches_reference() {
        for seed in 0..40_000u64 {
            let mut rng = Rng::new(seed);
            let base = bases()[seed as usize % 2];
            let n = 4 + rng.below(30);
            let p = pool(&mut rng, base, n);
            let heavy = rng.chance(0.3);
            let groups: Vec<Vec<Credit>> = (0..1 + rng.below(4))
                .map(|_| {
                    let n = if heavy { 20 + rng.below(40) } else { rng.below(12) };
                    let one_project = rng.chance(0.4);
                    let class = rng.pick(&CREDIT_CLASSES);
                    (0..n)
                        .map(|_| {
                            let i = rng.below(p.len());
                            let j = if rng.chance(0.15) { i } else { (i + rng.below(6)).min(p.len() - 1) };
                            let end = if rng.chance(0.03) { f64::MAX } else { p[j] };
                            Credit {
                                start: p[i],
                                end,
                                project: rng.pick(&PROJECTS).map(str::to_string),
                                class: if one_project { class } else { rng.pick(&CREDIT_CLASSES) },
                            }
                        })
                        .collect()
                })
                .collect();
            let (new, old) = (resolve(groups.clone()), resolve_reference(groups.clone()));
            assert_eq!(bits(&new), bits(&old), "seed {seed}\ngroups {groups:?}");
        }
    }

    #[test]
    fn resolve_matches_reference_on_disjoint_credits() {
        for seed in 0..10_000u64 {
            let mut rng = Rng::new(seed);
            let n = 6 + rng.below(40);
            let p = pool(&mut rng, EPOCH, n);
            let groups: Vec<Vec<Credit>> = (0..1 + rng.below(3))
                .map(|_| {
                    let touch = rng.chance(0.5);
                    list(&mut rng, &p, 0.5, touch, true, true)
                        .into_iter()
                        .map(|(start, end)| Credit { start, end, project: rng.pick(&PROJECTS).map(str::to_string), class: rng.pick(&CREDIT_CLASSES) })
                        .collect()
                })
                .collect();
            let (new, old) = (resolve(groups.clone()), resolve_reference(groups.clone()));
            assert_eq!(bits(&new), bits(&old), "seed {seed}\ngroups {groups:?}");
        }
    }

    #[test]
    fn in_front_matches_reference() {
        for seed in 0..40_000u64 {
            let mut rng = Rng::new(seed);
            let base = bases()[seed as usize % 2];
            let n = 6 + rng.below(40);
            let p = pool(&mut rng, base, n);
            let mut starts: Vec<f64> = (0..1 + rng.below(p.len())).map(|_| p[rng.below(p.len())]).collect();
            starts.sort_by(|a, b| a.total_cmp(b));
            let focus: Vec<(f64, Class, Option<&str>)> = starts.iter().map(|&t| (t, rng.pick(&CLASSES), rng.pick(&PROJECTS))).collect();
            let mut app_ts: Vec<f64> = (0..rng.below(4)).map(|_| p[rng.below(p.len())]).collect();
            app_ts.sort_by(|a, b| a.total_cmp(b));
            let apps: Vec<(f64, Option<App>)> = app_ts.iter().map(|&t| (t, rng.pick(&APPS))).collect();
            let spans = focus_spans(&focus, &apps);
            let keep = 0.3 + 0.6 * rng.below(2) as f64;
            let touch = rng.chance(0.5);
            let zero = rng.chance(0.3);
            let basel = list(&mut rng, &p, keep, touch, zero, true);
            for _ in 0..4 {
                let (a, b) = (p[rng.below(p.len())], p[rng.below(p.len())]);
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                let (project, here, v7) = (rng.pick(&PROJECTS), rng.pick(&HERES), rng.chance(0.5));
                let (new, old) = (in_front(&spans, &basel, project, here, lo, hi, v7), in_front_reference(&spans, &basel, project, here, lo, hi, v7));
                assert_eq!(
                    ibits(&new),
                    ibits(&old),
                    "seed {seed} lo {lo:?} hi {hi:?} project {project:?} here {here:?} v7 {v7}\nfocus {focus:?}\napps {apps:?}\nbase {basel:?}"
                );
            }
        }
    }

    #[test]
    fn typing_base_matches_reference() {
        for seed in 0..40_000u64 {
            let mut rng = Rng::new(seed);
            let base = bases()[seed as usize % 2];
            let n = 6 + rng.below(40);
            let p = pool(&mut rng, base + 100.0, n);
            let (touch, zero) = (rng.chance(0.5), rng.chance(0.3));
            let presence = list(&mut rng, &p, 0.5, touch, zero, true);
            let presents: Vec<(f64, f64, Option<u64>)> = (0..rng.below(10))
                .map(|_| {
                    let hi = p[rng.below(p.len())] + rng.pick(&NUDGE);
                    let lo = hi - rng.pick(&[0.0, 0.5, 1.0, 20.0, PRESENT_SECS]);
                    let bits = match rng.below(8) {
                        0 => None,
                        1 => Some(u64::MAX),
                        2 => Some(1 << (59 + rng.below(5))),
                        3 => Some(rng.next() | (0b111 << 59)),
                        4 => Some(rng.next() & rng.next()),
                        5 => Some(0),
                        6 => Some(((1u64 << 60) - 1) ^ (1 << rng.below(60))),
                        _ => Some(rng.next()),
                    };
                    (lo, hi, bits)
                })
                .collect();
            let (new, old) = (typing_base(&presents, &presence), typing_base_reference(&presents, &presence));
            assert_eq!(ibits(&new), ibits(&old), "seed {seed}\npresents {presents:?}\npresence {presence:?}");
        }
    }

    #[test]
    fn typing_base_matches_reference_on_every_single_bit_and_run() {
        let presence = vec![(EPOCH, EPOCH + 1000.0)];
        let mut masks = vec![0, u64::MAX, (1u64 << 60) - 1, 1 << 60, 1 << 63, 0b1010 << 56, 0xF0F0_F0F0_F0F0_F0F0];
        masks.extend((0..64).map(|i| 1u64 << i));
        for len in 1..=64u32 {
            for at in 0..=(64 - len) {
                masks.push((if len == 64 { u64::MAX } else { (1u64 << len) - 1 }) << at);
            }
        }
        for frac in [0.0, 0.25, 0.123456, 0.9999] {
            for &m in &masks {
                let presents = vec![(EPOCH + 100.0 + frac - PRESENT_SECS, EPOCH + 100.0 + frac, Some(m))];
                assert_eq!(ibits(&typing_base(&presents, &presence)), ibits(&typing_base_reference(&presents, &presence)), "mask {m:#x} frac {frac}");
            }
        }
    }

    fn pause_windows_reference(ev: &[&Event], v7: bool) -> Vec<Interval> {
        let mut out = Vec::new();
        for (i, e) in ev.iter().enumerate() {
            if let Kind::Pause { until } = e.kind {
                let resumed = ev[i + 1..].iter().find(|r| matches!(r.kind, Kind::Resume {})).map_or(f64::MAX, |r| r.ts);
                let end = if v7 { until.min(resumed).min(e.ts + PAUSE_MAX_SECS) } else { until.min(resumed) };
                if end > e.ts {
                    out.push((e.ts, end));
                }
            }
        }
        union(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn reading_credits_v6_reference<'a>(
        ev: &[&'a Event],
        labels: &[Option<&'a str>],
        spans: &[Span],
        presence: &[Interval],
        typed: &Typed,
        params: &V6Params,
        v7: bool,
        v10: bool,
        v14: bool,
        v16: bool,
    ) -> Labeled<'a> {
        let replies = replies(ev, labels, typed, params, v7, v10, v14, v16);
        let sends = t3_sends(ev, labels, typed, params.lookback_secs);
        let mut left: Vec<f64> = replies.iter().map(|r| r.budget).collect();
        let mut next = 0;
        let mut live: Vec<usize> = Vec::new();
        let mut out = Vec::new();
        for span in spans.iter().filter(|s| is_work(s.class)) {
            for (start, end) in within(presence, span.start, span.end) {
                let mut x = start;
                while x < end {
                    while next < replies.len() && replies[next].from <= x {
                        live.push(next);
                        next += 1;
                    }
                    live.retain(|&i| replies[i].until > x && left[i] > EPS);
                    let upcoming = replies.get(next).map_or(f64::MAX, |r| r.from);
                    let mut stop = live.iter().map(|&i| replies[i].until).fold(end.min(upcoming), f64::min);
                    let mut last = None;
                    if unnamed(span) {
                        let sent = sends.partition_point(|s| s.0 <= x);
                        stop = sends.get(sent).map_or(stop, |s| stop.min(s.0));
                        if let Some(&(at, session, project)) = sent.checked_sub(1).map(|i| &sends[i]).filter(|s| x < s.0 + HERE_CARRY_SECS) {
                            last = Some((session, project));
                            stop = stop.min(at + HERE_CARRY_SECS);
                        }
                    }
                    let mut at = x;
                    while at < stop {
                        let strong = |i: usize| is_agent(span.class) && span.project.is_some() && replies[i].project == span.project;
                        let typed_here = |i: usize| matches!(replies[i].here, Some(Here::App(_) | Here::Unnamed)) && is_here(span, replies[i].here);
                        let borrowed = |i: usize| replies[i].here == Some(Here::Terminal) && !project_fits(replies[i].project, span.project, v7);
                        let behind = |i: usize| last.is_some_and(|(s, p)| replies[i].session != s && (p.is_none() || replies[i].label != p));
                        let Some(i) = live
                            .iter()
                            .copied()
                            .filter(|&i| left[i] > EPS && fits(span, replies[i].project, replies[i].here, v7))
                            .min_by_key(|&i| (behind(i), !typed_here(i), !strong(i), borrowed(i), i))
                        else {
                            break;
                        };
                        let take = left[i].min(stop - at);
                        let credit = Credit { start: at, end: at + take, project: replies[i].project.map(str::to_string), class: CreditClass::Reading };
                        out.push((credit, replies[i].label));
                        left[i] -= take;
                        at += take;
                    }
                    x = stop;
                }
            }
        }
        out
    }

    fn lbits(list: &[(Credit, Option<&str>)]) -> Vec<(u64, u64, Option<String>, CreditClass, Option<String>)> {
        list.iter().map(|(c, l)| (c.start.to_bits(), c.end.to_bits(), c.project.clone(), c.class, l.map(str::to_string))).collect()
    }

    #[test]
    fn pause_windows_matches_reference() {
        for seed in 0..40_000u64 {
            let mut rng = Rng::new(seed);
            let base = bases()[seed as usize % 2];
            let n = rng.below(50);
            let p = pool(&mut rng, base, n.max(4));
            let mut events: Vec<Event> = (0..n)
                .map(|_| {
                    let ts = rng.pick(&p);
                    let kind = match rng.below(10) {
                        0..=3 => {
                            let until = match rng.below(9) {
                                0 => ts - 10.0,
                                1 => ts,
                                2 => ts + 1e-7,
                                3 => ts + PAUSE_MAX_SECS,
                                4 => f64::MAX,
                                5 => f64::INFINITY,
                                6 => f64::NAN,
                                7 => rng.pick(&p),
                                _ => ts + rng.below(200_000) as f64,
                            };
                            Kind::Pause { until }
                        }
                        4..=6 => Kind::Resume {},
                        _ => Kind::Idle {},
                    };
                    Event::new(ts, None, kind)
                })
                .collect();
            if rng.chance(0.5) {
                events.sort_by(|a, b| a.ts.total_cmp(&b.ts));
            }
            let ev: Vec<&Event> = events.iter().collect();
            for v7 in [false, true] {
                assert_eq!(ibits(&pause_windows(&ev, v7)), ibits(&pause_windows_reference(&ev, v7)), "seed {seed} v7 {v7}");
            }
        }
    }

    #[test]
    fn reading_credits_v6_matches_reference() {
        const ALL_APPS: [Option<App>; 8] = [
            None,
            Some(App::ClaudeDesktop),
            Some(App::CodexApp),
            Some(App::OpencodeDesktop),
            Some(App::AntigravityApp),
            Some(App::T3Code),
            Some(App::AmpApp),
            Some(App::Unknown),
        ];
        const ALL_CLASSES: [Class; 11] = [
            Class::AgentTerminal,
            Class::Editor,
            Class::Testing,
            Class::BrowserUnknown,
            Class::Other,
            Class::Terminal,
            Class::AgentApp,
            Class::WebAgent,
            Class::Docs,
            Class::Making,
            Class::Unknown,
        ];
        const SESSIONS: [&str; 6] = ["s0", "s1", "s2", "s3", "s4", "s5"];
        const PROJS: [Option<&str>; 4] = [None, Some("a"), Some("b"), Some("c")];
        let params = V6Params::default();
        for seed in 0..40_000u64 {
            let mut rng = Rng::new(seed);
            let base = bases()[seed as usize % 2];
            let pool_n = 6 + rng.below(30);
            let p = pool(&mut rng, base, pool_n);
            let n_events = rng.below(80);
            let mut events: Vec<Event> = (0..n_events)
                .map(|_| {
                    let ts = rng.pick(&p);
                    let project = rng.pick(&PROJS).map(str::to_string);
                    let kind = match rng.below(10) {
                        0..=3 => {
                            let session = rng.pick(&SESSIONS).to_string();
                            let reply_words = match rng.below(6) {
                                0 => 0,
                                1 => 1,
                                2 => 50,
                                3 => 500,
                                _ => rng.below(5000),
                            };
                            Kind::ReplyDone { session, reply_words, tools: 0, files_changed: 0, model: None }
                        }
                        4..=6 => {
                            let session = rng.pick(&SESSIONS).to_string();
                            let via = rng.pick(&ALL_APPS);
                            let sent = rng.chance(0.4).then(|| ts - rng.below(20) as f64);
                            Kind::Prompt {
                                words: rng.below(40),
                                pasted: rng.chance(0.2),
                                model: None,
                                session,
                                shape: None,
                                version: None,
                                via,
                                permissions: None,
                                text_hash: None,
                                sent,
                                sent_from: None,
                            }
                        }
                        7..=8 => {
                            let class = rng.pick(&ALL_CLASSES);
                            let app = rng.pick(&ALL_APPS);
                            Kind::Focus { class, app, testing: None }
                        }
                        _ => Kind::Present { input: None, keys: None, injected: None },
                    };
                    Event::new(ts, project, kind)
                })
                .collect();
            if rng.chance(0.85) {
                events.sort_by(|a, b| a.ts.total_cmp(&b.ts));
            }
            let ev: Vec<&Event> = events.iter().collect();
            let labels: Vec<Option<&str>> = ev.iter().map(|e| {
                if rng.chance(0.3) { rng.pick(&PROJS) } else { e.project.as_deref() }
            }).collect();
            let mut starts: Vec<f64> = (0..1 + rng.below(16)).map(|_| rng.pick(&p)).collect();
            starts.sort_by(|a, b| a.total_cmp(b));
            let focus: Vec<(f64, Class, Option<&str>)> = starts.iter().map(|&t| (t, rng.pick(&ALL_CLASSES), rng.pick(&PROJS))).collect();
            let mut app_ts: Vec<f64> = (0..rng.below(6)).map(|_| rng.pick(&p)).collect();
            app_ts.sort_by(|a, b| a.total_cmp(b));
            let apps: Vec<(f64, Option<App>)> = app_ts.iter().map(|&t| (t, rng.pick(&ALL_APPS))).collect();
            let spans = focus_spans(&focus, &apps);
            let (touch, zero) = (rng.chance(0.5), rng.chance(0.3));
            let presence = list(&mut rng, &p, 0.6, touch, zero, true);
            let typed: Typed = ev
                .iter()
                .filter_map(|e| {
                    let Kind::Prompt { session, .. } = &e.kind else { return None };
                    let here = match rng.below(10) {
                        0..=3 => return None,
                        4 => Here::Unnamed,
                        5 => Here::Terminal,
                        6 => Here::App(App::T3Code),
                        7 => Here::App(App::ClaudeDesktop),
                        8 => Here::App(App::CodexApp),
                        _ => Here::App(App::Unknown),
                    };
                    Some(((session.as_str(), e.ts.to_bits()), here))
                })
                .collect();
            let (v7, v10, v14, v16) = (rng.chance(0.6), rng.chance(0.5), rng.chance(0.5), rng.chance(0.5));
            let new = reading_credits_v6(&ev, &labels, &spans, &presence, &typed, &params, v7, v10, v14, v16);
            let old = reading_credits_v6_reference(&ev, &labels, &spans, &presence, &typed, &params, v7, v10, v14, v16);
            assert_eq!(lbits(&new), lbits(&old), "seed {seed} flags ({v7},{v10},{v14},{v16})");
        }
    }
}
