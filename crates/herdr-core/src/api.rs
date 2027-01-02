//! The method table: every method's description, errors and handler. Its
//! params and results are in `api/types.rs`; `run` and the waits have their
//! own files.

use crate::holder_proto as proto;
use crate::rpc::{RpcError, methods};
use crate::runtime::{Core, now_ms};
use crate::terminals::{NewTerminal, Public, Terminal};
use crate::wait::{WaitResult, WaitSpec};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

pub const GENERATION: u32 = 1;
pub const FEATURES: &[&str] = &[
    "framed",
    "attach",
    "events",
    "status",
    "shell",
    "resize_notifications",
    "automatic_input",
    "size_control",
    "restart_environment",
    "put_chunks",
    crate::network::FEATURE,
    crate::stream::FEATURE,
];

pub const FINISHED_LINES: usize = 1000;
/// Terminal identity variables replaced by the core's defaults unless explicitly overridden.
pub const IDENTITY_VARS: &[&str] = &["TERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION", "COLORTERM"];

mod doc;
mod put;
mod run;
mod types;
use doc::*;
use put::*;
pub use put::{begin_read, forget_puts};
mod waiting;
use run::*;
pub(crate) use run::{child_env, not_stopping, tail, terminal_env, terminal_identity};
pub use types::*;
use waiting::*;

/// The API as an OpenRPC document.
pub fn openrpc() -> serde_json::Value {
    let (methods, defs) = discover();
    crate::rpc::openrpc(methods, defs, &version(), GENERATION)
}

/// One call: the core plus the connection it came on.
pub struct Call<'a> {
    pub core: &'a Arc<Core>,
    /// The framed connection, if any.
    pub conn: Option<&'a Arc<crate::wire::Conn>>,
    /// The authenticated network peer for this connection, if it came over a network line.
    pub(crate) peer: Option<&'a crate::network::Peer>,
    /// Where a plain connection receives its subscription.
    pub plain: Option<&'a std::sync::Mutex<Option<PlainSub>>>,
    /// Whether this caller is allowed to call `terminal.wait` (and therefore
    /// should retain `last_send` wait bookkeeping).
    pub can_wait: bool,
}

impl std::ops::Deref for Call<'_> {
    type Target = Arc<Core>;
    fn deref(&self) -> &Arc<Core> {
        self.core
    }
}

type Ctx<'a> = &'a Call<'a>;

