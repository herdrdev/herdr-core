//! Mail between agents and the owner. A message's route is fixed when it is
//! sent: it goes to `to`, in `thread`, and an answer goes to its sender in the
//! same thread. Nothing is re-routed later: a recipient that is gone bounces,
//! and its sender hears so. This file decides; `live.rs` does the IO and the
//! typing, `store.rs` keeps the journal.
//!
//! Design informed by Orca's orchestration mail (MIT); no code was copied.

use crate::rpc::RpcError;
use crate::terminals::Terminal;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

pub mod live;
mod store;
#[cfg(test)]
mod tests;
pub mod types;

/// The command agents type to answer, as the binary is called today: the one
/// place to change when the CLI is renamed.
pub const CLI: &str = "hc";
/// The person's mailbox: read with `mail ls --mailbox owner`, answered with `mail reply`.
pub const OWNER: &str = "owner";
/// Notices from the core itself (a bounce): they take no answer.
pub const NOTICE: &str = "mail";
/// Longer text goes in a file; send its path.
pub const MAX_TEXT: usize = 16 * 1024;

#[derive(Serialize, Deserialize, JsonSchema, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Kept, not yet typed into its recipient.
    Queued,
    /// Being typed now (after a crash: typed or not, it goes again).
    Delivering,
    /// Typed into its recipient's input (the owner's: in their mailbox).
    Delivered,
    /// Its recipient acknowledged it: no answer needed.
    Read,
    /// Its recipient answered it.
    Answered,
    /// Its recipient is gone; it went nowhere else.
    Bounced,
}

impl Stage {
    /// Still waiting for its recipient.
    pub fn open(self) -> bool {
        matches!(self, Stage::Queued | Stage::Delivering | Stage::Delivered)
    }

    pub fn name(self) -> &'static str {
        match self {
            Stage::Queued => "queued",
            Stage::Delivering => "delivering",
            Stage::Delivered => "delivered",
            Stage::Read => "read",
            Stage::Answered => "answered",
            Stage::Bounced => "bounced",
        }
    }
}

/// The agent a message was typed into: the terminal's program (its root) and
/// the foreground process that reported status. Either changing means it may
/// never have read it: the root restarted, or an agent under a shell ended and
/// another began (`while :; do claude; done` too, where the shell never comes
/// back in front, and where, without job control, it never leaves the group).
#[derive(Serialize, Deserialize, JsonSchema, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Program {
    pub pid: u32,
    pub started_ms: u64,
    /// The foreground process group that reported its status last (0 where
    /// the OS has no job control to say).
    pub front: i32,
    /// The process in that group that reads the terminal: the group's leader,
    /// or the agent a wrapper without job control runs in its own group (0
    /// where unknown).
    #[serde(default)]
    pub agent: i32,
    /// When that process started, on the OS's own clock (0 where unknown): a
    /// pid used again by another process is another agent.
    #[serde(default)]
    pub agent_started: u64,
}

/// The same process: the same pid, started at the same time where both times are known.
pub fn same_process((pid, started): (i32, u64), (other, other_started): (i32, u64)) -> bool {
    pid == other && (started == 0 || other_started == 0 || started == other_started)
}

impl Program {
    /// Another agent than the one `into` names. Which process reported status
    /// counts only once it is known: none in front (its shell back, a wrapper's
    /// pause) is not yet another agent.
    pub fn replaced(self, into: Option<Program>) -> bool {
        let Some(into) = into else { return true };
        let (now, then) = ((self.agent, self.agent_started), (into.agent, into.agent_started));
        (self.pid, self.started_ms) != (into.pid, into.started_ms)
            || (self.front != 0 && self.front != into.front)
            || (self.agent != 0 && into.agent != 0 && !same_process(now, then))
    }
}

