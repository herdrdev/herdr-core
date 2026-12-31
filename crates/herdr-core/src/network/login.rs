use super::chain::{
    self, ChainEntry, Identity, LoginClaim, Op, RelayEndpoint, clock, hex_decode_32, hex_encode, random_bytes,
    sha256_hex,
};
use super::client::{ClientError, HttpClient, LoginPollResponse, LoginStartRequest, LoginStartResponse};
use super::net::{self, error};
use super::store::{self, CachedTicket, LocalNetwork, NetworkMode, PendingClaim, PendingLogin};
use super::supervisor::notify_core;
use super::{DEFAULT_PUBLIC_RELAYS, removed_error};
use crate::paths::Paths;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::io;
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct LoginResult {
    pub network_id: String,
    pub own_key: String,
    pub fingerprint: String,
    pub relays: Vec<String>,
    pub ticket_exp: u64,
    pub admin: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct NetworkNewResult {
    pub network_id: String,
    pub own_key: String,
    pub fingerprint: String,
    pub relay_url: String,
    pub claimed: bool,
}

pub(crate) async fn login_hosted(
    paths: &Paths,
    cloud_url: &str,
    name: Option<String>,
    on_code: impl FnOnce(&LoginStartResponse, &str, bool),
) -> io::Result<LoginResult> {
    let login = start_hosted(paths, cloud_url.to_string(), name, true).await?;
    on_code(&login.start, &login.fingerprint(), login.is_reattach);
    let (result, _) = finish_hosted(login, paths, || Ok(())).await?;
    let _ = notify_core(paths);
    Ok(result)
}

pub(super) struct HostedLogin {
    pub(super) start: LoginStartResponse,
    deadline: tokio::time::Instant,
    client: HttpClient,
    identity: Identity,
    expected_net_id: [u8; 32],
    genesis: Option<ChainEntry>,
    is_reattach: bool,
    binding_secret: String,
    pub(super) cloud_url: String,
    name: Option<String>,
}

impl HostedLogin {
    /// Computed here, so comparing it with the browser also catches a cloud that swapped the keys.
    pub(super) fn fingerprint(&self) -> String {
        self.identity.public().pair_id().fingerprint()
    }
}

pub(super) async fn start_hosted(
    paths: &Paths,
    cloud_url: String,
    name: Option<String>,
    allow_reattach: bool,
) -> io::Result<HostedLogin> {
    if let Some(n) = &name {
        crate::addr::check_name(n).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.message))?;
    }
    paths.create_dirs()?;

    let pending_login_path = store::pending_login_path(paths);
    // Hold network.lock only while reading/preparing initial state — never across the browser poll.
    let (identity, expected_net_id, genesis_for_start, is_reattach) = {
        let _lock = store::lock_now(paths)?;
        let existing = store::load_network(paths)?;
        let now = clock();
        let existing_live = existing
            .as_ref()
            .filter(|local| local.replay().is_ok_and(|state| state.is_live_member(local.public_key(), now)));
        if let Some(live) = existing_live {
            if !allow_reattach {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "this session is already enrolled in a herd"));
            }
            match &live.mode {
                NetworkMode::Hosted { cloud_url: current_url, .. } if current_url == &cloud_url => {}
                _ => {
                    return Err(error(
                        "this session is already enrolled in another network; run `hc network leave` first",
                    ));
                }
            }
            // Existing hosted network re-attach (founding OR invited admin): send `genesis: None`
            // and `network_id: Some(hex)` so invited admins don't fail cloud's `genesis.signer == key` check.
            (live.identity.clone(), live.network_id, None, true)
        } else if let Some(pending) =
            store::load_optional::<PendingLogin>(&pending_login_path)?.filter(|p| p.cloud_url == cloud_url)
        {
            let net_id = pending.genesis.network_id;
            (pending.identity, net_id, Some(pending.genesis), false)
        } else {
            let identity = Identity::generate();
            let relays = DEFAULT_PUBLIC_RELAYS
                .iter()
                .map(|url| RelayEndpoint { url: (*url).into(), qad_port: None, ca_sha256: None })
                .collect();
            let op = Op::Genesis {
                version: 1,
                created_at: now,
                founding_admin: identity.key(),
                founding_pq_key: identity.public().pq_key.clone(),
                relays,
                salt: random_bytes::<32>(),
            };
            let genesis = ChainEntry::sign_genesis(&op, &identity)?;
            let net_id = genesis.network_id;
            let pending = PendingLogin {
                identity: identity.clone(),
                cloud_url: cloud_url.to_string(),
                genesis: genesis.clone(),
                created_at: now,
            };
            store::save_secret_json(paths, &pending_login_path, &pending)?;
            (identity, net_id, Some(genesis), false)
        }
    };

    let client = HttpClient::cloud(&cloud_url)?;
    let challenge = client.login_challenge().await?;

    let binding_secret = hex_encode(&random_bytes::<32>());
    let binding_hash = sha256_hex(binding_secret.as_bytes());
    let hostname = crate::platform::hostname();
    let session = crate::paths::session_name().unwrap_or_else(|_| "default".into());
    let display_name = name.clone().unwrap_or_default();
    let expected_net_hex = hex_encode(&expected_net_id);

    let claim = LoginClaim {
        challenge: &challenge,
        hostname: &hostname,
        session: &session,
        name: &display_name,
        binding_hash: &binding_hash,
        network_id: &expected_net_hex,
    };
    let signature = claim.sign(&identity);
    let start_req = LoginStartRequest {
        device: identity.public().clone(),
        challenge,
        signature,
        hostname,
        session,
        name: name.clone(),
        binding: binding_hash,
        genesis: genesis_for_start.clone(),
        network_id: Some(expected_net_hex),
    };
    let start = client.login_start(&start_req).await?;
    let deadline = tokio::time::Instant::now()
        .checked_add(Duration::from_secs(start.expires_in))
        .ok_or_else(|| error("invalid login expiry from cloud"))?;
    Ok(HostedLogin {
        start,
        deadline,
        client,
        identity,
        expected_net_id,
        genesis: genesis_for_start,
        is_reattach,
        binding_secret,
        cloud_url,
        name,
    })
}