methods! { Ctx<'_>;
    "hello" => hello, HelloParams => HelloResult,
        "Handshake: protocol generation, core identity, methods and features. `framed: true` switches the connection to framed mode.",
        errors ["unsupported_generation", "denied"];
    "server.status" => server_status, Empty => StatusResult,
        "This core's identity, version, pid, uptime, holder and terminal counts.",
        errors ["unavailable", "internal"];
    "server.stop" => server_stop, Empty => StopResult,
        "Stop the core and its programs. Kept terminals remain pending and get new shells when the core next starts.",
        errors [];
    "server.restart" => server_restart, RestartParams => StopResult,
        "Planned restart (e.g. after an update): screens are saved, programs keep running, the next core adopts them.",
        errors ["invalid_params"];
    "network.status" => network_status, Empty => NetworkStatusResult,
        "This core's network membership, relays, sync state, members, and local blocks.",
        errors ["denied", "internal"];
    "network.leave" => network_leave, NetworkLeaveParams => NetworkLeaveResult,
        "Leave the network. An admin removes itself from the herd if another admin remains, unless local_only is set. Local terminals keep running.",
        errors ["denied", "conflict", "unavailable", "internal"];
    "network.login.start" => network_login_start, NetworkLoginStartParams => NetworkLoginStartResult,
        "Start a hosted login and return the browser approval URL and code. Local only.",
        errors ["denied", "invalid_params", "config", "conflict", "unavailable", "cancelled"];
    "network.login.wait" => network_login_wait, Empty => NetworkLoginWaitResult,
        "Wait for hosted login approval and enroll this device. Local only.",
        errors ["denied", "not_found", "conflict", "unavailable", "cancelled", "internal"];
    "network.login.cancel" => network_login_cancel, Empty => NetworkLoginCancelResult,
        "Cancel this core's pending hosted login. Local only.",
        errors ["denied"];
    "network.invite.create" => network_invite_create, NetworkInviteCreateParams => NetworkInviteResult,
        "Create a 10-minute single-use invitation for another device to join this network.",
        errors ["denied", "invalid_params", "conflict", "unavailable", "internal"];
    "network.invite.list" => network_invite_list, Empty => NetworkInviteListResult,
        "List active pending invitations held by this admin core.",
        errors ["denied", "unavailable"];
    "network.invite.cancel" => network_invite_cancel, NetworkInviteCancelParams => NetworkInviteCancelResult,
        "Cancel one pending invitation by id prefix, or all pending invitations.",
        errors ["denied", "unavailable"];
    "network.relays" => network_relays, NetworkRelaysParams => NetworkRelaysResult,
        "Update the self-hosted relay endpoint for this network.",
        errors ["denied", "invalid_params", "unavailable", "internal"];
    "terminal.run" => terminal_run, RunParams => RunResult,
        "Start a program in a new terminal; or, when argv[0] names a template, start its command and send its body plus the rest of argv as the first message once the agent is ready. Returns once it runs (and the first message is sent or not).",
        errors ["invalid_params", "name_taken", "spawn_failed", "unavailable", "invalid_template", "not_found", "machine_unknown", "config", "denied"];
    "templates.list" => templates_list, Empty => TemplatesResult,
        "Templates by name and description, so you can pick a role without knowing its command.",
        errors [];
    "terminal.list" => terminal_list, ListParams => ListResult,
        "Live terminals (all with `all`), optionally filtered by labels or scoped to one machine.",
        errors ["invalid_params", "machine_unknown", "unavailable", "needs_update", "denied"];
    "terminal.get" => terminal_get, TerminalParams => Public,
        "One terminal's facts, live or finished.",
        errors ["not_found", "machine_unknown", "denied"];
    "terminal.kill" => terminal_kill, TerminalParams => Public,
        "End the program: hangup, then terminate, then kill. Returns the observed result.",
        errors ["not_found", "machine_unknown", "unavailable", "denied"];
    "terminal.rm" => terminal_rm, TerminalParams => RemoveResult,
        "Remove a finished terminal.",
        errors ["not_found", "machine_unknown", "live", "unavailable", "denied"];
    "terminal.keep" => terminal_keep, KeepParams => Public,
        "Set whether a live terminal restarts as a shell after loss, including death by signal without an exit code. Exit with a code and explicit kill close it. Recovery runs on every OS after a grace delay, except while the core stops/restarts or Windows reports session shutdown. Streams end on loss; reattach after restarted.", errors ["not_found", "invalid_params", "unavailable", "denied"];
    "terminal.label" => terminal_label, LabelParams => Public,
        "Set or remove labels (free-form `key=value`, never interpreted).",
        errors ["not_found", "machine_unknown", "invalid_params", "unavailable", "denied"];
    "terminal.read" => terminal_read, ReadParams => ReadResult,
        "The screen plus `lines` of history as text, live or finished.",
        errors ["not_found", "machine_unknown", "denied"];
    "terminal.attach" => terminal_attach, AttachParams => AttachResult,
        "Open a raw stream to a live terminal on this framed connection (see `hello` with `framed`). Loss ends the stream even when kept; reattach after the restarted event.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "needs_framed", "denied"];
    "terminal.send" => terminal_send, SendParams => SendResult,
        "Paste text and press Enter after a person sends or clears their draft (at most 60 s since their last key), otherwise after ~3 s of quiet. Keys pressed during delivery are held, then delivered. Refuses a blocked program unless `force`.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "blocked", "status_mismatch", "invalid_params", "config", "cancelled", "denied"];
    "terminal.wait" => terminal_wait, WaitParams => crate::wait::WaitResult,
        "Wait until the program is not working (any word but working, or it exited/was lost); already not working returns at once. A program that never reported status is working until it exits. After a send from the same caller, waits for the turn that send started. A message to the caller also ends it: ended false, reason message, from = sender. A timeout is a check-in: ended false, current status.",
        errors ["not_found", "machine_unknown", "invalid_params", "needs_target", "config", "unavailable", "denied"];
    "terminal.keys" => terminal_keys, KeysParams => KeysResult,
        "Press named keys, encoded for the program's current keyboard modes, after ~3 s of quiet. Does not wait for an unsent draft.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "invalid_params", "denied"];
    "terminal.interrupt" => terminal_interrupt, InterruptParams => InterruptResult,
        "Press the stop key (esc if it reports status, else ctrl+c), then report what was observed. Never escalates.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "invalid_params", "denied"];
    "terminal.put" => terminal_put, PutParams => PutResult,
        "Write bytes to a file beside a live terminal, on its machine, for its program to read (a pasted image). Lands in a folder of its own, removed with the terminal; the name is kept (a suffix when taken). On a direct route with chunk support, the timeout applies to each piece. A core sending the whole file to a relay applies its machine timeout to that call. Types nothing: paste the path yourself.",
        errors ["not_found", "machine_unknown", "finished", "invalid_params", "unavailable", "internal", "denied"];
    "terminal.put_begin" => terminal_put_begin, PutBeginParams => PutBeginResult,
        "Between cores: begin a put that comes in pieces, so a big file never holds up a line. The file appears only once finished.",
        errors ["not_found", "finished", "invalid_params", "unavailable", "internal", "needs_framed"];
    "terminal.put_chunk" => terminal_put_chunk, PutPieceParams => PutPieceResult,
        "Between cores: the next piece of a put, at exactly the offset received so far. Answers once written.",
        errors ["not_found", "finished", "invalid_params", "internal", "needs_framed"];
    "terminal.put_finish" => terminal_put_finish, PutTransferParams => PutResult,
        "Between cores: the put is whole: the file lands as terminal.put lands it, never replacing another.",
        errors ["not_found", "finished", "invalid_params", "internal", "needs_framed"];
    "terminal.put_abort" => terminal_put_abort, PutTransferParams => Empty,
        "Between cores: give up a put; what came is removed. Also happens when its connection or terminal goes.",
        errors ["invalid_params", "unavailable", "needs_framed"];
    "stream.check" => local_stream, StreamCheck => StreamReady,
        "Local plain socket after hello only. Check a Herdr Network line and hold the connection until that session ends or the caller disconnects.",
        errors ["denied","unavailable","needs_update"];
    "stream.open" => local_stream, StreamOpen => StreamReady,
        "Local plain socket after hello only. Upgrade to binary frames (32 KiB maximum). Channel 1 DATA for stdin/stdout or TCP, empty CLOSE for EOF, 2 DATA for stderr, 0 CLOSE for JSON exit status or error.",
        errors ["denied","unavailable","needs_update","spawn_failed"];
    "machine.exec" => machine_exec, ExecParams => ExecResult,
        "Run one program here or on a machine (`on`) without a terminal; return its exit code and exactly what it wrote (base64). `argv` runs as given, `line` in that machine's shell. Everything it started ends with it: at its exit, at `timeout` (default 60 s), or when the caller goes away. A nonzero exit or a timeout is a result, not an error.",
        errors ["invalid_params", "spawn_failed", "machine_unknown", "unavailable", "needs_update", "denied"];
    "file.read" => file_read, FileReadParams => FileReadResult,
        "Read a text file here or on a machine (`on`): lines from `offset`, at most `limit` and 8 MB, and how many it has.",
        errors ["invalid_params", "not_found", "not_text", "io", "machine_unknown", "unavailable", "needs_update", "denied"];
    "file.write" => file_write, FileWriteParams => FileResult,
        "Write a file here or on a machine (`on`), making missing folders. Swapped in whole: a reader sees old or new, never half. An existing file keeps its mode; a symlink is followed.",
        errors ["invalid_params", "io", "machine_unknown", "unavailable", "needs_update", "denied"];
    "file.edit" => file_edit, FileEditParams => FileResult,
        "Edit a text file here or on a machine (`on`): each `old` must be found exactly once in the file as it was, edits must not overlap; all are made or none. Written like file.write.",
        errors ["invalid_params", "edit_failed", "not_found", "not_text", "io", "machine_unknown", "unavailable", "needs_update", "denied"];
    "doc.get" => doc_get, DocGetParams => DocGetResult,
        "Read an opaque JSON document and its version (zero when never written). Optional on selects another machine.",
        errors ["invalid_params", "machine_unknown", "unavailable", "needs_update", "denied"];
    "doc.set" => doc_set, DocSetParams => DocSetResult,
        "Write an opaque JSON document (at most 1 MiB) if its version still matches. Null deletes the value but retains its version. Persists atomically and emits a doc event.",
        errors ["invalid_params", "conflict", "internal", "machine_unknown", "unavailable", "needs_update", "denied"];
    "events.subscribe" => events_subscribe, SubscribeParams => SubscribeResult,
        "Snapshot of matching terminals, then every matching fact change in order (created, lost, restarted, keep, finished, removed, status, turn, title, labels, size, doc) as `event` notifications, `heartbeat` every 15 s, and `missed` + fresh snapshot for a subscriber that fell behind. Document-only subscriptions receive empty terminal snapshots.",
        errors ["not_found", "machine_unknown"];
    "machine.add" => machine_add, MachineAddParams => crate::machines::Machine,
        "Add another machine: dial it over ssh, check that hc answers there, and keep it under a name.",
        errors ["invalid_params", "name_taken", "already_added", "unreachable", "hc_missing", "incompatible", "denied"];
    "machine.list" => machine_list, Empty => MachineListResult,
        "The machines this core has added.",
        errors ["denied"];
    "machine.connect" => machine_connect, MachineParams => crate::remote::MachineView,
        "Dial a machine now instead of at its next retry (after a login), and report its line.",
        errors ["machine_unknown", "denied"];
    "machine.rename" => machine_rename, MachineRenameParams => crate::machines::Machine,
        "Give a machine a new name here. Only this core's name for it changes.",
        errors ["invalid_params", "name_taken", "machine_unknown", "denied"];
    "machine.rm" => machine_rm, MachineRmParams => RemoveResult,
        "Forget an SSH machine or revoke a network device (admins only). Its terminals keep running there.",
        errors ["machine_unknown", "invalid_params", "denied", "unavailable"];
    "machine.access" => machine_access, MachineAccessParams => NetworkAccessResult,
        "Update a network device's inbound/outbound scope, admin role, or expiry (admins only).",
        errors ["denied", "invalid_params", "unavailable", "internal"];
    "machine.block" => machine_block, MachineBlockParams => NetworkBlockResult,
        "Block or unblock a network device locally on this core.",
        errors ["denied", "invalid_params", "unavailable", "internal"];
    "rpc.discover" => rpc_discover, Empty => serde_json::Value,
        "The whole API as an OpenRPC document: every method with its params, result and errors in JSON Schema.",
        errors [];
}

