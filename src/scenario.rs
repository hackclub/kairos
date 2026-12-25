use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub enum Act {
    Write { path: &'static str, content: &'static str },
    /// `old` and `new` are whole lines that share none, so every harness counts the same lines.
    Edit { path: &'static str, old: &'static str, new: &'static str },
    Shell { cmd: &'static str },
    /// A command outside the harness's allow list, so a harness that asks first (Claude Code) shows a permission prompt.
    Asked { cmd: &'static str },
    /// The agent hands `task` to one subagent, which writes a file and answers with `say`.
    Spawn { task: &'static str, path: &'static str, content: &'static str, say: &'static str },
    /// The agent sends `message` to another T3 Code thread, with the tool T3 gives its agents. The model fills in `thread`.
    Send { message: &'static str, thread: &'static str },
}

/// Who sends a turn's prompt, in the `remote` scenario.
#[derive(Clone, Copy, Default, PartialEq)]
pub enum Sender {
    /// Typed in the app's own window.
    #[default]
    Here,
    Phone,
    /// The phone starts a new thread with it.
    PhoneThread,
    /// A browser on another computer.
    Web,
    /// The agent of the turn before.
    Agent,
    Schedule,
}

#[derive(Default)]
pub struct Turn {
    /// Typed one key at a time.
    pub prompt: &'static str,
    /// Pasted after the typed part in one go, the way a terminal pastes.
    pub paste: &'static str,
    pub acts: Vec<Act>,
    pub say: &'static str,
    /// kairosd is stopped and started again before this turn, the way an update does it.
    pub restart: bool,
    /// The harness is closed and opened again on the same session before this turn.
    pub reopen: bool,
    /// The model stops answering after the acts and the person presses Esc.
    pub interrupt: bool,
    /// Seconds the agent keeps working after its acts, with the person's hands off.
    pub wait: u64,
    /// Typed and sent while the turn before it is still working, so the harness queues it. The queued prompts of a turn are
    /// answered together, by the script of the last of them.
    pub queued: bool,
    pub from: Sender,
    /// The session is forked before this turn, which goes to the fork (OpenCode).
    pub fork: bool,
    /// The app gets a second account before this turn, which starts a thread on it (T3 Code).
    pub account: bool,
    /// An image is pasted into the message box before the prompt is typed.
    pub image: bool,
}

pub struct Scenario {
    pub name: &'static str,
    pub turns: Vec<Turn>,
}

/// What Kairos should report for one turn, worked out from the script alone.
#[derive(Debug, PartialEq)]
pub struct Want {
    pub prompt_words: usize,
    pub pasted: bool,
    pub paste_words: usize,
    /// Permission prompts the person answered, for a harness that asks.
    pub asks: usize,
    /// Kairos counts the agent as started at its first tool call.
    pub starts: usize,
    pub edits: Vec<(String, usize, usize)>,
    /// The edits that wrote a whole file.
    pub writes: Vec<(String, usize, usize)>,
    pub commits: usize,
    pub reply_words: usize,
    pub tools: usize,
    pub files: usize,
    /// The files the agent's own reply says it changed.
    pub paths: Vec<String>,
}

impl Turn {
    pub fn want(&self) -> Want {
        let (mut edits, mut writes) = (Vec::new(), Vec::new());
        let (mut commits, mut asks) = (0, 0);
        // A subagent's file is in the edits, but not in the files the agent's own reply says it changed.
        let mut own = Vec::new();
        for a in &self.acts {
            match a {
                Act::Write { path, content } | Act::Spawn { path, content, .. } => {
                    edits.push((path.to_string(), content.lines().count(), 0));
                    writes.push((path.to_string(), content.lines().count(), 0));
                    if matches!(a, Act::Write { .. }) {
                        own.push(path.to_string());
                    }
                }
                Act::Edit { path, old, new } => {
                    edits.push((path.to_string(), new.lines().count(), old.lines().count()));
                    own.push(path.to_string());
                }
                Act::Shell { cmd } => commits += usize::from(cmd.contains("git commit")),
                Act::Asked { .. } => asks += 1,
                Act::Send { .. } => {}
            }
        }
        let mut files = own;
        files.sort();
        files.dedup();
        let paste_words = self.paste.split_whitespace().count();
        Want {
            prompt_words: self.prompt.split_whitespace().count() + paste_words,
            // Kairos calls a prompt of more than 15 lines pasted, whoever typed it.
            pasted: self.paste.lines().count() > 15,
            paste_words,
            asks,
            starts: usize::from(!self.acts.is_empty()),
            files: files.len(),
            paths: files,
            edits,
            writes,
            commits,
            // An interrupted turn never gets its closing text.
            reply_words: if self.interrupt { 0 } else { self.say.split_whitespace().count() },
            tools: self.acts.len(),
        }
    }
}

impl Scenario {
    /// The project's files after every turn ran as scripted.
    pub fn files(&self) -> BTreeMap<String, String> {
        let mut files = BTreeMap::new();
        for a in self.turns.iter().flat_map(|t| &t.acts) {
            match a {
                Act::Write { path, content } | Act::Spawn { path, content, .. } => {
                    files.insert(path.to_string(), content.to_string());
                }
                Act::Edit { path, old, new } => {
                    if let Some(f) = files.get_mut(*path) {
                        *f = f.replacen(old, new, 1);
                    }
                }
                Act::Shell { .. } | Act::Asked { .. } | Act::Send { .. } => {}
            }
        }
        files
    }

    pub fn commits(&self) -> usize {
        self.turns.iter().map(|t| t.want().commits).sum()
    }
}

pub fn basic() -> Scenario {
    Scenario {
        name: "basic",
        turns: vec![
            Turn {
                prompt: "please write a small hello program in python, then commit it",
                acts: vec![
                    Act::Write { path: "hello.py", content: "def greet(name):\n    return \"hello \" + name\n\n\nprint(greet(\"world\"))\n" },
                    Act::Edit { path: "hello.py", old: "print(greet(\"world\"))", new: "print(greet(\"kairos\"))\nprint(greet(\"lab\"))" },
                    // Two plain commands, since Windows PowerShell has no `&&`.
                    Act::Shell { cmd: "git add -A" },
                    Act::Shell { cmd: "git commit -m \"add hello\"" },
                ],
                say: "Done. I wrote hello.py, changed the greeting and committed it.",
                ..Turn::default()
            },
            Turn {
                prompt: "now greet one more name and leave it uncommitted",
                acts: vec![Act::Edit { path: "hello.py", old: "print(greet(\"lab\"))", new: "print(greet(\"lab!\"))\nprint(greet(\"again\"))" }],
                say: "Added one more greeting.",
                wait: 45,
                ..Turn::default()
            },
            Turn { prompt: "what does hello.py print when it runs?", say: "It prints four greetings, one on each line.", ..Turn::default() },
            Turn {
                prompt: "move the names into a small module in a folder called pkg",
                acts: vec![
                    Act::Write { path: "pkg/util.py", content: "NAMES = [\"kairos\", \"lab\"]\n" },
                    Act::Edit { path: "hello.py", old: "print(greet(\"again\"))", new: "print(greet(\"again!\"))\nprint(greet(\"util\"))" },
                ],
                say: "The names are in pkg/util.py now.",
                ..Turn::default()
            },
            Turn {
                prompt: "commit that please",
                acts: vec![Act::Shell { cmd: "git add -A" }, Act::Shell { cmd: "git commit -m \"add util\"" }],
                say: "Committed.",
                restart: true,
                ..Turn::default()
            },
            Turn {
                prompt: "add one more small module next to it and leave it uncommitted",
                acts: vec![Act::Write { path: "pkg/more.py", content: "MORE = [\"again\"]\nLAST = \"util\"\n" }],
                say: "Added pkg/more.py.",
                reopen: true,
                ..Turn::default()
            },
            Turn {
                prompt: "this is what i get when i run it, can you keep it in a notes file? ",
                paste: LOG,
                acts: vec![Act::Write { path: "notes.txt", content: "the run printed four greetings\n" }],
                say: "I put a short note in notes.txt.",
                ..Turn::default()
            },
            Turn {
                prompt: "tag this version as lab-1",
                acts: vec![Act::Asked { cmd: "git tag lab-1" }],
                say: "Tagged it lab-1.",
                ..Turn::default()
            },
            // Claude Code's shell keeps the `cd` and its log follows it, the window stays on the folder it started in.
            Turn {
                prompt: "make an empty repo called inner in here and work from inside it",
                acts: vec![Act::Shell { cmd: "git init -q inner" }, Act::Shell { cmd: "cd inner" }],
                say: "Made inner and moved into it.",
                ..Turn::default()
            },
            Turn {
                prompt: "now say hi instead of hello everywhere",
                acts: vec![Act::Edit { path: "hello.py", old: "    return \"hello \" + name", new: "    return \"hi \" + name" }],
                say: "Changed hello to hi.",
                interrupt: true,
                ..Turn::default()
            },
            Turn { prompt: "ok stop there, that is enough for today", say: "Stopped. hello.py says hi now.", ..Turn::default() },
        ],
    }
}

/// What a person pastes from their terminal: 20 lines, more than Kairos takes for typed.
const LOG: &str = "$ python hello.py
hello kairos
hello lab!
hello again!
hello util
[run 1] started at 10:00:01
[run 1] loading names from pkg/util.py
[run 1] found 2 names
[run 1] greeting kairos
[run 1] greeting lab
[run 1] greeting again
[run 1] greeting util
[run 1] done in 0.02 s
[run 2] started at 10:00:05
[run 2] loading names from pkg/util.py
[run 2] found 2 names
[run 2] greeting kairos
[run 2] greeting lab
[run 2] done in 0.01 s
exit code 0
";

/// Two sessions at once, the first in the lab's own window and the second in another window in another project. The
/// person looks away from the first during its turns: briefly, for long, and at the second one's work.
pub fn two() -> (Scenario, Scenario) {
    let first = Scenario {
        name: "two",
        turns: vec![
            Turn {
                prompt: "please write a small hello program in python, then commit it",
                acts: vec![
                    Act::Write { path: "hello.py", content: "def greet(name):\n    return \"hello \" + name\n\n\nprint(greet(\"world\"))\n" },
                    Act::Shell { cmd: "git add -A" },
                    Act::Shell { cmd: "git commit -m \"add hello\"" },
                ],
                say: "Done. I wrote hello.py and committed it.",
                ..Turn::default()
            },
            Turn {
                prompt: "now greet one more name and leave it uncommitted",
                acts: vec![Act::Edit { path: "hello.py", old: "print(greet(\"world\"))", new: "print(greet(\"kairos\"))\nprint(greet(\"lab\"))" }],
                say: "Added one more greeting.",
                wait: 50,
                ..Turn::default()
            },
            Turn {
                prompt: "move the names into a small module in a folder called pkg",
                acts: vec![Act::Write { path: "pkg/util.py", content: "NAMES = [\"kairos\", \"lab\"]\n" }],
                say: "The names are in pkg/util.py now.",
                wait: 30,
                ..Turn::default()
            },
            Turn { prompt: "ok stop there, that is enough for today", say: "Stopped.", ..Turn::default() },
        ],
    };
    let second = Scenario {
        name: "two, second window",
        turns: vec![
            Turn {
                prompt: "write a short todo list in todo.md",
                acts: vec![Act::Write { path: "todo.md", content: "- read the docs\n- try the lab\n" }],
                say: "Wrote todo.md.",
                ..Turn::default()
            },
            Turn {
                prompt: "add one more item to it",
                acts: vec![Act::Edit { path: "todo.md", old: "- try the lab", new: "- try the lab again\n- ship it" }],
                say: "Added one.",
                ..Turn::default()
            },
        ],
    };
    (first, second)
}

/// For an app: the first five turns, typed into its own window, with the kairosd restart.
/// basic in a folder with no git and no project file (Documents/proj), the way OpenCode's desktop app starts people off.
/// The turns that only commit, tag or make a repo go, and so do the commits in the others.
pub fn plain() -> Scenario {
    let git = |a: &Act| matches!(a, Act::Shell { cmd } | Act::Asked { cmd } if cmd.starts_with("git ") || cmd.starts_with("cd "));
    let mut turns = basic().turns;
    turns.retain(|t| t.acts.is_empty() || !t.acts.iter().all(git));
    for t in &mut turns {
        t.acts.retain(|a| !git(a));
    }
    Scenario { name: "plain", turns }
}

/// Two prompts sent while the agent is still working on the first. The harness queues them and, once that turn has
/// ended, answers both in one go, so the first of them has no work of its own.
pub fn queued() -> Scenario {
    Scenario {
        name: "queued",
        turns: vec![
            Turn {
                prompt: "please write a small hello program in python",
                acts: vec![
                    Act::Write { path: "hello.py", content: "def greet(name):\n    return \"hello \" + name\n\n\nprint(greet(\"world\"))\n" },
                    Act::Edit { path: "hello.py", old: "print(greet(\"world\"))", new: "print(greet(\"kairos\"))\nprint(greet(\"lab\"))" },
                ],
                say: "Done. I wrote hello.py.",
                wait: 40,
                ..Turn::default()
            },
            Turn { prompt: "also greet one more name after that please", queued: true, ..Turn::default() },
            Turn {
                prompt: "and then add one last greeting for the team",
                acts: vec![Act::Edit { path: "hello.py", old: "print(greet(\"lab\"))", new: "print(greet(\"lab!\"))\nprint(greet(\"team\"))" }],
                say: "Added the last greeting.",
                queued: true,
                ..Turn::default()
            },
        ],
    }
}

/// The agent has a subagent write a file. Kairos counts what the subagent edits, and nothing it says or is asked.
/// The second turn edits a file of the agent's own, since Claude Code won't edit one it hasn't read.
pub fn subagent() -> Scenario {
    Scenario {
        name: "subagent",
        turns: vec![
            Turn {
                prompt: "please write a small main program in python and have a helper made next to it",
                acts: vec![
                    Act::Write { path: "main.py", content: "def main():\n    print(\"hello\")\n\n\nmain()\n" },
                    Act::Spawn {
                        task: "Create sub.py with one function named helper that returns the word helper, then answer with one short sentence.",
                        path: "sub.py",
                        content: "def helper():\n    return \"helper\"\n",
                        say: "Wrote sub.py with the helper function.",
                    },
                ],
                say: "Done. main.py is written and the helper is in sub.py.",
                ..Turn::default()
            },
            Turn {
                prompt: "now make main say a bit more",
                acts: vec![Act::Edit { path: "main.py", old: "    print(\"hello\")", new: "    print(\"hello from the lab\")\n    print(\"done\")" }],
                say: "Main says more now.",
                ..Turn::default()
            },
        ],
    }
}

pub fn app() -> Scenario {
    let mut s = basic();
    s.turns.truncate(5);
    Scenario { name: "app", turns: s.turns }
}

const HELLO: &str = "def greet(name):\n    return \"hello \" + name\n\n\nprint(greet(\"world\"))\n";

/// One T3 Code thread that gets prompts from everywhere T3 can send one: the app here, a paired phone, a browser on
/// another computer, another thread's agent and a schedule.
pub fn remote() -> Scenario {
    const FOR_THE_OTHER: &str = "the other thread asks you to stage whatever is left over";
    Scenario {
        name: "remote",
        turns: vec![
            Turn {
                prompt: "please write a small hello program in python, then commit it",
                acts: vec![Act::Write { path: "hello.py", content: HELLO }, Act::Shell { cmd: "git add -A" }, Act::Shell { cmd: "git commit -m \"add hello\"" }],
                say: "Done. I wrote hello.py and committed it, so the project now has a small program that greets the world when you run it.",
                ..Turn::default()
            },
            Turn {
                prompt: "i am on the bus now, put the names in a module called names please",
                acts: vec![Act::Write { path: "names.py", content: "NAMES = [\"kairos\", \"lab\"]\n" }],
                say: "The names are in names.py now.",
                from: Sender::Phone,
                ..Turn::default()
            },
            Turn {
                prompt: "start a second thread and have it tell the first one to stage its files",
                acts: vec![Act::Send { message: FOR_THE_OTHER, thread: "" }],
                say: "I told the other thread.",
                from: Sender::PhoneThread,
                ..Turn::default()
            },
            Turn { prompt: FOR_THE_OTHER, acts: vec![Act::Shell { cmd: "git add -A" }], say: "Everything is staged.", from: Sender::Agent, ..Turn::default() },
            Turn {
                prompt: "nightly check, look at what is staged and say so",
                acts: vec![Act::Shell { cmd: "git status --short" }],
                say: "Only names.py is staged.",
                from: Sender::Schedule,
                ..Turn::default()
            },
            Turn { prompt: "still on my phone, what does hello.py print when it runs?", say: "It greets the world on one line.", from: Sender::Phone, ..Turn::default() },
            Turn { prompt: "now from the browser on my other laptop, is anything left to commit?", say: "Yes, names.py is staged.", from: Sender::Web, ..Turn::default() },
            Turn { prompt: "back at my desk, commit that please", acts: vec![Act::Shell { cmd: "git commit -m \"add names\"" }], say: "Committed.", restart: true, ..Turn::default() },
        ],
    }
}

/// The same scenario with only the turns a person sent.
pub fn by_people(all: &Scenario) -> Scenario {
    let turns = all.turns.iter().filter(|t| !matches!(t.from, Sender::Agent | Sender::Schedule));
    let turns = turns.map(|t| Turn { prompt: t.prompt, paste: t.paste, acts: t.acts.clone(), say: t.say, from: t.from, ..Turn::default() }).collect();
    Scenario { name: all.name, turns }
}

/// T3 Code with a second account of the same agent, added after two turns on the first. The turns on it touch no file the
/// first one wrote, which the agent there hasn't read.
pub fn account() -> Scenario {
    let mut turns = basic().turns;
    turns.truncate(2);
    turns[1].wait = 0;
    turns.extend([
        Turn {
            prompt: "this is my work account, write a short todo list in todo.md",
            acts: vec![Act::Write { path: "todo.md", content: "- read the docs\n- try the lab\n" }],
            say: "Wrote todo.md.",
            account: true,
            ..Turn::default()
        },
        Turn {
            prompt: "swap the second item for two new ones",
            acts: vec![Act::Edit { path: "todo.md", old: "- try the lab", new: "- try the lab again\n- ship it" }],
            say: "Swapped it.",
            ..Turn::default()
        },
        Turn {
            prompt: "commit all of that please",
            acts: vec![Act::Shell { cmd: "git add -A" }, Act::Shell { cmd: "git commit -m \"add todo\"" }],
            say: "Committed.",
            restart: true,
            ..Turn::default()
        },
    ]);
    Scenario { name: "account", turns }
}

/// What the second account did before T3 Code knew it, in a project of its own.
pub fn before_account() -> Scenario {
    Scenario {
        name: "before the account",
        turns: vec![
            Turn { prompt: "this is an old question from before", say: "And an old answer.", ..Turn::default() },
            Turn { prompt: "and one more old question", say: "One more old answer.", ..Turn::default() },
        ],
    }
}

/// A screenshot sent without a word, then one with a question, between prompts that are only typed.
pub fn image() -> Scenario {
    Scenario {
        name: "image",
        turns: vec![
            Turn {
                prompt: "please write a small hello program in python",
                acts: vec![Act::Write { path: "hello.py", content: HELLO }],
                say: "Done. I wrote hello.py, a small program that greets the world when you run it.",
                ..Turn::default()
            },
            Turn {
                image: true,
                say: "The picture is a plain red square with nothing else in it, no text and no border. If it is meant to be an icon it will look fine at any size, since there is nothing in it that could blur.",
                ..Turn::default()
            },
            Turn { prompt: "is this one any different from the first?", image: true, say: "No, it is the same red square.", ..Turn::default() },
            // kairosd writes down what it saw once a minute, and the restart after this turn drops the minute before it.
            Turn {
                prompt: "put that red in a module called colors please",
                acts: vec![Act::Write { path: "colors.py", content: "RED = \"#d02020\"\n" }],
                say: "Wrote colors.py.",
                wait: 65,
                ..Turn::default()
            },
            Turn {
                prompt: "commit all of that please",
                acts: vec![Act::Shell { cmd: "git add -A" }, Act::Shell { cmd: "git commit -m \"add colors\"" }],
                say: "Committed.",
                restart: true,
                ..Turn::default()
            },
        ],
    }
}

/// A session forked after three turns. The fork starts with copies of them, which are not new prompts.
pub fn fork() -> Scenario {
    let mut turns = basic().turns;
    turns.truncate(3);
    turns[1].wait = 0;
    turns.extend([
        Turn {
            prompt: "in this fork, try a module called other instead",
            acts: vec![Act::Write { path: "other.py", content: "OTHER = [\"kairos\"]\n" }],
            say: "The fork has other.py.",
            fork: true,
            ..Turn::default()
        },
        Turn {
            prompt: "commit that please",
            acts: vec![Act::Shell { cmd: "git add -A" }, Act::Shell { cmd: "git commit -m \"add other\"" }],
            say: "Committed.",
            restart: true,
            ..Turn::default()
        },
        Turn {
            prompt: "add one last module in the fork",
            acts: vec![Act::Write { path: "last.py", content: "LAST = \"fork\"\n" }],
            say: "Added last.py.",
            reopen: true,
            ..Turn::default()
        },
    ]);
    Scenario { name: "fork", turns }
}

/// First session edits a file and stalls so Codex is hard-killed mid-turn; second session starts fresh in the same project.
pub fn killed() -> Scenario {
    Scenario {
        name: "killed",
        turns: vec![
            Turn {
                prompt: "please write a small hello program in python",
                acts: vec![Act::Write { path: "hello.py", content: HELLO }],
                say: "Wrote hello.py.",
                interrupt: true,
                ..Turn::default()
            },
            Turn {
                prompt: "now write a small helper module called after",
                acts: vec![Act::Write { path: "after.py", content: "AFTER = 1\n" }],
                say: "Wrote after.py.",
                ..Turn::default()
            },
        ],
    }
}

/// First turn runs in T3 Code; second resumes the same Codex session id from a terminal.
pub fn t3_resume() -> Scenario {
    Scenario {
        name: "t3-resume",
        turns: vec![
            Turn {
                prompt: "please write a small hello program in python",
                acts: vec![Act::Write { path: "hello.py", content: HELLO }],
                say: "Done. I wrote hello.py.",
                ..Turn::default()
            },
            Turn {
                prompt: "now write a small helper module called after",
                acts: vec![Act::Write { path: "after.py", content: "AFTER = 1\n" }],
                say: "Wrote after.py.",
                ..Turn::default()
            },
        ],
    }
}
