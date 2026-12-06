use super::super::net::CORE_ALPN;
use super::*;
use crate::paths::{Paths, read_state};
use store::{Ports, join_lock};

enum RunOutcome {
    Stop,
    Reload,
}

pub(super) enum RunError {
    Permanent(io::Error),
    Transient(io::Error),
}

fn startup_error(err: io::Error) -> RunError {
    if err.kind() == io::ErrorKind::PermissionDenied { RunError::Permanent(err) } else { RunError::Transient(err) }
}

fn same_enrollment(a: &Local, b: &Local) -> bool {
    a.key == b.key && a.request_id == b.request_id && a.home.identity_matches(&b.home)
}

fn disk_enrollment_changed(paths: &Paths, dirty: &Local) -> bool {
    match read_state::<Option<Local>>(&paths.state.join("home-member.json")) {
        Ok(None) => true,
        Ok(Some(disk)) => !same_enrollment(&disk, dirty),
        Err(_) => false,
    }
}

pub(super) async fn resolve_next_local(paths: &Paths, pending_dirty: Option<Local>) -> Option<Local> {
    if let Some(mut dirty) = pending_dirty.filter(|l| l.dirty)
        && !disk_enrollment_changed(paths, &dirty)
    {
        try_persist_local(paths, &mut dirty).await;
        return Some(dirty);
    }
    match read_state::<Option<Local>>(&paths.state.join("home-member.json")) {
        Ok(local) => local.filter(|local| local.snapshot.is_some()),
        Err(err) => {
            eprintln!("core: Home unavailable: {err}");
            None
        }
    }
}

pub(super) async fn wait_after_error<N, NFut>(
    paths: &Paths,
    err: RunError,
    mut local: Option<&mut Local>,
    backoff: &mut Duration,
    changes: &mut tokio::sync::watch::Receiver<()>,
    net_change: N,
    retry_every: Duration,
) -> bool
where
    N: FnOnce() -> NFut,
    NFut: Future<Output = ()>,
{
    match err {
        RunError::Permanent(err) => {
            eprintln!("core: Home unavailable: {err}");
            *backoff = Duration::from_secs(1);
            let mut retry = tokio::time::interval(retry_every);
            retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            retry.tick().await;
            loop {
                tokio::select! {
                    result = changes.changed() => {
                        if result.is_err() {
                            return false;
                        }
                        if let Some(local) = local.as_deref_mut()
                            && local.dirty
                        {
                            if disk_enrollment_changed(paths, local) {
                                return true;
                            }
                            try_persist_local(paths, local).await;
                            continue;
                        }
                        return true;
                    }
                    _ = retry.tick(), if local.as_ref().is_some_and(|l| l.dirty) => {
                        if let Some(local) = local.as_deref_mut() {
                            try_persist_local(paths, local).await;
                        }
                    }
                }
            }
        }
        RunError::Transient(err) => {
            eprintln!("core: Home startup failed (retrying in {}s): {err}", backoff.as_secs());
            let keep_going = tokio::select! {
                result = changes.changed() => {
                    *backoff = Duration::from_secs(1);
                    result.is_ok()
                }
                _ = tokio::time::sleep(*backoff) => {
                    *backoff = (*backoff * 2).min(Duration::from_secs(30));
                    true
                }
                _ = net_change() => {
                    *backoff = Duration::from_secs(1);
                    true
                }
            };
            keep_going
        }
    }
}

pub(crate) fn status(core: &Core) -> Result<crate::api::HomeStatusResult, RpcError> {
    let machines = core.lock().machines.clone();
    status_with(&core.paths, core.home().as_deref(), &machines)
}

pub(in crate::home) fn status_offline(paths: &Paths) -> Result<crate::api::HomeStatusResult, RpcError> {
    let machines: Vec<Machine> =
        read_state(&paths.state.join("machines.json")).map_err(|err| RpcError::internal(err.to_string()))?;
    status_with(paths, None, &machines)
}