fn version() -> String {
    env!("CARGO_PKG_VERSION").into()
}

fn resolve(core: &Core, address: &str) -> Result<u32, RpcError> {
    let local = crate::addr::local(address, &core.info.id, &core.info.name)?;
    core.lock().reg.resolve(local)
}

fn record(core: Ctx<'_>, id: u32) -> Result<Terminal, RpcError> {
    let afar = from_afar(core);
    let st = core.lock();
    let mut t = st.reg.terminals.get(&id).cloned().ok_or_else(|| {
        RpcError::new("not_found", format!("{} was removed", crate::terminals::address(id)), "see `hc ls --all`")
    })?;
    if afar && let Some(p) = &t.parent {
        t.parent = Some(crate::remote::stable_address(&st, p));
    }
    Ok(t)
}

async fn hello(core: Ctx<'_>, p: HelloParams) -> Result<HelloResult, RpcError> {
    if let Some(g) = p.generation.filter(|g| *g != GENERATION) {
        return Err(RpcError::new(
            "unsupported_generation",
            format!("protocol generation {g} not supported"),
            format!("this core speaks generation {GENERATION}"),
        ));
    }
    let (keeps_running_after_logout, logout_linger_user) = crate::platform::logout_linger();
    Ok(HelloResult {
        stream_session: None,
        generation: GENERATION,
        version: version(),
        core: core.info.clone(),
        framed: p.framed,
        methods: METHOD_NAMES.iter().map(|m| m.to_string()).collect(),
        features: FEATURES.iter().map(|m| m.to_string()).collect(),
        login_session: core.login_session,
        keeps_running_after_logout,
        logout_linger_user,
    })
}

async fn server_status(core: Ctx<'_>, _: Empty) -> Result<StatusResult, RpcError> {
    let installed_by = status_installed_by(crate::client::installed_by).await?;
    let (keeps_running_after_logout, logout_linger_user) = crate::platform::logout_linger();
    let st = core.lock();
    let live = st.reg.terminals.values().filter(|t| t.is_live()).count();
    let holders: Vec<HolderInfo> = st
        .holders
        .iter()
        .map(|l| HolderInfo {
            pid: l.pid,
            instance: l.instance.clone(),
            current: l.current,
            terminals: st
                .reg
                .terminals
                .values()
                .filter(|t| t.is_live() && t.holder.as_ref() == Some(&l.instance))
                .count(),
        })
        .collect();
    Ok(StatusResult {
        core: core.info.clone(),
        version: version(),
        pid: std::process::id(),
        uptime_ms: core.started.elapsed().as_millis() as u64,
        holder: holders.iter().find(|h| h.current).cloned(),
        holders,
        live,
        finished: st.reg.terminals.len() - live,
        installed_by,
        keeps_running_after_logout,
        logout_linger_user,
    })
}