pub(super) async fn finish_hosted<G>(
    login: HostedLogin,
    paths: &Paths,
    before_save: impl FnOnce() -> io::Result<G>,
) -> io::Result<(LoginResult, String)> {
    let HostedLogin {
        start,
        deadline,
        client,
        identity,
        expected_net_id,
        genesis,
        is_reattach,
        binding_secret,
        cloud_url,
        name,
    } = login;
    let pending_login_path = store::pending_login_path(paths);
    let poll_interval = Duration::from_secs(start.interval.clamp(1, start.expires_in.max(1)));
    let response = tokio::time::timeout_at(deadline, async {
        loop {
            tokio::time::sleep(poll_interval).await;
            match client.login_poll(&start.device_code, &binding_secret).await? {
                LoginPollResponse::Pending => continue,
                result => return Ok::<_, ClientError>(result),
            }
        }
    })
    .await;
    let (approved_net_hex, relays, ticket, exp) = match response {
        Ok(Ok(LoginPollResponse::Approved { network_id, relays, ticket, exp })) => (network_id, relays, ticket, exp),
        Ok(Err(err)) => return Err(err.into()),
        Ok(Ok(LoginPollResponse::Pending)) => unreachable!("poll continues while pending"),
        rejected => {
            let _guard = before_save()?;
            if !is_reattach {
                let _ = store::remove_if_exists(&pending_login_path);
            }
            let reason = match rejected {
                Ok(Ok(LoginPollResponse::Denied)) => "login denied in browser",
                _ => "login code expired; run `hc login` again",
            };
            return Err(error(reason));
        }
    };

    let approved_net_id = hex_decode_32(&approved_net_hex)?;
    if is_reattach && approved_net_id != expected_net_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cloud approved a different network_id than local enrollment",
        ));
    }
    let mut entries = super::join::fetch_full_chain(&client, &identity, approved_net_id).await?;
    if entries.is_empty()
        && let Some(genesis) = genesis
        && approved_net_id == genesis.network_id
    {
        entries.push(genesis);
    }
    let state = chain::NetworkState::replay(&entries)?;
    if state.network_id != approved_net_id {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "cloud chain network_id mismatch"));
    }
    let own_pub = identity.key();
    if !state.is_live_member(own_pub, clock()) {
        return Err(removed_error());
    }
    if state.identity(own_pub).as_ref() != Some(identity.public()) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "cloud chain has another key for this device"));
    }
    let fingerprint = identity.public().pair_id().fingerprint();

    // Re-acquire lock and re-read fresh network.json so entries appended while polling are preserved.
    let _lock = store::acquire_lock(paths).await?;
    let _guard = before_save()?;
    let fresh_existing = store::load_network(paths)?;
    let mut local = match fresh_existing {
        Some(mut prev) if prev.network_id == approved_net_id && prev.identity == identity => {
            if entries.len() > prev.entries.len() {
                prev.entries = entries;
            }
            prev.mode = NetworkMode::Hosted { cloud_url: cloud_url.to_string(), relays: relays.clone() };
            prev.ticket = Some(CachedTicket { token: ticket, exp });
            prev.relay_cut = false;
            if let Some(n) = name {
                prev.self_name = Some(n);
            }
            prev
        }
        Some(other) if other.replay().is_ok_and(|s| s.is_live_member(other.public_key(), clock())) => {
            return Err(error("another network was enrolled while waiting for login"));
        }
        _ => {
            let mut local = LocalNetwork::new(
                identity,
                approved_net_id,
                NetworkMode::Hosted { cloud_url: cloud_url.to_string(), relays: relays.clone() },
                entries,
            );
            local.ticket = Some(CachedTicket { token: ticket, exp });
            local.self_name = name;
            local
        }
    };
    let clean_host = crate::addr::clean_name(crate::platform::hostname().split('.').next().unwrap_or_default());
    let own_label = local.self_name.clone().unwrap_or(clean_host);
    local.record_first_seen_name(own_pub, &own_label);

    store::save_network(paths, &local)?;
    if !is_reattach {
        let _ = store::remove_if_exists(&pending_login_path);
    }
    Ok((
        LoginResult {
            network_id: approved_net_hex,
            own_key: own_pub.to_string(),
            fingerprint,
            relays,
            ticket_exp: exp,
            admin: state.is_live_admin(own_pub, clock()),
        },
        own_label,
    ))
}