fn status_with(
    paths: &Paths,
    home: Option<&Home>,
    machines: &[Machine],
) -> Result<crate::api::HomeStatusResult, RpcError> {
    use crate::api::{HomeBlockedMember, HomeShadowedMember, HomeStatusResult};
    let shadowed_views =
        |book: Option<&Book>, blocked: &BTreeSet<EndpointId>, seen_removed: &BTreeSet<EndpointId>, own: EndpointId| {
            let Some(book) = book else { return Vec::new() };
            book.members
                .values()
                .filter(|member| {
                    allowed(book, blocked, seen_removed, own, member.key, true)
                        || allowed(book, blocked, seen_removed, own, member.key, false)
                })
                .filter_map(|member| {
                    let id = &member.core.as_ref()?.id;
                    let machine = machines.iter().find(|m| !m.is_home() && &m.id == id)?;
                    Some(HomeShadowedMember { member: member.name.clone(), machine: machine.name.clone() })
                })
                .collect()
        };
    let blocked_views = |keys: &BTreeSet<EndpointId>, book: Option<&Book>| {
        keys.iter()
            .map(|key| HomeBlockedMember {
                key: key.to_string(),
                name: book.and_then(|book| book.members.get(key)).map(|member| member.name.clone()),
            })
            .collect()
    };
    let joined_status = |home_id: EndpointId,
                         address: String,
                         own: EndpointId,
                         book: Option<&Book>,
                         control: &str,
                         blocked_keys: &BTreeSet<EndpointId>,
                         seen_removed: &BTreeSet<EndpointId>| {
        HomeStatusResult {
            joined: true,
            home_id: Some(home_id.to_string()),
            address: Some(address),
            name: book.and_then(|book| book.members.get(&own)).map(|member| member.name.clone()),
            key: Some(own.to_string()),
            control: Some(control.into()),
            control_error: None,
            blocked: blocked_views(blocked_keys, book),
            shadowed: shadowed_views(book, blocked_keys, seen_removed, own),
        }
    };
    if let Some(home) = home {
        let view = home.lock_view();
        let address = view.book.home.as_ref().unwrap_or(&home.addr).server.to_string();
        let control = *home.control.lock().unwrap();
        let mut status = joined_status(
            home.addr.key,
            address,
            home.endpoint.id(),
            Some(&view.book),
            if matches!(control, ControlState::Connected) { "connected" } else { "offline" },
            &view.blocked,
            &view.seen_removed,
        );
        if matches!(control, ControlState::KxMismatch) {
            status.control_error = Some(net::KX_UPDATE.into());
        }
        return Ok(status);
    }
    let blocked_keys: BTreeSet<EndpointId> = read_state(&paths.state.join("home-blocked.json")).unwrap_or_default();
    let local = read_state::<Option<Local>>(&paths.state.join("home-member.json"))
        .map_err(|err| RpcError::internal(err.to_string()))?
        .filter(|local| local.snapshot.is_some());
    let Some(local) = local else {
        return Ok(HomeStatusResult {
            joined: false,
            home_id: None,
            address: None,
            name: None,
            key: None,
            control: None,
            control_error: None,
            blocked: blocked_views(&blocked_keys, None),
            shadowed: Vec::new(),
        });
    };
    let own = SecretKey::from_bytes(&local.key).public();
    let book = local.snapshot.as_ref().unwrap().book.verify(local.home.key).ok();
    let member = book.as_ref().and_then(|book| book.members.get(&own));
    let removed = local.revoked.is_some() || member.is_none() || member.is_some_and(|m| !m.policy.live(clock()));
    let control = if removed { "removed" } else { "offline" };
    Ok(joined_status(
        local.home.key,
        local.home.server.to_string(),
        own,
        book.as_ref(),
        control,
        &blocked_keys,
        &local.seen_removed,
    ))
}