async fn status_installed_by(
    probe: impl FnOnce() -> Option<&'static str> + Send + 'static,
) -> Result<Option<String>, RpcError> {
    static PROBE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    tokio::time::timeout(Duration::from_secs(2), async {
        let permit = PROBE.acquire().await.map_err(|e| RpcError::internal(e.to_string()))?;
        let (send, receive) = tokio::sync::oneshot::channel();
        // A detached thread keeps a stuck permission check from delaying runtime shutdown.
        std::thread::Builder::new()
            .spawn(move || {
                let _ = send.send(probe());
                drop(permit);
            })
            .map_err(|e| RpcError::internal(e.to_string()))?;
        receive.await.map(|manager| manager.map(String::from)).map_err(|e| RpcError::internal(e.to_string()))
    })
    .await
    .map_err(|_| RpcError::new("unavailable", "installation permission check timed out", "retry hc server status"))?
}

#[cfg(test)]
#[tokio::test]
async fn a_stalled_install_check_times_out_without_starting_another_probe() {
    let (started, entered) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let first = tokio::spawn(status_installed_by(move || {
        started.send(()).unwrap();
        blocked.recv().unwrap();
        Some("homebrew")
    }));
    entered.await.unwrap();
    tokio::time::pause();

    let second = status_installed_by(|| panic!("the first probe is still running"));
    let (first, second) = tokio::join!(first, second);
    assert_eq!(first.unwrap().unwrap_err().kind, "unavailable");
    assert_eq!(second.unwrap_err().kind, "unavailable");

    release.send(()).unwrap();
    tokio::time::resume();
    assert_eq!(status_installed_by(|| Some("homebrew")).await.unwrap().as_deref(), Some("homebrew"));
}

async fn server_stop(core: Ctx<'_>, _: Empty) -> Result<StopResult, RpcError> {
    if core.restart.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(RpcError::new("unavailable", "the core is restarting", "run it again once it has restarted"));
    }
    crate::restart::discard(&core.paths);
    if let Err(e) = core.shutdown().await {
        let _ = writeln!(io::stderr(), "core: shutdown registry flush failed: {}", e.message);
    }
    Ok(StopResult { stopped: true })
}

async fn server_restart(core: Ctx<'_>, p: RestartParams) -> Result<StopResult, RpcError> {
    crate::restart::prepare(core, p.environment).map_err(|e| {
        if e.kind() == std::io::ErrorKind::InvalidInput {
            RpcError::invalid_params(e.to_string())
        } else {
            RpcError::internal(e.to_string())
        }
    })?;
    Ok(StopResult { stopped: true })
}

async fn templates_list(core: Ctx<'_>, _: Empty) -> Result<TemplatesResult, RpcError> {
    Ok(TemplatesResult { templates: crate::templates::list(&core.paths) })
}

async fn terminal_list(core: Ctx<'_>, p: ListParams) -> Result<ListResult, RpcError> {
    // Asked from another machine: only ours. Two machines that added each
    // other would otherwise ask each other back until the timeout.
    let afar = from_afar(core);
    let (mut terminals, mut hidden_finished, machines) = {
        let mut st = core.lock();
        core.prune(&mut st);
        let matching: Vec<&Terminal> = st
            .reg
            .terminals
            .values()
            .filter(|t| p.labels.iter().all(|Label(k, v)| t.labels.get(k) == Some(v)))
            .collect();
        let hidden = if p.all { 0 } else { matching.iter().filter(|t| !t.is_live()).count() };
        let terminals: Vec<serde_json::Value> = matching
            .into_iter()
            .filter(|t| p.all || t.is_live())
            .cloned()
            .map(|t| {
                let mut record = json!(Public(t));
                if afar {
                    crate::remote::wire_parent(&st, &mut record);
                }
                record
            })
            .collect();
        let machines = if afar || p.on.is_some() { Vec::new() } else { st.machines.clone() };
        (terminals, hidden, machines)
    };
    // Each machine at once, each given a moment: a slow one never holds up the list.
    let asks: Vec<_> = machines
        .iter()
        .map(|m| {
            let (core, m, params) = (core.core.clone(), m.clone(), serde_json::to_value(&p).unwrap_or_default());
            tokio::spawn(async move {
                let ask = crate::remote::forward(&core, &m, "terminal.list", params);
                tokio::time::timeout(Duration::from_secs(3), ask).await.ok().and_then(Result::ok)
            })
        })
        .collect();
    for ask in asks {
        if let Ok(Some(r)) = ask.await {
            terminals.extend(r["terminals"].as_array().cloned().unwrap_or_default());
            hidden_finished += r["hidden_finished"].as_u64().unwrap_or(0) as usize;
        }
    }
    let machines = {
        let st = core.lock();
        machines.iter().map(|m| crate::remote::view(&st, m)).collect()
    };
    core.flush_observed().await?;
    Ok(ListResult { terminals, hidden_finished, machines })
}

async fn terminal_get(core: Ctx<'_>, p: TerminalParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    core.saw(p.caller.as_deref(), id);
    let result = record(core, id).map(Public);
    core.flush_observed().await?;
    result
}

async fn terminal_kill(core: Ctx<'_>, p: TerminalParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    if core.lock().reg.terminals.get(&id).is_some_and(|t| t.is_live()) {
        core.lock().killing.insert(id);
        core.kill(&[id]).await;
    }
    core.saw(p.caller.as_deref(), id); // covers the exit it caused
    let result = record(core, id).map(Public);
    core.flush_saved().await?;
    result
}

async fn terminal_rm(core: Ctx<'_>, p: TerminalParams) -> Result<RemoveResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    {
        let mut st = core.lock();
        if st.reg.terminals.get(&id).is_some_and(|t| t.is_live()) {
            return Err(RpcError::new(
                "live",
                format!("{} is still running", crate::terminals::address(id)),
                format!("kill it first: hc kill {}", crate::terminals::address(id)),
            ));
        }
        core.remove(&mut st, id);
    }
    core.flush_saved().await?;
    Ok(RemoveResult { removed: crate::terminals::address(id) })
}