#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq)]
pub struct Message {
    /// `m42`: this message, forever on this core.
    pub id: String,
    /// `th7`: the conversation it belongs to.
    pub thread: String,
    /// A terminal address, `owner`, or `mail` (a notice from the core).
    pub from: String,
    /// A terminal address or `owner`.
    pub to: String,
    pub text: String,
    /// The message this one answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    /// queued, delivering, delivered, read, answered or bounced.
    pub state: Stage,
    /// Times it was typed into its recipient; more than one means again after a restart.
    pub attempts: u32,
    pub created_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_ms: Option<u64>,
    /// Its answer (the latest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// Why it is still waiting, or why it bounced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// The program it was last typed into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub into: Option<Program>,
    /// The messages its recipient passed it on in (`send --in`), each time: read,
    /// its answer still owed until it is answered (or acked).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passed_on: Vec<String>,
}

#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq)]
pub struct Thread {
    /// `th7`.
    pub id: String,
    /// Free-form `key=value`, never interpreted (`card=12`).
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    pub created_ms: u64,
}

/// Records to write, then apply: nothing changes unless the journal took it.
#[derive(Default, Clone, Debug)]
pub struct Change {
    pub messages: Vec<Message>,
    pub threads: Vec<Thread>,
}

impl Change {
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty() && self.threads.is_empty()
    }
}

/// A terminal as delivery needs it.
pub struct Seen {
    pub id: u32,
    pub address: String,
    pub live: bool,
    /// Its program now (none while lost or starting).
    pub program: Option<Program>,
    /// Why nothing may be typed now, if so.
    pub not_ready: Option<&'static str>,
}

/// Who reported status last, seen right after: its foreground process group
/// and the agent in it (`foreground::agent`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    pub front: i32,
    pub agent: i32,
    /// When the agent started (`foreground::started`); 0 if unknown.
    #[serde(default)]
    pub started: u64,
}

impl Seen {
    pub fn of(t: &Terminal, owner: Option<Owner>) -> Seen {
        let tracks = crate::platform::foreground_tracks_jobs();
        let owner = owner.filter(|_| tracks);
        let program = match (t.pid, t.program_started_ms) {
            (Some(pid), Some(started_ms)) => {
                let Owner { front, agent, started } = owner.unwrap_or(Owner { front: 0, agent: 0, started: 0 });
                Some(Program { pid, started_ms, front, agent, agent_started: started })
            }
            _ => None,
        };
        let front = t.foreground.as_ref().map(|f| f.pid);
        // Only the agent that reports status gets typed into: a shell would run the
        // text, and a program in its place (a wrapper's `sleep`) would pass it on.
        let not_ready = match &t.status {
            _ if program.is_none() => Some("its program is not running"),
            None if !t.reported => Some("waiting for an agent that reports status"),
            _ if shell_in_front(t) => Some("a shell is in front: its agent left"),
            None => Some("waiting for an agent that reports status"),
            Some(s) if s.state == "blocked" => Some("it is blocked (a person must answer it first)"),
            Some(_) if tracks && owner.is_none() => Some("waiting to see which program reports status"),
            Some(_) if tracks && front.is_some() && front != owner.map(|o| o.front) => {
                Some("its agent is not in front")
            }
            // A wrapper without job control: its group is in front, its agent is gone (its pause),
            // or not looked at yet since this core started.
            Some(_)
                if tracks
                    && owner.is_some_and(|o| {
                        o.agent != 0 && !same_process((o.agent, o.started), (t.agent, t.agent_started))
                    }) =>
            {
                Some("its agent is not in front")
            }
            Some(_) => None,
        };
        Seen { id: t.id(), address: t.address.clone(), live: t.is_live(), program, not_ready }
    }
}

/// The terminal's own shell is in front (where job control says so): no agent
/// would read what is typed, whatever status it last had.
pub fn shell_in_front(t: &Terminal) -> bool {
    crate::platform::foreground_tracks_jobs()
        && t.foreground.as_ref().is_some_and(|f| Some(f.pid as u32) == t.pid && crate::foreground::shell_root(f))
}

/// What a delivery round changes, and what to type.
#[derive(Default)]
pub struct Plan {
    pub change: Change,
    /// (terminal, message as marked delivering, the program it goes into).
    pub to_type: Vec<(u32, Message, Program)>,
}

