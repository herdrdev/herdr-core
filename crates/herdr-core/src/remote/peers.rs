use crate::runtime::{Core, State};
use serde_json::Value;
use std::io::{self, Write};

/// A core that dialed in, as this core remembers it (kept across restarts).
#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
pub struct Peer {
    /// What it calls itself: its terminals are `name/t3` here.
    pub name: String,
    /// What it calls this core: terminals here are `calls_me/t7` there.
    pub calls_me: String,
    /// What it must hear and couldn't yet (notes for its terminals), oldest first.
    #[serde(default)]
    pub outbox: Vec<Value>,
    /// Only Home membership can keep this reverse route around.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) home: bool,
}

pub(super) fn save_peers(core: &Core, st: &State) {
    let bytes = serde_json::to_vec(&st.peers).expect("peers serialize");
    if let Err(e) = crate::paths::write_atomic(&core.paths.state.join("peers.json"), &bytes) {
        let _ = writeln!(io::stderr(), "core: cannot save peers: {e}");
    }
}

pub(crate) fn forget_home_peers(core: &Core, st: &mut State, permitted: &std::collections::BTreeSet<&str>) {
    let removed: Vec<_> = st
        .peers
        .iter()
        .filter(|(id, peer)| peer.home && !permitted.contains(id.as_str()))
        .map(|(id, _)| id.clone())
        .collect();
    if removed.is_empty() {
        return;
    }
    for id in removed {
        st.peers.remove(&id);
        for (_, line) in st.peer_lines.remove(&id).unwrap_or_default() {
            line.close();
        }
    }
    save_peers(core, st);
}