async fn terminal_keep(core: Ctx<'_>, p: KeepParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    {
        let mut st = core.lock();
        let t = st.reg.terminals.get_mut(&id).expect("resolved");
        if !t.is_live() {
            return Err(RpcError::invalid_params("only live terminals can be kept"));
        }
        t.keep = p.keep;
        let lost = (!p.keep && t.holder.is_none()).then(|| t.reason.clone().unwrap_or_else(|| "holder_lost".into()));
        core.emit(&mut st, "keep", id, json!({"keep": p.keep}));
        if let Some(reason) = lost {
            core.record_finish(&mut st, id, proto::Exit { code: None, signal: None }, &reason);
            core.changed.notify_waiters();
        }
        core.save(&st);
    }
    let result = record(core, id).map(Public);
    core.flush_saved().await?;
    result
}

async fn terminal_label(core: Ctx<'_>, p: LabelParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    {
        let mut st = core.lock();
        let was = st.reg.terminals.get(&id).cloned();
        st.reg.label(id, &labels(&p.labels))?;
        core.save(&st);
        let labels = serde_json::to_value(&st.reg.terminals[&id].labels).unwrap_or_default();
        core.emit_from(&mut st, "labels", id, json!({"labels": labels}), was.as_ref());
    }
    let result = record(core, id).map(Public);
    core.flush_saved().await?;
    result
}

async fn terminal_read(core: Ctx<'_>, p: ReadParams) -> Result<ReadResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    core.saw(p.caller.as_deref(), id);
    // A full-screen app keeps its history to itself: scroll it to read it.
    let full_screen = core.lock().screens.get(&id).is_some_and(|s| s.alt_screen());
    if full_screen && p.lines > 0 {
        let lines = p.lines.min(FINISHED_LINES);
        let result = match core.stitch(id, lines).await {
            Some((text, complete, why)) => {
                ReadResult { text, complete, how: "stitched".into(), why: why.map(Into::into) }
            }
            None => {
                let st = core.lock();
                let text = st.screens.get(&id).map(|s| crate::stitch::text(&s.screen_rows())).unwrap_or_default();
                let why = st
                    .reg
                    .terminals
                    .get(&id)
                    .and_then(crate::status::state)
                    .filter(|w| matches!(*w, "working" | "blocked" | "error"))
                    .map(String::from);
                ReadResult { text, complete: false, how: "screen".into(), why }
            }
        };
        core.flush_observed().await?;
        return Ok(result);
    }
    let result = {
        let st = core.lock();
        let t = st.reg.terminals.get(&id).expect("resolved");
        let lines = if t.is_live() { p.lines } else { p.lines.min(FINISHED_LINES) };
        let rows = t.rows as usize;
        let exact = t.screen == "exact";
        let text = core.screen_text(&st, id);
        let mut complete = exact && text.is_some();
        let text = text.unwrap_or_default();
        let all: Vec<&str> = text.trim_end_matches('\n').lines().collect();
        let start = all.len().saturating_sub(rows + lines);
        // Asked for more than is kept, and more was printed than is kept: some is gone.
        let kept = all.len().saturating_sub(rows).min(lines);
        if p.lines > kept && t.printed > (kept + rows) as u64 {
            complete = false;
        }
        if p.lines > 0 && !t.is_live() && t.full_screen {
            complete = false;
        }
        ReadResult {
            text: all[start..].join("\n"),
            complete,
            how: if p.lines == 0 { "screen" } else { "history" }.into(),
            why: None,
        }
    };
    core.flush_observed().await?;
    Ok(result)
}

async fn terminal_attach(core: Ctx<'_>, p: AttachParams) -> Result<AttachResult, RpcError> {
    let Some(conn) = core.conn else {
        return Err(RpcError::new(
            "needs_framed",
            "attach needs a framed connection",
            "send hello with framed: true first, or use `hc attach`",
        ));
    };
    let id = resolve(core, &p.terminal)?;
    let req = crate::viewers::AttachRequest {
        caller: p.caller.as_deref().and_then(crate::terminals::parse_id),
        observe: p.observe,
        resize_notifications: p.resize_notifications,
        size_control: p.size_control,
        history: p.history,
        size: (p.cols, p.rows),
        display: p.display,
        resumed: p.resumed,
    };
    let channel = core.attach(conn, id, req)?;
    Ok(AttachResult {
        channel,
        terminal: Public(record(core, id)?),
        resize_notifications: p.observe && p.resize_notifications && !p.size_control,
        size_control: p.size_control,
        automatic_input: true,
    })
}

async fn terminal_send(core: Ctx<'_>, p: SendParams) -> Result<SendResult, RpcError> {
    let timeout = wait_timeout(core, p.timeout)?; // checked before anything is typed
    let id = resolve(core, &p.terminal)?;
    let text = core.tagged(p.caller.as_deref(), id, &p.text, false);
    let only_if = p.only_if.map(|w| word(&w));
    let sent = core.send(id, &text, p.force, only_if.as_deref()).await?;
    if let Some(child) = p.caller.as_deref().and_then(crate::terminals::parse_id) {
        let mut st = core.lock();
        if let Some(c) = st
            .reg
            .terminals
            .get_mut(&child)
            .filter(|c| c.parent.as_deref() == Some(crate::terminals::address(id).as_str()))
        {
            c.told_parent = true;
        }
    }
    if sent.status.as_deref() == Some("working") {
        let mut st = core.lock();
        let from = p
            .caller
            .as_deref()
            .and_then(crate::terminals::parse_id)
            .and_then(|c| st.reg.terminals.get(&c))
            .map(|t| t.address.clone())
            .or_else(|| p.caller.clone().filter(|c| c.contains('/')));
        st.messages.insert(id, from);
        drop(st);
        core.changed.notify_waiters();
    }
    core.saw(p.caller.as_deref(), id);
    if core.can_wait
        && let Some(caller) = &p.caller
    {
        core.lock().last_send.insert((caller.clone(), id), sent.turn);
    }
    let wait = if p.wait && sent.started == Some(false) {
        Ok(Some(core.wait_result(id, false, "not_started", None)))
    } else if p.wait {
        let spec = WaitSpec { output: None, timeout, after_turn: Some(sent.turn) };
        tokio::select! {
            biased;
            () = crate::server::request_cancelled() => Err(crate::server::cancelled()),
            result = watched(core, p.caller.clone(), id, spec) => Ok(Some(result)),
        }
    } else {
        Ok(None)
    };
    core.flush_observed().await?;
    Ok(SendResult { status: sent.status, turn: sent.turn, started: sent.started, wait: wait? })
}