pub struct Send<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub text: &'a str,
    /// A message or thread id to join; else a new thread.
    pub within: Option<&'a str>,
    pub labels: BTreeMap<String, String>,
    /// A new conversation although the owner waits for an answer.
    pub new: bool,
}

#[derive(Default)]
pub struct Filter {
    pub id: Option<String>,
    pub mailbox: Option<String>,
    pub thread: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub states: Vec<String>,
}

#[derive(Default)]
pub struct Book {
    messages: BTreeMap<u32, Message>,
    threads: BTreeMap<u32, Thread>,
    /// Ids handed out by a write that failed: it may still be on disk, so never again.
    used: (u32, u32),
}

fn number(id: &str, prefix: &str) -> Option<u32> {
    id.strip_prefix(prefix)?.parse().ok()
}

/// Shaped like a message id (`m42`).
pub fn message_id(word: &str) -> bool {
    number(word, "m").is_some()
}

fn not_found(what: String) -> RpcError {
    RpcError::new("not_found", what, format!("see `{CLI} mail ls`"))
}

impl Book {
    pub fn message(&self, id: &str) -> Option<&Message> {
        self.messages.get(&number(id, "m")?)
    }

    pub fn thread(&self, id: &str) -> Option<&Thread> {
        self.threads.get(&number(id, "th")?)
    }

    /// Applies records the journal has taken (or replays them at start).
    pub fn apply(&mut self, change: Change) {
        for m in change.messages {
            if let Some(n) = number(&m.id, "m") {
                self.messages.insert(n, m);
            }
        }
        for t in change.threads {
            if let Some(n) = number(&t.id, "th") {
                self.threads.insert(n, t);
            }
        }
    }

    /// A write with these records failed: their ids stay used.
    pub fn burn(&mut self, change: &Change) {
        let top = |ids: &mut dyn Iterator<Item = u32>| ids.max().unwrap_or(0);
        self.used.0 = self.used.0.max(top(&mut change.messages.iter().filter_map(|m| number(&m.id, "m"))));
        self.used.1 = self.used.1.max(top(&mut change.threads.iter().filter_map(|t| number(&t.id, "th"))));
    }

    fn next_message(&self, change: &Change) -> u32 {
        let taken = change.messages.iter().filter_map(|m| number(&m.id, "m"));
        self.messages.keys().copied().chain(taken).max().unwrap_or(0).max(self.used.0) + 1
    }

    fn new_message(&self, change: &Change, from: &str, to: &str, thread: &str, text: &str, now: u64) -> Message {
        let to_owner = to == OWNER;
        Message {
            id: format!("m{}", self.next_message(change)),
            thread: thread.into(),
            from: from.into(),
            to: to.into(),
            text: text.into(),
            in_reply_to: None,
            // The owner's mailbox is read where it is kept: there it has arrived.
            state: if to_owner { Stage::Delivered } else { Stage::Queued },
            attempts: 0,
            created_ms: now,
            delivered_ms: to_owner.then_some(now),
            read_ms: None,
            answer: None,
            why: None,
            into: None,
            passed_on: Vec::new(),
        }
    }

    /// Messages `mailbox` has before it and has neither answered nor acked,
    /// notices aside: typed into it, or passed on (read, still owed). Mail not
    /// yet typed into it is not owed anything, and the answer to a message it
    /// passed one on in is help for that one, not a question to it.
    pub fn open_for(&self, mailbox: &str) -> Vec<&Message> {
        let mine = |m: &&Message| m.to == mailbox && m.from != NOTICE;
        let help: HashSet<&str> =
            self.messages.values().filter(mine).flat_map(|m| m.passed_on.iter().map(String::as_str)).collect();
        let owed = |m: &&Message| match m.state {
            Stage::Delivered => !m.in_reply_to.as_deref().is_some_and(|r| help.contains(r)),
            Stage::Read => !m.passed_on.is_empty(),
            _ => false,
        };
        self.messages.values().filter(mine).filter(owed).collect()
    }

