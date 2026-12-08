use super::super::net::HOME_ALPN;
use super::state::{HINT_FLUSH_INTERVAL, Shared, inbound_names, kick_removed};
use super::*;
use crate::platform::AsyncListener;
use std::sync::Arc;

const MAX_CONTROL_TASKS: usize = 256;
const ACCEPT_LOG_INTERVAL: Duration = Duration::from_secs(5);

struct ErrorLogThrottle {
    last: Option<std::time::Instant>,
    suppressed: u64,
}

impl ErrorLogThrottle {
    fn new() -> Self {
        Self { last: None, suppressed: 0 }
    }

    fn log(&mut self, prefix: &str, err: &io::Error) {
        let now = std::time::Instant::now();
        match self.last {
            Some(prev) if now.saturating_duration_since(prev) < ACCEPT_LOG_INTERVAL => {
                self.suppressed += 1;
            }
            _ => {
                if self.suppressed > 0 {
                    eprintln!("{prefix}: {err} (+{} suppressed)", self.suppressed);
                    self.suppressed = 0;
                } else {
                    eprintln!("{prefix}: {err}");
                }
                self.last = Some(now);
            }
        }
    }
}

pub(super) async fn serve(location: Location, startup_failure: &Path) -> io::Result<()> {
    platform::raise_nofile_limit();
    let interactive_init = std::env::var_os(START_ERROR).is_some();
    platform::tighten_private_dir(&location.state)?;
    platform::tighten_private_dir(location.socket.parent().expect("socket has a parent"))?;
    let _running = lock_file(location.state.join("home.lock"))?;
    if platform::connect(&location.socket).is_ok() {
        return Err(error("another Home is already listening on this socket"));
    }
    let path = location.state.join("home.json");
    let mut state: State = serde_json::from_slice(&std::fs::read(&path)?)?;
    let paths = Paths::from_env()
        .map_err(|e| error(format!("cannot locate member cache for rollback check: {}", e.message)))?;
    let cached = super::super::member::cached_revision(&paths, &state.addr).map_err(|e| {
        error(format!(
            "cannot verify this device's cached Home membership for rollback check: {e} (fix or remove home-member.json, or remove home.json and create a fresh Home)"
        ))
    })?;
    if let Some(cached) = cached
        && state.book.revision < cached
    {
        return Err(error(
            "Home state is older than this device's cached member list; refusing to start a restored backup (run `hc home leave` on this device, remove home.json, and create a fresh Home instead)",
        ));
    }
    let mut save_state = false;
    if state.renewal_due() {
        https::issue_leaf(&mut state)?;
        save_state = true;
    }
    if save_state {
        state::save(&path, &state)?;
    }
    let addr = state.addr.clone();
    let key = SecretKey::from_bytes(&state.key);
    let (tls, leaf) = https::server_tls(&state)?;
    let shared = Arc::new(Shared::new(path, state));
    *shared.waiting.lock().unwrap_or_else(|p| p.into_inner()) = Some(format!("starting on {}", addr.server));
    let term = platform::termination();
    tokio::pin!(term);
    let stop = Arc::new(tokio::sync::Notify::new());
    let mut local = AsyncListener::serve(AsyncListener::bind(&location.socket)?)?;
    let control_task = tokio::spawn({
        let (shared, stop) = (shared.clone(), stop.clone());
        async move {
            let mut tasks = tokio::task::JoinSet::new();
            let mut accept_errors = ErrorLogThrottle::new();
            loop {
                tokio::select! {
                    socket = local.accept() => match socket {
                        Ok((rx, tx)) => {
                            tasks.spawn(local_request(shared.clone(), stop.clone(), rx, tx));
                        }
                        Err(e) => {
                            accept_errors.log("Home: local accept error", &e);
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    },
                    Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
                }
            }
        }
    });
    let local_relay = addr.relay_loopback();
    let bound = {
        let mut backoff = Duration::from_secs(1);
        loop {
            let attempt = async {
                let binds = net::binds_for_home(&addr).await;
                let (http, relay, qad) = https::listen(shared.clone(), &tls, &binds, &addr).await?;
                let endpoint = if addr.relay_off {
                    net::endpoint(key.clone(), &[HOME_ALPN], Some(&addr), &binds).await?
                } else {
                    net::endpoint(key.clone(), &[HOME_ALPN], Some(&local_relay), &[]).await?
                };
                let listeners = http.iter().map(tokio::net::TcpListener::local_addr).collect::<io::Result<Vec<_>>>()?;
                shared.refresh_leaf(&leaf, &listeners).await?;
                Ok::<_, io::Error>((http, relay, qad, endpoint, listeners))
            }
            .await;
            match attempt {
                Ok((http, relay, qad, endpoint, listeners)) => {
                    if let Some(relay) = &relay {
                        let _ = shared.relay.set(relay.clone());
                    }
                    *shared.waiting.lock().unwrap_or_else(|p| p.into_inner()) = None;
                    break Ok(Some((http, relay, qad, endpoint, listeners)));
                }
                Err(err) if !interactive_init && net::is_transient_bind_error(&err) => {
                    let message = format!("waiting for {}: {err}", addr.server);
                    *shared.waiting.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
                    eprintln!("Home: startup bind failed (retrying in {}s): {err}", backoff.as_secs());
                    tokio::select! {
                        _ = stop.notified() => break Ok(None),
                        _ = &mut term => break Ok(None),
                        _ = tokio::time::sleep(backoff) => {
                            backoff = (backoff * 2).min(Duration::from_secs(30));
                        }
                        _ = net::wait_network_change() => {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            backoff = Duration::from_secs(1);
                        }
                    }
                }
                Err(err) => break Err(err),
            }
        }
    };
    let result = match bound {
        Ok(None) => Ok(()),
        Err(err) => {
            let _ = write_secret(startup_failure, err.to_string().as_bytes());
            Err(err)
        }
        Ok(Some((http, relay, _qad, endpoint, listeners))) => {
            let _ = std::fs::remove_file(startup_failure);
            let mut tasks = tokio::task::JoinSet::new();
            let mut https_tasks = tokio::task::JoinSet::new();
            let conn_limit = Arc::new(https::ConnLimit::default());
            let mut accept_delay: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
            let mut https_errors = ErrorLogThrottle::new();
            let expiry = shared.expire_members(relay.as_ref());
            tokio::pin!(expiry);
            let maintenance_task = tokio::spawn({
                let (shared, leaf) = (shared.clone(), leaf.clone());
                async move {
                    let interval = Duration::from_secs(60);
                    let mut certificates = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
                    certificates.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        certificates.tick().await;
                        if let Err(e) = shared.refresh_leaf(&leaf, &listeners).await {
                            eprintln!("Home: cannot renew its certificate: {e}");
                        }
                    }
                }
            });
            let mut hint_tick = tokio::time::interval(HINT_FLUSH_INTERVAL);
            hint_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut http_turn = 0usize;
            let outcome = loop {
                tokio::select! {
                    connection = endpoint.accept(), if tasks.len() < MAX_CONTROL_TASKS => {
                        let Some(connection) = connection else { break Err(error("Home endpoint closed")); };
                        if !net::allows_incoming(&addr, &connection.remote_addr()) {
                            connection.ignore();
                            continue;
                        }
                        let shared = shared.clone();
                        tasks.spawn(async move {
                            if let Ok(conn) = connection.await.inspect_err(net::log_incoming_kx_mismatch) {
                                let removed = shared.control(&conn).await.is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied);
                                if removed {
                                    conn.close(2u32.into(), b"Home membership removed");
                                } else {
                                    conn.close(0u32.into(), b"Home control closed");
                                }
                            }
                        });
                    }
                    _ = async { accept_delay.as_mut().unwrap().await }, if accept_delay.is_some() => {
                        accept_delay = None;
                    }
                    result = https::accept(&http, &mut http_turn), if accept_delay.is_none() && https_tasks.len() < https::MAX_HTTPS_TASKS => match result {
                        Ok((stream, peer_ip)) => {
                            if !addr.allows_ip(peer_ip) {
                                drop(stream);
                                continue;
                            }
                            if let Some(guard) = conn_limit.try_acquire(peer_ip) {
                                https_tasks.spawn(https::connection(
                                    stream,
                                    peer_ip,
                                    guard,
                                    shared.clone(),
                                    relay.clone(),
                                    https::acceptor(&tls),
                                ));
                            }
                        }
                        Err(e) => {
                            https_errors.log("Home: HTTPS accept error", &e);
                            accept_delay = Some(Box::pin(tokio::time::sleep(Duration::from_millis(50))));
                        }
                    },
                    Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
                    Some(_) = https_tasks.join_next(), if !https_tasks.is_empty() => {},
                    _ = &mut expiry => unreachable!(),
                    _ = hint_tick.tick() => shared.flush_hints(),
                    _ = stop.notified() => break Ok(()),
                    _ = &mut term => break Ok(()),
                }
            };
            maintenance_task.abort();
            // Keep the relay and listeners alive while members receive the QUIC close.
            let _ = tokio::time::timeout(Duration::from_secs(3), endpoint.close()).await;
            outcome
        }
    };
    control_task.abort();
    platform::remove_endpoint(&location.socket);
    result
}