async fn local_stream<T>(_: Ctx<'_>, _: T) -> Result<StreamReady, RpcError> {
    Err(RpcError::new("denied", "streams require a fresh local unframed connection", ""))
}

async fn machine_exec(core: Ctx<'_>, p: ExecParams) -> Result<ExecResult, RpcError> {
    crate::exec::run(core, p, from_afar(core)).await
}

fn from_afar(core: Ctx<'_>) -> bool {
    core.conn.is_some_and(|conn| conn.network || conn.peer_id.get().is_some())
}

async fn file_read(core: Ctx<'_>, p: FileReadParams) -> Result<FileReadResult, RpcError> {
    let afar = from_afar(core);
    blocking(move || crate::files::read(p, afar)).await
}

async fn file_write(core: Ctx<'_>, p: FileWriteParams) -> Result<FileResult, RpcError> {
    let afar = from_afar(core);
    blocking(move || crate::files::write(p, afar)).await
}

async fn file_edit(core: Ctx<'_>, p: FileEditParams) -> Result<FileResult, RpcError> {
    let afar = from_afar(core);
    blocking(move || crate::files::edit(p, afar)).await
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, RpcError> + Send + 'static) -> Result<T, RpcError> {
    tokio::task::spawn_blocking(f).await.map_err(|e| RpcError::internal(e.to_string()))?
}

async fn terminal_keys(core: Ctx<'_>, p: KeysParams) -> Result<KeysResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    let (status, turn) = core.keys(id, &p.keys).await?;
    core.saw(p.caller.as_deref(), id);
    core.flush_observed().await?;
    Ok(KeysResult { status, turn })
}

async fn terminal_interrupt(core: Ctx<'_>, p: InterruptParams) -> Result<InterruptResult, RpcError> {
    use crate::input::Interrupted;
    let timeout = seconds(p.timeout)?.unwrap_or(Duration::from_secs(10));
    let id = resolve(core, &p.terminal)?;
    let (outcome, key) = core.interrupt(id, timeout).await?;
    let outcome = match outcome {
        Interrupted::Stopped => "stopped",
        Interrupted::Exited => "exited",
        Interrupted::StillWorking => "still_working",
        Interrupted::Unknown => "unknown",
    };
    core.flush_observed().await?;
    Ok(InterruptResult { outcome: outcome.into(), key })
}

async fn events_subscribe(core: Ctx<'_>, p: SubscribeParams) -> Result<SubscribeResult, RpcError> {
    use crate::events::{Filter, Sink};
    // A terminal on a machine is named as it is here; one here, by its id.
    let address = |t: &str| {
        if let Some((prefix, local)) = t.split_once('/')
            && let Some(m) = crate::remote::outbound(&core.lock(), prefix, false)
        {
            return Ok(format!("{}/{local}", m.name));
        }
        resolve(core, t).map(crate::terminals::address)
    };
    let terminal = p.terminal.as_deref().map(address).transpose()?;
    let children_of = p.children_of.as_deref().map(address).transpose()?;
    let filter = Filter { terminal, children_of, labels: labels(&p.labels), docs: p.docs, here_only: from_afar(core) };
    let (sink, channel) = match (core.conn, core.plain) {
        (Some(conn), _) => {
            let channel = conn.new_channel();
            conn.with(|out| out.open(channel));
            (Sink::Framed { conn: conn.clone(), channel }, Some(channel))
        }
        (None, Some(slot)) => {
            let (tx, rx) = tokio::sync::mpsc::channel(crate::events::PLAIN_QUEUE);
            let behind = Arc::new(std::sync::atomic::AtomicBool::new(false));
            *slot.lock().unwrap_or_else(|p| p.into_inner()) =
                Some(PlainSub { rx, behind: behind.clone(), filter: filter.clone() });
            (Sink::Plain { tx, behind }, None)
        }
        (None, None) => return Err(RpcError::internal("no connection to deliver events on")),
    };
    let (seq, terminals) = {
        let mut st = core.lock();
        let terminals = core.matching(&st, &filter);
        core.subscribe(&mut st, filter, sink);
        (st.events.seq, terminals)
    };
    if let (Some(channel), Some(conn)) = (channel, core.conn)
        && !conn.network
    {
        crate::server::heartbeat(core.core.clone(), conn.clone(), channel);
    }
    Ok(SubscribeResult { seq, terminals, channel })
}

/// A machine name that is free: valid, not another machine's, not this core's own.
fn free_name(core: &Core, st: &crate::runtime::State, name: &str, id: Option<&str>) -> Result<(), RpcError> {
    crate::addr::check_name(name)?;
    if crate::remote::name_taken(core, st, name) {
        return Err(RpcError::new(
            "name_taken",
            format!("{name:?} is already a machine here"),
            "pick another with --name",
        ));
    }
    if id.is_some_and(|id| crate::remote::peer_conflict(st, id, name)) {
        return Err(RpcError::new(
            "name_taken",
            format!("a machine that dialed in already goes by {name:?} here"),
            "pick another with --name",
        ));
    }
    Ok(())
}