    pub fn send(&self, s: Send, now: u64) -> Result<(Message, Change), RpcError> {
        if s.from == s.to {
            return Err(RpcError::invalid_params("mail to yourself goes nowhere"));
        }
        let text = clean(s.text)?;
        let joined = match s.within {
            Some(id) => Some(self.thread_of(id)?),
            None => None,
        };
        if s.to == OWNER && s.from != OWNER && !s.new {
            let owed = self.open_for(s.from).into_iter().filter(|m| m.from == OWNER).collect::<Vec<_>>();
            if !owed.is_empty() && !owed.iter().any(|m| Some(&m.thread) == joined.as_ref().map(|t| &t.id)) {
                let ids: Vec<&str> = owed.iter().map(|m| m.id.as_str()).collect();
                return Err(RpcError::new(
                    "unanswered",
                    format!("the owner is waiting for your answer to {}", ids.join(", ")),
                    format!(
                        "answer in its conversation: {CLI} mail reply {} \"...\" (or --new for a new conversation)",
                        ids[0]
                    ),
                ));
            }
        }
        let mut change = Change::default();
        let mut thread = match joined {
            Some(t) => t,
            None => {
                let n = self.threads.keys().next_back().copied().unwrap_or(0).max(self.used.1) + 1;
                Thread { id: format!("th{n}"), labels: BTreeMap::new(), created_ms: now }
            }
        };
        let fresh = self.thread(&thread.id).is_none();
        if fresh || !s.labels.is_empty() {
            set_labels(&mut thread.labels, &s.labels);
            change.threads.push(thread.clone());
        }
        let message = self.new_message(&change, s.from, s.to, &thread.id, &text, now);
        change.messages.push(message.clone());
        // Passing your own message on inside its conversation reads it: the answer is still owed.
        if let Some(mut passed) = s.within.and_then(|id| self.message(id)).filter(|m| m.to == s.from).cloned()
            && (passed.state.open() || passed.state == Stage::Read && !passed.passed_on.is_empty())
        {
            passed.state = Stage::Read;
            passed.read_ms.get_or_insert(now);
            passed.why = None;
            passed.passed_on.push(message.id.clone());
            change.messages.push(passed);
        }
        Ok((message, change))
    }

    fn thread_of(&self, id: &str) -> Result<Thread, RpcError> {
        let thread = match self.message(id) {
            Some(m) => self.thread(&m.thread),
            None => self.thread(id),
        };
        thread.cloned().ok_or_else(|| not_found(format!("no message or thread {id:?}")))
    }

    /// The answer to `id` (else the one message `caller` owes an answer): to its
    /// sender, in its thread. A second answer returns the first unless `again`.
    pub fn reply(
        &self,
        caller: &str,
        id: Option<&str>,
        text: &str,
        again: bool,
        now: u64,
    ) -> Result<(Message, bool, Change), RpcError> {
        let text = &clean(text)?;
        if id.is_none() && number(text.trim(), "m").is_some() {
            return Err(RpcError::invalid_params(format!(
                "{text:?} looks like a message id, not an answer: {CLI} mail reply {} \"<answer>\"",
                text.trim()
            )));
        }
        let asked = match id {
            Some(id) => self.message(id).ok_or_else(|| not_found(format!("no message {id:?}")))?,
            None => match self.open_for(caller).as_slice() {
                [one] => *one,
                [] => return Err(not_found("you have no message waiting for an answer".into())),
                many => {
                    let ids: Vec<&str> = many.iter().map(|m| m.id.as_str()).collect();
                    return Err(RpcError::new(
                        "ambiguous",
                        format!("several messages wait for your answer: {}", ids.join(", ")),
                        format!("name the one you answer: {CLI} mail reply {} \"...\"", ids[0]),
                    ));
                }
            },
        };
        if asked.to != caller {
            return Err(RpcError::new(
                "not_yours",
                format!("{} is addressed to {}, not you", asked.id, asked.to),
                "answer the messages sent to you",
            ));
        }
        if asked.from == NOTICE {
            return Err(RpcError::invalid_params(format!(
                "{} is a notice from the core: nothing to answer ({CLI} mail ack {})",
                asked.id, asked.id
            )));
        }
        if let Some(answer) = asked.answer.as_deref().and_then(|a| self.message(a)).filter(|_| !again) {
            return Ok((answer.clone(), true, Change::default()));
        }
        let mut change = Change::default();
        let mut answer = self.new_message(&change, caller, &asked.from, &asked.thread, text, now);
        answer.in_reply_to = Some(asked.id.clone());
        let mut asked = asked.clone();
        asked.state = Stage::Answered;
        asked.read_ms.get_or_insert(now);
        asked.answer = Some(answer.id.clone());
        asked.why = None;
        change.messages.push(answer.clone());
        change.messages.push(asked);
        Ok((answer, false, change))
    }

