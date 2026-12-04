//! The person's grants to agents, per repository, in `grants.json` in the
//! state dir. A file that is missing or unreadable grants nothing.

use crate::git::Grant;
use crate::rpc::RpcError;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

const FILE: &str = "grants.json";
const MAX_REPOS: usize = 1000;
static WRITING: Mutex<()> = Mutex::new(());

type Store = BTreeMap<String, BTreeSet<Grant>>;

fn load(state: &Path) -> Store {
    std::fs::read(state.join(FILE)).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

pub fn get(state: &Path, repo: &str) -> Vec<Grant> {
    load(state).remove(repo).map(|g| g.into_iter().collect()).unwrap_or_default()
}

pub fn set(state: &Path, repo: &str, grants: Vec<Grant>) -> Result<Vec<Grant>, RpcError> {
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut store = load(state);
    let grants: BTreeSet<Grant> = grants.into_iter().collect();
    if grants.is_empty() {
        store.remove(repo);
    } else if !store.contains_key(repo) && store.len() >= MAX_REPOS {
        return Err(RpcError::invalid_params(format!(
            "grants are kept for at most {MAX_REPOS} repositories; take some back first"
        )));
    } else {
        store.insert(repo.to_string(), grants.clone());
    }
    let bytes = serde_json::to_vec(&store).expect("grants serialize");
    crate::paths::write_atomic(&state.join(FILE), &bytes)
        .map_err(|e| RpcError::internal(format!("cannot save grants: {e}")))?;
    Ok(grants.into_iter().collect())
}
