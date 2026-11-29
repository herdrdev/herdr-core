//! Mail's IO: the book behind its own lock (never held with the core's), the
//! journal under it, events, and the delivery loop that types mail into
//! agents' terminals with the same paste + Enter as `send`.
use super::store::Journal;
use super::{Book, Change, Message, NOTICE, Program, Seen, envelope};
use crate::rpc::RpcError;
use crate::runtime::{Core, now_ms};
use crate::terminals::Terminal;
use serde_json::json;
use std::collections::HashSet;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub struct Mail {
    book: Mutex<(Book, Journal)>,
    /// Terminals mail is being typed into right now: one message at a time each.
    typing: Mutex<HashSet<u32>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Mail {
    pub fn open(state: &Path) -> io::Result<Mail> {
        let (journal, change) = Journal::open(&state.join("mail.jsonl"))?;
        let mut book = Book::default();
        book.apply(change);
        Ok(Mail { book: Mutex::new((book, journal)), typing: Mutex::default() })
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
/// second in case none comes.
pub async fn deliver(core: Arc<Core>) {
    loop {
        let changed = core.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        round(&core);
        tokio::select! {
            _ = changed => {}
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
}

fn round(core: &Arc<Core>) {
    let seen: Vec<Seen> = core.lock().reg.terminals.values().map(Seen::of).collect();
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
    let sent = match shell_now(&core, id, program).await {
        true => Err(RpcError::new("unavailable", "a shell is in front: its agent left", "")),
        // Asked again under the lock right before typing: still the agent it was planned for.
        false => core.send_checked(id, &envelope(&message, &from), &|t| same_agent(t, program)).await,
    };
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

/// The terminal's shell is in front now, asked of the terminal itself rather
/// than the last poll: the agent planned for may have just ended.
async fn shell_now(core: &Core, id: u32, program: Program) -> bool {
    if !crate::platform::foreground_tracks_jobs() {
        return false;
    }
    let pgid = core.foreground(id).await;
    let front = (pgid > 0).then(|| crate::foreground::about(pgid)).flatten();
    front.is_some_and(|f| f.pid as u32 == program.pid && crate::foreground::shell_root(&f))
}

fn same_agent(t: &Terminal, planned: Program) -> Result<(), RpcError> {
    let now = Seen::of(t);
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