async fn leave_local(paths: &Paths) -> io::Result<crate::api::HomeLeaveResult> {
    if !paths.state.exists() {
        return Ok(crate::api::HomeLeaveResult { left: false, home_notified: None, name: None });
    }
    let _lock =
        join_lock(paths)?.ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "another join is running"))?;
    let member_file = paths.state.join("home-member.json");
    let saved: Option<Local> = read_state(&member_file).ok().flatten();
    let mut home_notified = None;
    let mut name = None;
    if let Some(local) = saved {
        let key = SecretKey::from_bytes(&local.key);
        if let Some(snapshot) = &local.snapshot
            && let Ok(book) = snapshot.book.verify(local.home.key)
            && let Some(member) = book.members.get(&key.public())
        {
            name = Some(member.name.clone());
        }
        if local.revoked.is_some() {
            home_notified = Some(true);
        } else {
            home_notified = Some(service::leave(&local.home, &key).await.is_ok());
        }
    }
    let existed = match std::fs::remove_file(&member_file) {
        Ok(()) => true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    for extra in ["home-blocked.json", "home-udp.json", "home-hints.json"] {
        match std::fs::remove_file(paths.state.join(extra)) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(crate::api::HomeLeaveResult { left: existed, home_notified, name })
}

fn leave_error(err: io::Error) -> RpcError {
    if err.kind() == io::ErrorKind::WouldBlock {
        RpcError::new("unavailable", err.to_string(), "try again shortly")
    } else {
        RpcError::internal(err.to_string())
    }
}

pub(in crate::home) fn leave_offline(paths: &Paths) -> Result<crate::api::HomeLeaveResult, RpcError> {
    service::runtime().map_err(leave_error)?.block_on(leave_local(paths)).map_err(leave_error)
}

pub(crate) async fn leave(core: &Arc<Core>) -> Result<crate::api::HomeLeaveResult, RpcError> {
    let result = leave_local(&core.paths).await.map_err(leave_error)?;
    reload(core).map_err(|err| RpcError::internal(err.to_string()))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while core.home.lock().unwrap().is_some() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    Ok(result)
}

pub(crate) fn reload(core: &Arc<Core>) -> io::Result<()> {
    let mut sender = core.home_enrollment.0.lock().unwrap();
    if let Some(sender) = sender.as_ref() {
        sender.send_replace(());
        return Ok(());
    }
    let path = core.paths.state.join("home-member.json");
    let local = match read_state::<Option<Local>>(&path) {
        Ok(Some(local)) if local.snapshot.is_some() => local,
        missing => {
            crate::remote::forget_home_peers(core, &mut core.lock(), &BTreeSet::new());
            return missing.map(drop);
        }
    };
    let (tx, mut changes) = tokio::sync::watch::channel(());
    *sender = Some(tx);
    let core = core.clone();
    tokio::spawn(async move {
        let mut next = Some(local);
        let mut backoff = Duration::from_secs(1);
        loop {
            if let Some(local) = next.as_mut() {
                match run(&core, local, &mut changes, &mut backoff).await {
                    Ok(RunOutcome::Reload) => backoff = Duration::from_secs(1),
                    Ok(RunOutcome::Stop) => return,
                    Err(err) => {
                        let keep_going = wait_after_error(
                            &core.paths,
                            err,
                            Some(local),
                            &mut backoff,
                            &mut changes,
                            || async {
                                net::wait_network_change().await;
                                tokio::time::sleep(Duration::from_millis(250)).await;
                            },
                            Duration::from_secs(2),
                        )
                        .await;
                        if !keep_going {
                            return;
                        }
                    }
                }
            }
            next = resolve_next_local(&core.paths, next).await;
            if next.is_none() && changes.changed().await.is_err() {
                return;
            }
        }
    });
    Ok(())
}

async fn run(
    core: &Arc<Core>,
    local: &mut Local,
    changes: &mut tokio::sync::watch::Receiver<()>,
    retry_backoff: &mut Duration,
) -> Result<RunOutcome, RunError> {
    let key = SecretKey::from_bytes(&local.key);
    let book = match local.snapshot.as_ref().unwrap().book.verify(local.home.key) {
        Ok(book) => book,
        Err(e) => return Err(RunError::Permanent(e)),
    };
    if let Some(receipt) = &local.revoked {
        if let Err(e) = receipt.verify(local.home.key, key.public(), book.revision) {
            return Err(RunError::Permanent(e));
        }
        return Err(RunError::Permanent(removed_error()));
    }
    let Some(member) = book.members.get(&key.public()).filter(|member| member.policy.live(clock())) else {
        return Err(RunError::Permanent(removed_error()));
    };
    if member.core.as_ref().is_none_or(|info| info.id != core.info.id) {
        return Err(RunError::Permanent(error("Home enrollment does not belong to this core")));
    }
    let port_file = core.paths.state.join("home-udp.json");
    let saved_ports: Ports = match read_state(&port_file) {
        Ok(ports) => ports,
        Err(e) => return Err(RunError::Permanent(e)),
    };
    let binds: Vec<_> = net::binds(&local.home, saved_ports.v4, saved_ports.v6)
        .await
        .into_iter()
        .map(|addr| net::free_port(saved_ports.apply(addr)))
        .collect();
    let blocked = read_state(&core.paths.state.join("home-blocked.json")).map_err(RunError::Permanent)?;
    let alpns = &[CORE_ALPN, SHARED_CORE_ALPN];
    let endpoint = match net::endpoint(key.clone(), alpns, Some(&local.home), &binds).await {
        Ok(ep) => ep,
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            let fallback = net::binds(&local.home, 0, 0).await;
            match net::endpoint(key.clone(), alpns, Some(&local.home), &fallback).await {
                Ok(ep) => ep,
                Err(e) => return Err(startup_error(e)),
            }
        }
        Err(e) => return Err(startup_error(e)),
    };
    let next_ports = Ports::from_bound(&binds, &endpoint.bound_sockets());
    if saved_ports != next_ports {
        let bytes = match serde_json::to_vec(&next_ports) {
            Ok(bytes) => bytes,
            Err(e) => return Err(RunError::Permanent(e.into())),
        };
        if let Err(e) = write_atomic(&port_file, &bytes) {
            return Err(RunError::Transient(e));
        }
    }
    let home = Arc::new(Home {
        addr: local.home.clone(),
        endpoint,
        view: Mutex::new(View { blocked, seen_removed: local.seen_removed.clone(), ..View::default() }),
        link_changed: Default::default(),
        control: Default::default(),
        instance: SecretKey::generate().to_bytes(),
    });
    let mut initial_hints = Hints::default();
    let active_addr = book.home.as_ref().unwrap_or(&local.home);
    merge_hints(&mut initial_hints, &load_hints(&core.paths), &book, active_addr, key.public());
    *core.home.lock().unwrap() = Some(home.clone());
    core.lock().home_id = Some(home.id());
    *retry_backoff = Duration::from_secs(1);
    home.apply(core, book, initial_hints, &local.seen_removed);
    let follow = async {
        let mut backoff = Duration::from_secs(1);
        loop {
            let result = home.control(core, local, &mut backoff).await;
            if result.as_ref().is_err_and(crate::home::was_removed) {
                return Err(RunError::Permanent(result.unwrap_err()));
            }
            if !local.home.same_transport(&home.addr) {
                return Ok(true);
            }
            if result.is_err()
                && let Ok(Some(receipt)) = service::removed(&local.home, &key).await
            {
                home.record_removal(core, local, receipt).await.map_err(RunError::Permanent)?;
                return Err(RunError::Permanent(removed_error()));
            }
            if local.dirty {
                try_persist_local(&core.paths, local).await;
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    };
    let result = tokio::select! {
        result = follow => result,
        result = changes.changed() => Ok(result.is_ok()),
        _ = home.expiry(core) => Err(RunError::Permanent(removed_error())),
        _ = net::watch_network(&home.endpoint) => unreachable!(),
        _ = home.clone().accept(core.clone(), MAX_INCOMING_HANDSHAKES) => Err(RunError::Transient(error("Home endpoint stopped accepting"))),
    };
    *core.home.lock().unwrap() = None;
    core.lock().home_id = None;
    home.apply(core, Book::default(), Hints::default(), &local.seen_removed);
    home.endpoint.close().await;
    result.map(|reload| if reload { RunOutcome::Reload } else { RunOutcome::Stop })
}
