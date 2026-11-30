//! Mail's IO: the book behind its own lock (never held with the core's), the
//! journal under it, events, and the delivery loop that types mail into
//! agents' terminals with the same paste + Enter as `send`.
use super::store::Journal;
use super::{Book, Change, Message, NOTICE, Owner, Program, Seen, envelope};
use crate::rpc::RpcError;
use crate::runtime::{Core, now_ms};
use crate::terminals::Terminal;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub struct Mail {
    book: Mutex<(Book, Journal)>,
    /// Terminals mail is being typed into right now: one message at a time each.
    typing: Mutex<HashSet<u32>>,
    /// Each terminal's foreground process group and agent, asked right after
    /// its last status report: the agent that mail goes to (where job control says).
    owners: Mutex<HashMap<u32, Owner>>,
    /// The core is stopping: nothing new is typed, and typing that has not begun gives up.
    stopping: Arc<AtomicBool>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Mail {
    pub fn open(state: &Path) -> io::Result<Mail> {
        let (journal, change) = Journal::open(&state.join("mail.jsonl"))?;
        let mut book = Book::default();
        book.apply(change);
        Ok(Mail {
            book: Mutex::new((book, journal)),
            typing: Mutex::default(),
            owners: Mutex::default(),
            stopping: Arc::default(),
        })
    }

    /// Before the core stops or hands over: no more deliveries, and a message
    /// being typed is finished (its Enter too) and recorded, or, if nothing of
    /// it was typed yet, put back. The next core then neither types it twice nor
    /// calls it `again`: only a crash leaves a message half typed.
    pub async fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !lock(&self.typing).is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Decide against the book, write what changed, then apply it and tell
    /// subscribers, all under the book's lock so events keep the journal's order.
    /// (The core's lock is taken inside the book's, never the other way round.)
    pub fn change<T>(
        &self,
        core: &Core,
        decide: impl FnOnce(&Book) -> Result<(T, Change), RpcError>,
    ) -> Result<T, RpcError> {
        let mut guard = lock(&self.book);
        let (book, journal) = &mut *guard;
        let (out, change) = decide(book)?;
        if change.is_empty() {
            return Ok(out);
        }
        if let Err(e) = journal.append(&change) {
            book.burn(&change);
            return Err(RpcError::internal(format!("cannot save mail: {e}")));
        }
        let mut st = core.lock();
        for m in &change.messages {
            let data = json!({"id": m.id, "thread": m.thread, "from": m.from, "to": m.to, "state": m.state});
            core.mail_event(&mut st, data);
        }
        drop(st);
        book.apply(change);
        drop(guard);
        core.changed.notify_waiters();
        Ok(out)
    }

    pub fn read<T>(&self, f: impl FnOnce(&Book) -> T) -> T {
        f(&lock(&self.book).0)
    }
}

/// Delivers for as long as the core runs: after every fact change, and each
/// second in case none comes. Status reports name the agent each time.
pub async fn deliver(core: Arc<Core>) {
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    {
        let mut st = core.lock();
        core.subscribe(&mut st, crate::events::Filter::default(), crate::events::Sink::Waiter(tx));
    }
    loop {
        let changed = core.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        round(&core);
        tokio::select! {
            Some(event) = events.recv() => noticed(&core, &event),
            _ = changed => {}
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
}

/// After a status report, which process is in front is the agent that made it;
/// a terminal that ended or went away has none.
fn noticed(core: &Arc<Core>, event: &Value) {
    let Some(id) = event["terminal"].as_str().and_then(crate::terminals::parse_id) else { return };
    match event["type"].as_str() {
        Some("status" | "created" | "restarted") => drop(tokio::spawn(ask_owner(core.clone(), id))),
        Some("lost" | "finished" | "removed") => drop(lock(&core.mail.owners).remove(&id)),
        _ => {}
    }
}

async fn ask_owner(core: Arc<Core>, id: u32) {
    if !crate::platform::foreground_tracks_jobs() {
        return;
    }
    let pgid = core.foreground(id).await;
    if pgid <= 0 {
        return; // no answer: what was known stays known
    }
    let (front, reader) = (crate::foreground::about(pgid), crate::foreground::agent(pgid));
    let owner = {
        let st = core.lock();
        let t = st.reg.terminals.get(&id);
        let agent = t.filter(|t| t.status.is_some());
        let shell = |f: &crate::foreground::Foreground| {
            agent.is_some_and(|t| Some(f.pid as u32) == t.pid) && crate::foreground::shell_root(f)
        };
        front.filter(|f| agent.is_some() && !shell(f)).map(|f| Owner { front: f.pid, agent: reader })
    };
    let mut owners = lock(&core.mail.owners);
    let was = match owner {
        Some(owner) => owners.insert(id, owner),
        None => owners.remove(&id),
    };
    drop(owners);
    if was != owner {
        core.changed.notify_waiters();
    }
}

fn round(core: &Arc<Core>) {
    if core.mail.stopping.load(Ordering::SeqCst) {
        return;
    }
    let seen: Vec<Seen> = {
        let st = core.lock();
        let mut owners = lock(&core.mail.owners);
        st.reg
            .terminals
            .values()
            .map(|t| {
                // Not seen report since this core started: whoever is in front, unless a shell.
                if t.status.is_some()
                    && !super::shell_in_front(t)
                    && let Some(f) = &t.foreground
                {
                    owners.entry(t.id()).or_insert(Owner { front: f.pid, agent: t.agent });
                }
                Seen::of(t, owners.get(&t.id()).copied())
            })
            .collect()
    };
    let typing = lock(&core.mail.typing).clone();
    let planned = core.mail.change(core, |book| {
        let plan = book.plan(&seen, &typing, now_ms());
        Ok((plan.to_type, plan.change))
    });
    let to_type = match planned {
        Ok(to_type) => to_type,
        Err(e) => {
            let _ = writeln!(io::stderr(), "core: mail delivery: {}", e.message);
            return;
        }
    };
    for (id, message, program) in to_type {
        lock(&core.mail.typing).insert(id);
        tokio::spawn(type_one(core.clone(), id, message, program));
    }
}

async fn type_one(core: Arc<Core>, id: u32, message: Message, program: Program) {
    let sender = {
        let st = core.lock();
        let t = crate::terminals::parse_id(&message.from).and_then(|f| st.reg.terminals.get(&f));
        t.map(|t| (crate::notes::who(t), t.address.clone()))
    };
    let from = sender.as_ref().map_or(message.from.clone(), |(who, _)| who.clone());
    let typing = async {
        if !in_front(&core, id, program).await {
            return Err(RpcError::new("unavailable", "its agent is not in front", ""));
        }
        // Asked again under the lock right before typing: still the agent it was planned for.
        core.send_checked(id, &envelope(&message, &from), &|t| same_agent(t, program)).await
    };
    // A stopping core cancels it while nothing is typed yet; once typing begins, it finishes.
    let sent = crate::server::SEND_CANCELLED.scope(core.mail.stopping.clone(), typing).await;
    if sent.is_ok() {
        crash_point();
    }
    let result = core.mail.change(&core, |book| {
        Ok((
            (),
            match &sent {
                Ok(_) => book.typed(&message.id, program, now_ms()),
                Err(e) => book.untyped(&message.id, &e.message),
            },
        ))
    });
    if let Err(e) = result {
        let _ = writeln!(io::stderr(), "core: mail {}: {}", message.id, e.message);
    }
    // As with send: a working agent's own wait ends, it has mail queued.
    if sent.as_ref().is_ok_and(|s| s.status.as_deref() == Some("working")) && message.from != NOTICE {
        core.lock().messages.insert(id, sender.map(|(_, address)| address));
    }
    lock(&core.mail.typing).remove(&id);
    core.changed.notify_waiters();
}

/// The agent planned for is in front now, asked of the terminal itself rather
/// than the last poll: it may have just ended, its shell or a wrapper's
/// `sleep` in its place.
async fn in_front(core: &Core, id: u32, program: Program) -> bool {
    if !crate::platform::foreground_tracks_jobs() || program.front == 0 {
        return true;
    }
    let front = core.foreground(id).await;
    front == program.front && (program.agent == 0 || crate::foreground::agent(front) == program.agent)
}

fn same_agent(t: &Terminal, planned: Program) -> Result<(), RpcError> {
    let owner = Owner { front: planned.front, agent: planned.agent };
    let now = Seen::of(t, Some(owner).filter(|o| o.front != 0));
    match (now.not_ready, now.program) {
        (None, Some(p)) if p == planned => Ok(()),
        (why, _) => Err(RpcError::new("unavailable", why.unwrap_or("its agent changed before typing"), "")),
    }
}

/// Debug builds (tests) only: the core dies right after typing, before it records the delivery.
fn crash_point() {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("HC_MAIL_CRASH_AFTER_TYPING")
        && std::fs::remove_file(&path).is_ok()
    {
        std::process::abort();
    }
}