async fn machine_add(core: Ctx<'_>, p: MachineAddParams) -> Result<crate::machines::Machine, RpcError> {
    let (target, via) = match (p.target, p.via) {
        (Some(target), None) => (crate::machines::ssh_target(target), false),
        (None, Some(command)) => (command, true),
        _ => return Err(RpcError::invalid_params("give either target or via")),
    };
    let to = crate::machines::Reach { target: &target, via };
    crate::machines::check_target(to)?;
    if let Some(session) = &p.session {
        crate::addr::check_name(session)?;
    }
    let name = |st: &crate::runtime::State, id: Option<&str>| match &p.name {
        Some(name) => free_name(core, st, name, id).map(|_| name.clone()),
        None => (!via)
            .then(|| crate::machines::default_name(&target, |name| free_name(core, st, name, id).is_err()))
            .flatten()
            .ok_or_else(|| {
                RpcError::invalid_params(format!("can't make a name from {target:?}")).with_hint("give one with --name")
            }),
    };
    name(&core.lock(), None)?;
    let hello = crate::machines::hello(&core.paths, to, p.session.as_deref()).await?;
    let text = |k: &str| hello["core"][k].as_str().unwrap_or_default().to_string();
    let id = text("id");
    if core.network().is_some_and(|net| net.has_core(&id)) {
        return Err(RpcError::new("already_added", "that core already belongs to this network", "hc machine ls"));
    }
    let mut st = core.lock();
    let machine = crate::machines::Machine {
        name: name(&st, Some(&id))?,
        target,
        via,
        temporary: p.temporary,
        session: p.session,
        id,
        host: text("name"),
        version: hello["version"].as_str().unwrap_or_default().into(),
        keeps_running_after_logout: hello["keeps_running_after_logout"].as_bool(),
        logout_linger_user: hello["logout_linger_user"].as_str().map(String::from),
    };
    if machine.id == core.info.id {
        return Err(RpcError::invalid_params(format!("{} is this core", machine.target))
            .with_hint("add another machine, or another --session"));
    }
    if let Some(m) = st.machines.iter().find(|m| m.id == machine.id) {
        // Reached another way yet the same core: a copy of that machine's disk
        // whose system kept its machine id (some container images).
        if (m.target.as_str(), m.via) != (machine.target.as_str(), machine.via) {
            return Err(RpcError::new(
                "already_added",
                format!("{} answers as {}'s core: it looks like a copy of {}", machine.target, m.name, m.name),
                "on the copy, stop hc and delete its core.json in hc's state folder, then add it again",
            ));
        }
        return Err(RpcError::new(
            "already_added",
            format!("that core is already added as {}", m.name),
            format!("rename it: hc machine rename {} <name>", m.name),
        ));
    }
    st.machines.push(machine.clone());
    crate::remote::assign_peer_name(core, &mut st, &machine.id, &machine.name);
    crate::machines::save(&core.paths.state, &st.machines);
    drop(st);
    crate::remote::keep_up(core.core, machine.id.clone());
    if let Some(net) = core.network() {
        net.sync_machines(core.core);
    }
    Ok(machine)
}

fn require_local_network(core: Ctx<'_>, action: &str) -> Result<Arc<crate::network::Network>, RpcError> {
    if from_afar(core) {
        return Err(RpcError::new("denied", format!("{action} from this core's console"), ""));
    }
    core.network().ok_or_else(|| {
        RpcError::new("unavailable", "this core is not connected to a network", "hc login, hc join, or hc network new")
    })
}

fn require_invite_network(
    core: Ctx<'_>,
    action: &str,
) -> Result<(Arc<crate::network::Network>, Option<iroh::EndpointId>), RpcError> {
    let denied = || RpcError::new("denied", format!("{action} from this core's console or a live network admin"), "");
    let peer = if from_afar(core) { Some(core.peer.filter(|p| p.is_live_admin()).ok_or_else(denied)?) } else { None };
    let net = core.network().ok_or_else(|| {
        RpcError::new("unavailable", "this core is not connected to a network", "hc login, hc join, or hc network new")
    })?;
    if peer.is_some_and(|p| !p.same_network(&net)) {
        return Err(denied());
    }
    Ok((net, peer.map(crate::network::Peer::remote_id)))
}

async fn network_status(core: Ctx<'_>, _: Empty) -> Result<NetworkStatusResult, RpcError> {
    if from_afar(core) {
        return Err(RpcError::new("denied", "inspect network status from this core's console", ""));
    }
    crate::network::status(core.core)
}

async fn network_leave(core: Ctx<'_>, params: NetworkLeaveParams) -> Result<NetworkLeaveResult, RpcError> {
    if from_afar(core) {
        return Err(RpcError::new("denied", "leave a network from this core's console", ""));
    }
    core.network_login.cancel();
    crate::network::leave(core.core, params).await
}

fn require_local_login(core: Ctx<'_>) -> Result<(), RpcError> {
    if from_afar(core) {
        return Err(RpcError::new("denied", "manage login from this core's console", ""));
    }
    Ok(())
}

async fn network_login_start(
    core: Ctx<'_>,
    params: NetworkLoginStartParams,
) -> Result<NetworkLoginStartResult, RpcError> {
    require_local_login(core)?;
    core.network_login.start(core, params).await
}

async fn network_login_wait(core: Ctx<'_>, _: Empty) -> Result<NetworkLoginWaitResult, RpcError> {
    require_local_login(core)?;
    core.network_login.wait(core).await
}

async fn network_login_cancel(core: Ctx<'_>, _: Empty) -> Result<NetworkLoginCancelResult, RpcError> {
    require_local_login(core)?;
    Ok(core.network_login.cancel())
}

async fn network_invite_create(core: Ctx<'_>, p: NetworkInviteCreateParams) -> Result<NetworkInviteResult, RpcError> {
    let (net, requester) = require_invite_network(core, "create invites")?;
    net.create_invite_rpc(p, requester).await
}

async fn network_invite_list(core: Ctx<'_>, _: Empty) -> Result<NetworkInviteListResult, RpcError> {
    let (net, requester) = require_invite_network(core, "list invites")?;
    Ok(NetworkInviteListResult { invites: net.list_invites(requester) })
}