async fn local_request(
    shared: Arc<Shared>,
    stop: Arc<tokio::sync::Notify>,
    mut rx: platform::AsyncRead,
    mut tx: platform::AsyncWrite,
) {
    let Ok(Ok(request)) =
        tokio::time::timeout(Duration::from_secs(5), book::read::<Value>(&mut rx, book::MAX_JOIN)).await
    else {
        return;
    };
    let is_stop = request["method"] == "stop";
    let result = tokio::task::spawn_blocking(move || {
        let wait_msg = shared.waiting.lock().unwrap_or_else(|p| p.into_inner()).clone();
        match request["method"].as_str() {
            Some("invite") => {
                if let Some(reason) = wait_msg {
                    return Err(error(format!("Home is running but {reason}")));
                }
                serde_json::from_value(request["args"].clone()).map_err(error).and_then(|args| shared.invite(args))
            }
            Some("invite_list") => Ok(shared.list_invites()),
            Some("invite_cancel") => shared.cancel_invites(request["prefix"].as_str().unwrap_or_default()),
            Some("invite_status") => shared.invite_status(request["id"].as_str().unwrap_or_default()),
            Some("restore_host") => {
                let home = serde_json::from_value(request["home"].clone())?;
                let key = serde_json::from_value(request["key"].clone())?;
                let paths = Paths::from_env().map_err(rpc_io)?;
                Ok(shared.restore_host(&paths, home, key)?.into())
            }
            Some("status") => {
                let snap = shared.read_snapshot();
                let mut out =
                    json!({"version": env!("CARGO_PKG_VERSION"), "listening": snap.addr.server, "pid": std::process::id()});
                if let Some(reason) = wait_msg {
                    out["waiting"] = reason.into();
                }
                Ok(out)
            }
            Some("ls") => {
                let snap = shared.read_snapshot();
                let online = shared.online.lock().unwrap_or_else(|p| p.into_inner());
                let members: Vec<Value> = snap
                    .book
                    .members
                    .values()
                    .map(|member| {
                        let mut entry = serde_json::to_value(member).unwrap_or_default();
                        entry["online"] = online.get(&member.key).is_some_and(|&n| n > 0).into();
                        if let Some(names) = inbound_names(&snap.book, &member.policy) {
                            entry["inbound_names"] = json!(names);
                        }
                        entry
                    })
                    .collect();
                let mut out = json!({"members": members, "recent_joins": snap.recent_joins});
                if let Some(reason) = wait_msg {
                    out["waiting"] = reason.into();
                }
                Ok(out)
            }
            Some("rm") => shared.remove(request["member"].as_str().unwrap_or_default()).map(|key| {
                if let Some(relay) = shared.relay.get() {
                    kick_removed(relay, key);
                }
                json!({"removed": key})
            }),
            Some("stop") => Ok(json!({"stopped": true})),
            Some("access") => {
                let selectors: Vec<String> = serde_json::from_value(request["inbound"].clone()).unwrap_or_default();
                let outbound: Option<Outbound> =
                    serde_json::from_value(request["outbound"].clone()).unwrap_or_default();
                shared.access(request["member"].as_str().unwrap_or_default(), &selectors, outbound)
            }
            _ => Err(error("unknown Home command")),
        }
    })
    .await
    .map_err(error)
    .and_then(|inner| inner);
    let response = match result {
        Ok(value) => json!({"result": value}),
        Err(e) => json!({"error": e.to_string()}),
    };
    let _ = book::write(&mut tx, &response).await;
    if is_stop {
        stop.notify_one();
    }
}
