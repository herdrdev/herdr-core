use super::*;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Covered,
    Retry,
    Reload,
    Cut,
}

pub(super) async fn extend(network: &Network, specs: Vec<RelayConfigSpec>, token: &str) -> Decision {
    let mut clients = Vec::new();
    for spec in specs {
        let (Ok(cfg), Ok(client)) = (net::relay_config(&spec), HttpClient::relay(&spec.url, spec.ca_sha256)) else {
            return Decision::Reload;
        };
        let url = cfg.url.clone();
        // New actors use the updated map. iroh 1.5 still caches auth on existing actors.
        network.endpoint.insert_relay(url.clone(), Arc::new(cfg)).await;
        clients.push((url, client));
    }
    for delay in [0, 1, 3] {
        if delay > 0 {
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
        let result = post_all(&clients, token, || {
            network
                .endpoint
                .home_relay_status()
                .get()
                .iter()
                .filter(|s| s.is_connected())
                .map(|s| s.url().clone())
                .collect()
        })
        .await;
        if result != Decision::Retry {
            return result;
        }
    }
    Decision::Reload
}

pub(super) async fn post_all(
    clients: &[(iroh::RelayUrl, HttpClient)],
    token: &str,
    connected_homes: impl FnOnce() -> Vec<iroh::RelayUrl>,
) -> Decision {
    let mut posts = tokio::task::JoinSet::new();
    for (url, client) in clients {
        let (url, client, token) = (url.clone(), client.clone(), token.to_owned());
        posts.spawn(async move { (url, client.renew_ticket(&token).await) });
    }
    let mut covered = BTreeSet::new();
    let mut legacy = false;
    let mut transient = false;
    while let Some(result) = posts.join_next().await {
        match result {
            Ok((url, Ok(count))) => {
                if count > 0 {
                    covered.insert(url);
                }
            }
            Ok((_, Err(ClientError::Cut(_)))) => return Decision::Cut,
            Ok((_, Err(ClientError::NotFound(_)))) => legacy = true,
            _ => transient = true,
        }
    }
    let homes = connected_homes();
    if legacy {
        Decision::Reload
    } else if transient || homes.is_empty() || !homes.iter().all(|url| covered.contains(url)) {
        Decision::Retry
    } else {
        Decision::Covered
    }
}
