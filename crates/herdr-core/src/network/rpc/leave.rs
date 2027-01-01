use super::*;
use crate::network::NetworkLeaveParams;
use client::{AppendOutcome, ClientError};
use std::time::Duration;

const LOCAL_ONLY: &str = "local credentials removed; remote membership and cloud device slots are unchanged (revoke from another admin device with `hc machine rm`)";

enum Departure {
    Offline,
    Local(Option<&'static str>),
    Revoked(Option<chain::ChainEntry>),
}

fn local_departure(view: &View, me: EndpointId, now: u64) -> Result<Option<Departure>, RpcError> {
    let state = &view.state;
    if view.local.equivocation.is_some() {
        return Ok(Some(Departure::Local(Some(LOCAL_ONLY))));
    }
    if view.local.seen_removed.contains(&me) || !state.is_live_member(me, now) {
        return Ok(Some(Departure::Local(None)));
    }
    if !state.is_live_admin(me, now) {
        return Ok(Some(Departure::Local(Some(
            "local credentials removed; this device stays listed in the herd until an admin removes it",
        ))));
    }
    let mut others = state.members.values().filter(|m| m.key != me && m.policy.live(now));
    if others.clone().any(|m| m.admin) {
        return Ok(None);
    }
    if others.next().is_some() {
        return Err(RpcError::new(
            "conflict",
            "this device is the last admin while other devices are still in the herd",
            "make another device an admin first, or pass --local-only to forget this device anyway",
        ));
    }
    let note = matches!(view.local.mode, NetworkMode::Hosted { .. })
        .then_some("local credentials removed; cloud device slot stays until reset or removed from dashboard");
    Ok(Some(Departure::Local(note)))
}

fn unavailable() -> RpcError {
    RpcError::new(
        "unavailable",
        "could not reach the herd to remove this device",
        "try again when online, or pass --local-only to forget credentials on this device only",
    )
}

impl Network {
    async fn self_revoke(&self, core: &Arc<Core>) -> Result<Departure, RpcError> {
        let _writer = self.writer_lock.lock().await;
        let me = self.own_key();
        let op = chain::Op::RevokeMember { target: me };
        let mut retried_transport = false;
        for attempt in 0..=sync::MAX_CAS_RETRIES {
            let (client, entry) = {
                let view = self.lock_view();
                if attempt > 0 && view.state.revoked.contains_key(&me) {
                    return Ok(Departure::Revoked(None));
                }
                if let Some(local) = local_departure(&view, me, clock())? {
                    return Ok(local);
                }
                self.prepare_append(&view, &op).map_err(|_| unavailable())?
            };
            match client.append(&self.identity, &entry).await {
                Ok(AppendOutcome::Committed { rev, head_hash }) => {
                    if rev != entry.rev || head_hash != hex_encode(&entry.entry_hash()) {
                        return Err(unavailable());
                    }
                    return Ok(Departure::Revoked(Some(entry)));
                }
                Ok(AppendOutcome::Conflict { head_rev, missing, has_more, .. }) => {
                    self.resolve_conflict(core, &client, head_rev, missing, has_more)
                        .await
                        .map_err(|_| unavailable())?;
                    if self.lock_view().state.revoked.contains_key(&me) {
                        return Ok(Departure::Revoked(None));
                    }
                }
                Err(ClientError::Transport(_)) if !retried_transport => retried_transport = true,
                Err(ClientError::NotLiveMember(_)) => {
                    return Ok(if attempt > 0 { Departure::Revoked(None) } else { Departure::Local(None) });
                }
                Err(ClientError::Cut(_) | ClientError::Status(403, _)) => {
                    // A lost commit reply can turn a retry into an admin denial.
                    let _ = self.pull_chain_pages(&client, core).await;
                    let view = self.lock_view();
                    if view.state.revoked.contains_key(&me) {
                        return Ok(Departure::Revoked(None));
                    }
                    return local_departure(&view, me, clock())?.ok_or_else(unavailable);
                }
                Err(_) => return Err(unavailable()),
            }
        }
        Err(unavailable())
    }
}

fn leave_local(paths: &Paths, expected: Option<&Network>, departure: Departure) -> io::Result<NetworkLeaveResult> {
    if !paths.state.exists() {
        return Ok(NetworkLeaveResult { left: false, revoked: false, network_id: None, own_key: None, note: None });
    }
    let _lock = store::lock_now(paths)?;
    let saved = store::load_network(paths).ok().flatten();
    if let Some(net) = expected
        && saved.as_ref().is_none_or(|local| net.id() != local.network_id || net.own_key() != local.public_key())
    {
        return Err(io::Error::other("network membership changed during leave"));
    }
    let (network_id, own_key) = match &saved {
        Some(local) => (Some(hex_encode(&local.network_id)), Some(local.public_key().to_string())),
        None => (None, None),
    };
    let deleted_network = store::delete_network(paths)?;
    let deleted_join = store::remove_if_exists(&store::pending_join_path(paths))?;
    let deleted_login = store::remove_if_exists(&store::pending_login_path(paths))?;
    let deleted_claim = store::remove_if_exists(&store::pending_claim_path(paths))?;
    for path in [store::hints_path(paths), store::peer_relays_path(paths), store::udp_path(paths)] {
        store::remove_if_exists(&path)?;
    }
    let left = deleted_network || deleted_join || deleted_login || deleted_claim;
    let (revoked, note) = match departure {
        Departure::Offline => {
            let removed = saved.is_some_and(|local| {
                local.equivocation.is_none()
                    && local.replay().is_ok_and(|state| !state.is_live_member(local.public_key(), clock()))
            });
            (false, (left && !removed).then(|| LOCAL_ONLY.to_owned()))
        }
        Departure::Local(note) => (false, note.filter(|_| left).map(str::to_owned)),
        Departure::Revoked(_) => (true, None),
    };
    Ok(NetworkLeaveResult { left, revoked, network_id, own_key, note })
}

fn leave_rpc_error(err: io::Error) -> RpcError {
    if err.kind() == io::ErrorKind::WouldBlock {
        RpcError::new("unavailable", err.to_string(), "try again shortly")
    } else {
        RpcError::internal(err.to_string())
    }
}

pub(crate) fn leave_offline(paths: &Paths) -> Result<NetworkLeaveResult, RpcError> {
    leave_local(paths, None, Departure::Offline).map_err(leave_rpc_error)
}

pub(crate) async fn leave(core: &Arc<Core>, params: NetworkLeaveParams) -> Result<NetworkLeaveResult, RpcError> {
    let network = core.network().filter(|_| !params.local_only);
    let departure = if let Some(net) = &network {
        let mut departure =
            tokio::time::timeout(Duration::from_secs(8), net.self_revoke(core)).await.map_err(|_| unavailable())??;
        if let Departure::Revoked(entry) = &mut departure
            && let Some(entry) = entry.take()
        {
            // Applying our own revocation would close the links needed for this push.
            let push = net.push_entries_to_peers(vec![entry], None);
            let _ = tokio::time::timeout(Duration::from_secs(3), push).await;
        }
        departure
    } else if params.local_only {
        Departure::Local(Some(LOCAL_ONLY))
    } else {
        Departure::Offline
    };
    let result = leave_local(&core.paths, network.as_deref(), departure).map_err(leave_rpc_error)?;
    core.network_enrollment.clear_invites();
    reload(core).map_err(|e| RpcError::internal(e.to_string()))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while core.network().is_some() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::testing::{Chain, add_op};

    #[tokio::test]
    async fn delayed_leave_preserves_a_new_pending_login() {
        let core = crate::network::testing::TestCore::start("leaving");
        let founder = Identity::generate();
        let net = Chain::new(&founder).network(&founder).await;
        let pending = store::pending_login_path(&core.paths);
        std::fs::create_dir_all(&core.paths.state).unwrap();
        std::fs::write(&pending, b"new login").unwrap();
        assert!(leave_local(&core.paths, Some(&net), Departure::Local(None)).is_err());
        assert_eq!(std::fs::read(pending).unwrap(), b"new login");
    }

    #[test]
    fn expired_peers_do_not_strand_the_last_admin() {
        let founder = Identity::generate();
        let peer = Identity::generate();
        let mut chain = Chain::new(&founder);
        let mut add = add_op(peer.public(), false);
        if let chain::Op::AddMember { expires_at, .. } = &mut add {
            *expires_at = Some(100);
        }
        chain.push(&founder, &add);
        let mut view = chain.view(&founder);
        assert!(local_departure(&view, founder.key(), 99).is_err());
        assert!(matches!(local_departure(&view, founder.key(), 100), Ok(Some(Departure::Local(None)))));
        view.local.mode = NetworkMode::Hosted { cloud_url: "https://cloud.example".into(), relays: vec![] };
        let Ok(Some(Departure::Local(Some(note)))) = local_departure(&view, founder.key(), 100) else {
            panic!("expected local departure");
        };
        assert!(note.contains("cloud device slot"));
        assert!(matches!(local_departure(&view, peer.key(), 100), Ok(Some(Departure::Local(None)))));
    }
}