async fn network_invite_cancel(
    core: Ctx<'_>,
    p: NetworkInviteCancelParams,
) -> Result<NetworkInviteCancelResult, RpcError> {
    let (net, requester) = require_invite_network(core, "cancel invites")?;
    Ok(net.cancel_invite_rpc(p.id.as_deref(), requester))
}

async fn network_relays(core: Ctx<'_>, p: NetworkRelaysParams) -> Result<NetworkRelaysResult, RpcError> {
    let net = require_local_network(core, "update relays")?;
    net.set_relays_rpc(core.core, p.relays, p.claim_token).await
}

async fn machine_access(core: Ctx<'_>, p: MachineAccessParams) -> Result<NetworkAccessResult, RpcError> {
    let net = require_local_network(core, "change member access")?;
    net.set_access_rpc(core.core, p).await
}

async fn machine_block(core: Ctx<'_>, p: MachineBlockParams) -> Result<NetworkBlockResult, RpcError> {
    let net = require_local_network(core, "change blocks")?;
    net.block(core.core, &p.machine, p.off)
}

async fn machine_list(core: Ctx<'_>, _: Empty) -> Result<MachineListResult, RpcError> {
    let mut machines: Vec<_> = {
        let st = core.lock();
        st.machines.iter().map(|m| crate::remote::view(&st, m)).collect()
    };
    if let Some(net) = core.network() {
        net.merge_machine_views(&mut machines);
    }
    Ok(MachineListResult { machines })
}

async fn machine_connect(core: Ctx<'_>, p: MachineParams) -> Result<crate::remote::MachineView, RpcError> {
    let m = {
        let mut st = core.lock();
        let m = crate::remote::outbound(&st, &p.machine, false)
            .cloned()
            .ok_or_else(|| crate::machines::unknown(&st.machines, &p.machine))?;
        use crate::remote::LineState;
        if !matches!(st.lines.get(&m.id), Some(LineState::Connected(_) | LineState::Connecting)) {
            crate::remote::keep_up_locked(core.core, &mut st, m.id.clone());
        }
        m
    };
    crate::remote::dialed(core, &m).await;
    let st = core.lock();
    let saved = crate::remote::current(&st, &m).ok_or_else(|| crate::machines::unknown(&st.machines, &p.machine))?;
    Ok(crate::remote::view(&st, saved))
}

async fn machine_rename(core: Ctx<'_>, p: MachineRenameParams) -> Result<crate::machines::Machine, RpcError> {
    let mut st = core.lock();
    let i = st
        .machines
        .iter()
        .position(|m| m.name == p.machine)
        .ok_or_else(|| crate::machines::unknown(&st.machines, &p.machine))?;
    if st.machines[i].is_network() {
        return Err(RpcError::new("denied", "this machine's name comes from the network", "hc network status"));
    }
    if p.new_name != p.machine {
        free_name(core, &st, &p.new_name, Some(&st.machines[i].id))?;
    }
    let id = st.machines[i].id.clone();
    st.machines[i].name = p.new_name.clone();
    if p.new_name != p.machine {
        crate::remote::assign_peer_name(core, &mut st, &id, &p.new_name);
        crate::remote::rename_mirror(core, &mut st, &id, &p.machine, &p.new_name);
    }
    crate::machines::save(&core.paths.state, &st.machines);
    Ok(st.machines[i].clone())
}

async fn machine_rm(core: Ctx<'_>, p: MachineRmParams) -> Result<RemoveResult, RpcError> {
    let net = core.network();
    let net_member = match net.as_ref().filter(|_| !p.ssh_only) {
        Some(net) => match net.match_member(&p.machine) {
            Ok(found) => found,
            Err(msg) => return Err(RpcError::invalid_params(msg).with_hint("see `hc machine ls`")),
        },
        None => None,
    };

    let (ssh_match, net_machine_key) = {
        let st = core.lock();
        let ssh_match = st.machines.iter().any(|m| !m.is_network() && m.name == p.machine);
        let net_machine_key = st
            .machines
            .iter()
            .find(|m| !p.ssh_only && m.is_network() && m.name == p.machine)
            .and_then(|m| m.target.strip_prefix(crate::network::TARGET).map(str::to_string));
        (ssh_match, net_machine_key)
    };

    let network_target = net_machine_key.or_else(|| net_member.map(|k| k.to_string()));
    if ssh_match && network_target.is_some() {
        return Err(RpcError::invalid_params(format!(
            "{:?} matches both an SSH machine and a network device",
            p.machine
        ))
        .with_hint(
            "pass a key prefix to revoke the network device, or use `hc machine rm --ssh` to remove the SSH entry",
        ));
    }

    if ssh_match {
        let mut st = core.lock();
        let i = st
            .machines
            .iter()
            .position(|m| !m.is_network() && m.name == p.machine)
            .ok_or_else(|| crate::machines::unknown(&st.machines, &p.machine))?;
        let gone = st.machines.remove(i);
        crate::remote::forget(core, &mut st, &gone.id);
        crate::machines::save(&core.paths.state, &st.machines);
        let last_on_target = !st.machines.iter().any(|m| m.target == gone.target);
        drop(st);
        if last_on_target {
            crate::machines::logout(&core.paths, gone.reach());
        }
        if let Some(net) = net {
            net.sync_machines(core.core);
        }
        return Ok(RemoveResult { removed: gone.name });
    }

    if let (Some(net), Some(target)) = (net, network_target) {
        if from_afar(core) {
            return Err(RpcError::new("denied", "revoke network devices from this core's console", ""));
        }
        let revoked = net.revoke_member_rpc(core.core, &target).await?;
        return Ok(RemoveResult { removed: revoked.name });
    }

    Err(crate::machines::unknown(&core.lock().machines, &p.machine))
}

async fn rpc_discover(_: Ctx<'_>, _: Empty) -> Result<serde_json::Value, RpcError> {
    Ok(openrpc())
}
