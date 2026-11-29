use super::*;
use crate::mail::types::*;
use crate::mail::{Filter, Message, OWNER, Send, Thread};

/// Whose mail a caller handles. In a terminal, that terminal's agent, and only
/// while one reports status there; outside every terminal (a person's shell,
/// a script, the app), the owner. A terminal is never the owner.
fn mailbox_of(core: &Core, caller: Option<&str>) -> Result<String, RpcError> {
    let Some(caller) = caller.filter(|c| !c.starts_with("ppid:")) else { return Ok(OWNER.into()) };
    if caller.contains('/') {
        return Err(RpcError::invalid_params("mail stays on one machine: send from a terminal here"));
    }
    let st = core.lock();
    match crate::terminals::parse_id(caller).and_then(|id| st.reg.terminals.get(&id)) {
        Some(t) if t.status.is_some() && !crate::mail::shell_in_front(t) => Ok(t.address.clone()),
        Some(t) => Err(RpcError::new(
            "not_an_agent",
            format!("{} has no agent reporting status now, so it has no mailbox", t.address),
            format!(
                "mail is for agents and the owner; to act as the owner, run it outside {} terminals \
                 (env -u HC_TERMINAL_ID {} mail ...)",
                crate::mail::CLI,
                crate::mail::CLI
            ),
        )),
        None => Err(RpcError::new("not_found", format!("no terminal {caller:?} here"), "")),
    }
}

/// A live terminal here, or the owner: an address fixed now, never looked up again.
fn recipient(core: &Core, to: &str) -> Result<String, RpcError> {
    if to == OWNER {
        return Ok(OWNER.into());
    }
    let local = crate::addr::local(to, &core.info.id, &core.info.name)?;
    let st = core.lock();
    let t = &st.reg.terminals[&st.reg.resolve(local)?];
    if !t.is_live() {
        return Err(RpcError::new(
            "finished",
            format!("{} has finished", t.address),
            format!("nothing was sent; see {} read {}", crate::mail::CLI, t.address),
        ));
    }
    Ok(t.address.clone())
}

/// A mailbox to list: the owner's, a terminal's (removed ones too, by address).
fn mailbox(core: &Core, name: &str) -> Result<String, RpcError> {
    if name == OWNER || crate::terminals::id_shaped(name) {
        return Ok(name.into());
    }
    let st = core.lock();
    let id = st.reg.resolve(crate::addr::local(name, &core.info.id, &core.info.name)?)?;
    Ok(crate::terminals::address(id))
}

pub(super) async fn mail_send(core: Ctx<'_>, p: MailSendParams) -> Result<Message, RpcError> {
    let from = mailbox_of(core, p.caller.as_deref())?;
    let to = recipient(core, &p.to)?;
    let send = Send {
        from: &from,
        to: &to,
        text: &p.text,
        within: p.within.as_deref(),
        labels: labels(&p.labels),
        new: p.new,
    };
    core.mail.change(core, |book| book.send(send, now_ms()))
}

pub(super) async fn mail_reply(core: Ctx<'_>, p: MailReplyParams) -> Result<MailReplyResult, RpcError> {
    let caller = mailbox_of(core, p.caller.as_deref())?;
    core.mail.change(core, |book| {
        let (message, duplicate, change) = book.reply(&caller, p.id.as_deref(), &p.text, p.again, now_ms())?;
        Ok((MailReplyResult { duplicate, message }, change))
    })
}

pub(super) async fn mail_ack(core: Ctx<'_>, p: MailAckParams) -> Result<MailMessagesResult, RpcError> {
    let caller = mailbox_of(core, p.caller.as_deref())?;
    let messages = core.mail.change(core, |book| book.ack(&caller, &p.ids, now_ms()))?;
    Ok(MailMessagesResult { messages })
}

pub(super) async fn mail_list(core: Ctx<'_>, p: MailListParams) -> Result<MailListResult, RpcError> {
    let mailbox = match (&p.mailbox, p.all || p.id.is_some() || p.thread.is_some()) {
        (Some(name), _) => Some(mailbox(core, name)?),
        (None, true) => None,
        (None, false) => Some(mailbox_of(core, p.caller.as_deref())?),
    };
    let filter = Filter { id: p.id, mailbox, thread: p.thread, labels: labels(&p.labels), states: p.state };
    let (messages, threads) = core.mail.read(|book| book.list(&filter));
    Ok(MailListResult { messages, threads })
}

pub(super) async fn mail_label(core: Ctx<'_>, p: MailLabelParams) -> Result<Thread, RpcError> {
    core.mail.change(core, |book| book.label(&p.thread, &labels(&p.labels)))
}