pub(crate) async fn create_self_hosted_network(
    paths: &Paths,
    relay_url: &str,
    ca_sha256: Option<String>,
    qad_port: Option<u16>,
    claim_token: Option<String>,
    name: Option<String>,
) -> io::Result<NetworkNewResult> {
    if let Some(n) = &name {
        crate::addr::check_name(n).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.message))?;
    }
    net::relay_url(relay_url)?;
    let pin = ca_sha256.as_deref().map(hex_decode_32).transpose()?;
    paths.create_dirs()?;

    let pending_claim_path = store::pending_claim_path(paths);
    let (identity, genesis) = {
        let _lock = store::lock_now(paths)?;
        let now = clock();
        if let Some(existing) = store::load_network(paths)?
            && existing.replay().is_ok_and(|state| state.is_live_member(existing.public_key(), now))
        {
            return Err(error("this session is already enrolled in a network; run `hc network leave` first"));
        }

        if let Some(pending) = store::load_optional::<PendingClaim>(&pending_claim_path)?
            .filter(|p| p.mirror_url == relay_url && p.ca_sha256 == ca_sha256)
        {
            (pending.identity, pending.genesis)
        } else {
            let identity = Identity::generate();
            let relay_ep = RelayEndpoint { url: relay_url.to_string(), qad_port, ca_sha256: ca_sha256.clone() };
            let op = Op::Genesis {
                version: 1,
                created_at: now,
                founding_admin: identity.key(),
                founding_pq_key: identity.public().pq_key.clone(),
                relays: vec![relay_ep],
                salt: random_bytes::<32>(),
            };
            let genesis = ChainEntry::sign_genesis(&op, &identity)?;
            if claim_token.is_some() {
                let pending = PendingClaim {
                    identity: identity.clone(),
                    mirror_url: relay_url.to_string(),
                    ca_sha256: ca_sha256.clone(),
                    genesis: genesis.clone(),
                    created_at: now,
                };
                store::save_secret_json(paths, &pending_claim_path, &pending)?;
            }
            (identity, genesis)
        }
    };

    let own_pub = identity.key();
    let fingerprint = identity.public().pair_id().fingerprint();
    let net_id = genesis.network_id;

    let claimed = if let Some(token) = &claim_token {
        let client = HttpClient::relay(relay_url, pin).map_err(io::Error::from)?;
        match client.self_hosted_claim(token, &genesis).await {
            Ok(_) => true,
            Err(err @ ClientError::Conflict(_)) => {
                // On retry after a post-claim crash/timeout, check whether our exact genesis landed.
                match client.chain_page(&identity, net_id, 0, 1).await {
                    Ok(page) if page.entries.first().is_some_and(|e| e.entry_hash() == genesis.entry_hash()) => true,
                    _ => return Err(err.into()),
                }
            }
            Err(err) => return Err(err.into()),
        }
    } else {
        false
    };

    let lock = store::acquire_lock(paths).await?;
    if let Some(existing) = store::load_network(paths)?
        && existing.replay().is_ok_and(|state| state.is_live_member(existing.public_key(), clock()))
    {
        return Err(error("this session is already enrolled in a network; run `hc network leave` first"));
    }

    let mut local = LocalNetwork::new(
        identity,
        net_id,
        NetworkMode::SelfHosted { mirror_url: relay_url.to_string(), ca_sha256 },
        vec![genesis],
    );
    local.self_name = name;
    let clean_host = crate::addr::clean_name(crate::platform::hostname().split('.').next().unwrap_or_default());
    let own_label = local.self_name.clone().unwrap_or(clean_host);
    local.record_first_seen_name(own_pub, &own_label);

    store::save_network(paths, &local)?;
    let _ = store::remove_if_exists(&pending_claim_path);
    let _ = store::remove_if_exists(&store::pending_join_path(paths));
    let _ = store::remove_if_exists(&store::pending_login_path(paths));
    drop(lock);
    let _ = notify_core(paths);

    Ok(NetworkNewResult {
        network_id: hex_encode(&net_id),
        own_key: own_pub.to_string(),
        fingerprint,
        relay_url: relay_url.to_string(),
        claimed,
    })
}