    /// Read without an answer. Already read or answered stays as it is.
    pub fn ack(&self, caller: &str, ids: &[String], now: u64) -> Result<(Vec<Message>, Change), RpcError> {
        let mut change = Change::default();
        let mut out = Vec::new();
        for id in ids {
            let m = self.message(id).ok_or_else(|| not_found(format!("no message {id:?}")))?;
            if m.to != caller {
                return Err(RpcError::new(
                    "not_yours",
                    format!("{} is addressed to {}, not you", m.id, m.to),
                    "acknowledge the messages sent to you",
                ));
            }
            let mut m = m.clone();
            // Acked: nothing owed, a message passed on too.
            if m.state.open() || !m.passed_on.is_empty() && m.state == Stage::Read {
                m.state = Stage::Read;
                m.read_ms.get_or_insert(now);
                m.why = None;
                m.passed_on.clear();
                change.messages.push(m.clone());
            }
            out.push(m);
        }
        Ok((out, change))
    }

    pub fn label(&self, id: &str, labels: &BTreeMap<String, String>) -> Result<(Thread, Change), RpcError> {
        let mut thread = self.thread(id).cloned().ok_or_else(|| not_found(format!("no thread {id:?}")))?;
        set_labels(&mut thread.labels, labels);
        Ok((thread.clone(), Change { threads: vec![thread], ..Default::default() }))
    }

    pub fn list(&self, f: &Filter) -> (Vec<Message>, Vec<Thread>) {
        let messages: Vec<Message> = self
            .messages
            .values()
            .filter(|m| f.id.as_ref().is_none_or(|id| &m.id == id))
            .filter(|m| f.mailbox.as_ref().is_none_or(|b| &m.to == b || &m.from == b))
            .filter(|m| f.thread.as_ref().is_none_or(|t| &m.thread == t))
            .filter(|m| f.states.is_empty() || f.states.iter().any(|s| s == m.state.name()))
            .filter(|m| {
                let labels = self.thread(&m.thread).map(|t| &t.labels);
                f.labels.iter().all(|(k, v)| labels.and_then(|l| l.get(k)) == Some(v))
            })
            .cloned()
            .collect();
        let ids: HashSet<&str> = messages.iter().map(|m| m.thread.as_str()).collect();
        let threads = self.threads.values().filter(|t| ids.contains(t.id.as_str())).cloned().collect();
        (messages, threads)
    }

