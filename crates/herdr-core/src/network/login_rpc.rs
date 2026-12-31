use super::client::ClientError;
use super::login::{HostedLogin, finish_hosted, start_hosted};
use crate::rpc::RpcError;
use crate::runtime::Core;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::watch;

#[derive(Deserialize, Serialize, JsonSchema)]
pub struct NetworkLoginStartParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_url: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct NetworkLoginStartResult {
    pub url: String,
    pub user_code: String,
    /// This device's own fingerprint, to compare with the one the browser shows.
    pub fingerprint: String,
    pub expires_in_secs: u64,
}

#[derive(Serialize, JsonSchema)]
pub struct NetworkLoginWaitResult {
    pub network_id: String,
    pub name: String,
    pub cloud_url: String,
}

#[derive(Serialize, JsonSchema)]
pub struct NetworkLoginCancelResult {
    pub cancelled: bool,
}

#[derive(Default)]
pub(crate) struct LoginFlow(Mutex<Option<Attempt>>);

struct Attempt {
    cancel: watch::Sender<bool>,
    login: Option<HostedLogin>,
}

// An RPC dropped during cloud IO owns only its unfinished attempt.
struct ClearAbandonedAttempt<'a> {
    flow: &'a LoginFlow,
    cancel: &'a watch::Sender<bool>,
    armed: bool,
}

impl Drop for ClearAbandonedAttempt<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.flow.lock().take_if(|a| a.cancel.same_channel(self.cancel));
        }
    }
}

impl LoginFlow {
    fn lock(&self) -> MutexGuard<'_, Option<Attempt>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) async fn start(
        &self,
        core: &Core,
        params: NetworkLoginStartParams,
    ) -> Result<NetworkLoginStartResult, RpcError> {
        let cloud_url = match params.cloud_url {
            Some(url) => url,
            None => crate::config::load(&core.paths.config)?.cloud_url(),
        };
        let (cancel, mut cancelled) = watch::channel(false);
        if let Some(previous) = self.lock().replace(Attempt { cancel: cancel.clone(), login: None }) {
            previous.cancel.send_replace(true);
        }

        let mut cleanup = ClearAbandonedAttempt { flow: self, cancel: &cancel, armed: true };
        let login = tokio::select! {
            biased;
            _ = cancelled.wait_for(|&cancelled| cancelled) => return Err(cancelled_error()),
            login = start_hosted(&core.paths, cloud_url, params.name, false) => login,
        };
        let mut active = self.lock();
        let attempt = active.as_mut().filter(|a| a.cancel.same_channel(&cancel)).ok_or_else(cancelled_error)?;
        let login = login.map_err(login_error)?;
        let result = NetworkLoginStartResult {
            url: login.start.url.clone(),
            user_code: login.start.user_code.clone(),
            fingerprint: login.fingerprint(),
            expires_in_secs: login.start.expires_in,
        };
        attempt.login = Some(login);
        cleanup.armed = false;
        Ok(result)
    }

    pub(crate) async fn wait(&self, core: &Arc<Core>) -> Result<NetworkLoginWaitResult, RpcError> {
        let (cloud_url, login, cancel) = {
            let mut active = self.lock();
            let attempt = active
                .as_mut()
                .ok_or_else(|| RpcError::new("not_found", "there is no pending login", "start a login first"))?;
            let login = attempt
                .login
                .take()
                .ok_or_else(|| RpcError::new("conflict", "a login start or wait is already running", ""))?;
            (login.cloud_url.clone(), login, attempt.cancel.clone())
        };
        let _cleanup = ClearAbandonedAttempt { flow: self, cancel: &cancel, armed: true };
        let mut cancelled = cancel.subscribe();
        let result = tokio::select! {
            biased;
            _ = cancelled.wait_for(|&cancelled| cancelled) => return Err(cancelled_error()),
            result = finish_hosted(login, &core.paths, || {
                // Order cancel and replacement against the last synchronous save.
                let mut active = self.lock();
                active.take_if(|attempt| attempt.cancel.same_channel(&cancel))
                    .ok_or_else(|| io::Error::new(io::ErrorKind::Interrupted, "login cancelled"))?;
                Ok(active)
            }) => result,
        };
        let (result, name) = result.map_err(login_error)?;
        super::reload(core).map_err(|e| RpcError::internal(e.to_string()))?;
        Ok(NetworkLoginWaitResult { network_id: result.network_id, name, cloud_url })
    }

    pub(crate) fn cancel(&self) -> NetworkLoginCancelResult {
        let cancelled = self.lock().take().is_some_and(|attempt| {
            attempt.cancel.send_replace(true);
            true
        });
        NetworkLoginCancelResult { cancelled }
    }
}

fn cancelled_error() -> RpcError {
    RpcError::new("cancelled", "login cancelled", "")
}

fn login_error(err: io::Error) -> RpcError {
    if matches!(err.get_ref().and_then(|e| e.downcast_ref::<ClientError>()), Some(ClientError::Conflict(_))) {
        return RpcError::new(
            "conflict",
            "This account already has a herd.",
            "Create an invite on an existing herd device, then use it to join this device.",
        );
    }
    match err.kind() {
        io::ErrorKind::AlreadyExists => RpcError::new("conflict", err.to_string(), "leave the current herd first"),
        io::ErrorKind::InvalidInput => RpcError::invalid_params(err.to_string()),
        io::ErrorKind::Interrupted => cancelled_error(),
        io::ErrorKind::PermissionDenied => RpcError::new("denied", err.to_string(), ""),
        _ => RpcError::new("unavailable", err.to_string(), ""),
    }
}
