//! Each shared connection admits independent headers, control lines and data streams.
use super::{Network, Peer, verified::VerifiedConn};
use crate::{api::CoreInfo, runtime::Core, server, stream};
use iroh::endpoint::{RecvStream, SendStream};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tokio::io::BufReader;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

#[derive(Default)]
struct Current {
    sequence: u64,
    line: Option<(Peer, Option<CoreInfo>)>,
}

impl Current {
    fn install(&mut self, sequence: u64, peer: &Peer, identity: Option<CoreInfo>) -> bool {
        // An earlier accepted hello may have finished reading later, and a
        // concurrent client-only hello must not replace a bound core line.
        if sequence <= self.sequence
            || !peer.trusted()
            || (identity.is_none() && self.line.as_ref().is_some_and(|(_, id)| id.is_some()))
        {
            return false;
        }
        self.sequence = sequence;
        if let Some((old, _)) = self.line.replace((peer.clone(), identity)) {
            old.finish();
        }
        true
    }

    fn lookup(&self, session: &str) -> Option<(Peer, CoreInfo)> {
        let (peer, id) = self.line.as_ref()?;
        if peer.session.as_deref() != Some(session) || !peer.trusted() {
            return None;
        }
        Some((peer.clone(), id.clone()?))
    }
}

struct Header {
    sequence: u64,
    message: Value,
    read: BufReader<RecvStream>,
    tx: SendStream,
}

impl Header {
    async fn read(sequence: u64, mut tx: SendStream, rx: RecvStream) -> Option<Self> {
        let mut read = BufReader::new(rx);
        match stream::header(&mut read, std::time::Duration::from_secs(5)).await {
            Ok(message) => Some(Self { sequence, message, read, tx }),
            Err(_) => {
                let _ = tx.reset(1u32.into());
                None
            }
        }
    }

    async fn control(mut self, core: Arc<Core>, mut peer: Peer, known: Option<CoreInfo>, current: Arc<Mutex<Current>>) {
        let hello = server::network_hello(&core, &peer, known.as_ref(), self.message, &mut self.tx).await;
        let Ok((params, mut reply, identity)) = hello else { return };
        if identity.is_some() {
            peer.session = Some(crate::platform::random_hex());
            reply["result"]["stream_session"] = serde_json::json!(peer.session);
        }
        if !current.lock().unwrap().install(self.sequence, &peer, identity) {
            return;
        }
        if stream::line(&mut self.tx, &reply).await.is_ok() {
            let _ = server::framed_connection(core, Some(&peer), params, self.read, self.tx).await;
        }
        peer.finish();
    }
}

impl Network {
    pub(super) async fn serve_shared(self: Arc<Self>, core: Arc<Core>, conn: VerifiedConn) {
        let mut headers = JoinSet::<Option<Header>>::new();
        let mut tasks = JoinSet::new();
        let controls = Arc::new(Semaphore::new(2));
        let current = Arc::new(Mutex::new(Current::default()));
        let mut sequence = 0;
        loop {
            let mut header = tokio::select! {
                biased;
                _ = tasks.join_next(), if !tasks.is_empty() => continue,
                result = headers.join_next(), if !headers.is_empty() => match result {
                    Some(Ok(Some(header))) => header,
                    _ => continue,
                },
                accepted = conn.accept_bi() => {
                    let Ok((mut tx, rx)) = accepted else { break };
                    if headers.len() >= 8 {
                        let _ = tx.reset(1u32.into());
                        continue;
                    }
                    sequence += 1;
                    headers.spawn(Header::read(sequence, tx, rx));
                    continue;
                }
            };
            let core = core.clone();
            if header.message["stream"] == 1 {
                let line = header.message["session"].as_str().and_then(|s| current.lock().unwrap().lookup(s));
                let Some((peer, identity)) = line else {
                    tasks.spawn(async move {
                        let err = crate::rpc::RpcError::new("unavailable", "no stream session", "");
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            stream::line(&mut header.tx, &serde_json::json!({"error": err.to_json()})),
                        )
                        .await;
                        let _ = header.tx.finish();
                    });
                    continue;
                };
                tasks.spawn(stream::serve(core, peer, identity, header.message, header.read, header.tx));
            } else if header.message["method"] == "hello" {
                let Ok(slot) = controls.clone().try_acquire_owned() else {
                    let _ = header.tx.reset(1u32.into());
                    continue;
                };
                let Ok(peer) = self.keep(conn.clone(), false) else { continue };
                let known = self.lock_view().peer_cores.get(&conn.remote_id()).cloned();
                let current = current.clone();
                tasks.spawn(async move {
                    let _slot = slot;
                    header.control(core, peer, known, current).await;
                });
            } else {
                let _ = header.tx.reset(1u32.into());
            }
        }
        while tasks.join_next().await.is_some() {}
    }
}