    /// One delivery round: bounce mail for terminals that are gone, take back
    /// mail typed into a program that has since restarted, and pick the next
    /// message for each terminal ready for one and not being typed into.
    pub fn plan(&self, terminals: &[Seen], typing: &HashSet<u32>, now: u64) -> Plan {
        let by_address: BTreeMap<&str, &Seen> = terminals.iter().map(|t| (t.address.as_str(), t)).collect();
        let mut plan = Plan::default();
        let mut picked = HashSet::new();
        for m in self.messages.values().filter(|m| m.state.open() && m.to != OWNER) {
            let mut m = m.clone();
            let Some(t) = by_address.get(m.to.as_str()).filter(|t| t.live) else {
                let why = match by_address.get(m.to.as_str()) {
                    Some(_) => format!("{} has finished", m.to),
                    None => format!("{} was removed", m.to),
                };
                if m.from != NOTICE {
                    let text = format!("{} to {} bounced: {why}. It went nowhere else.", m.id, m.to);
                    let mut notice = self.new_message(&plan.change, NOTICE, &m.from, &m.thread, &text, now);
                    notice.in_reply_to = Some(m.id.clone());
                    plan.change.messages.push(notice);
                }
                m.state = Stage::Bounced;
                m.why = Some(why);
                plan.change.messages.push(m);
                continue;
            };
            if m.state == Stage::Delivered {
                if t.program.is_some_and(|now| now.replaced(m.into)) {
                    m.state = Stage::Queued;
                    m.why = Some("its program restarted before reading it".into());
                    plan.change.messages.push(m);
                }
                continue;
            }
            if typing.contains(&t.id) || !picked.insert(t.id) {
                continue;
            }
            match (t.not_ready, t.program) {
                (None, Some(program)) => {
                    m.state = Stage::Delivering;
                    m.attempts += 1;
                    m.why = None;
                    plan.change.messages.push(m.clone());
                    plan.to_type.push((t.id, m, program));
                }
                (why, _) => {
                    let why = why.unwrap_or("its program is not running");
                    if m.why.as_deref() != Some(why) {
                        m.why = Some(why.into());
                        plan.change.messages.push(m);
                    }
                }
            }
        }
        plan
    }

    /// It was typed into `into`. An answer that already came stays.
    pub fn typed(&self, id: &str, into: Program, now: u64) -> Change {
        let Some(mut m) = self.message(id).cloned() else { return Change::default() };
        if m.state == Stage::Delivering {
            m.state = Stage::Delivered;
        }
        m.delivered_ms.get_or_insert(now);
        m.into = Some(into);
        Change { messages: vec![m], ..Default::default() }
    }

    /// Nothing was typed: back in the queue, the attempt not counted.
    pub fn untyped(&self, id: &str, why: &str) -> Change {
        let Some(mut m) = self.message(id).cloned().filter(|m| m.state == Stage::Delivering) else {
            return Change::default();
        };
        m.state = Stage::Queued;
        m.attempts = m.attempts.saturating_sub(1);
        m.why = Some(why.into());
        Change { messages: vec![m], ..Default::default() }
    }
}

/// The text without control characters (they would drive the recipient's
/// terminal): newlines and tabs stay. Empty or too long is refused.
fn clean(text: &str) -> Result<String, RpcError> {
    let text: String = text.chars().filter(|&c| c == '\n' || c == '\t' || !c.is_control()).collect();
    match text.len() {
        0 => Err(RpcError::invalid_params("the message is empty")),
        n if n > MAX_TEXT => Err(RpcError::invalid_params(format!(
            "the message is {n} bytes, at most {MAX_TEXT}: write it to a file and send its path"
        ))),
        _ => Ok(text),
    }
}

fn set_labels(labels: &mut BTreeMap<String, String>, set: &BTreeMap<String, String>) {
    for (k, v) in set {
        if v.is_empty() {
            labels.remove(k);
        } else {
            labels.insert(k.clone(), v.clone());
        }
    }
}

/// The message as its recipient's input: who it is from, how to answer.
pub fn envelope(m: &Message, from: &str) -> String {
    let again = if m.attempts > 1 { format!(" again=\"{}\"", m.attempts) } else { String::new() };
    let re = m.in_reply_to.as_ref().map(|r| format!(" re=\"{r}\"")).unwrap_or_default();
    let how = if m.from == NOTICE {
        format!("ack=\"{CLI} mail ack {}\"", m.id)
    } else {
        format!("reply=\"{CLI} mail reply {id}\" forward=\"{CLI} mail send AGENT TEXT --in {id}\"", id = m.id)
    };
    // The text can't open or close a tag of ours, so it can't pose as another message.
    let text =
        m.text.replace(&format!("<{CLI}"), &format!("&lt;{CLI}")).replace(&format!("</{CLI}"), &format!("&lt;/{CLI}"));
    format!("<{CLI} mail=\"{}\" from=\"{from}\" thread=\"{}\"{re}{again} {how}>{text}</{CLI}>", m.id, m.thread)
}
