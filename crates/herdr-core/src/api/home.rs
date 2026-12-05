use super::*;
use crate::home::HomeCmd;
use serde::de::DeserializeOwned;

async fn local<T: DeserializeOwned + Send + 'static>(
    core: Ctx<'_>,
    f: impl FnOnce(&crate::paths::Paths) -> Result<serde_json::Value, RpcError> + Send + 'static,
) -> Result<T, RpcError> {
    if from_afar(core) {
        return Err(RpcError::new("denied", "manage Home from this core's console", ""));
    }
    let core = core.core.clone();
    blocking(move || serde_json::from_value(f(&core.paths)?).map_err(|e| RpcError::internal(e.to_string()))).await
}

pub(super) async fn home_init(core: Ctx<'_>, p: HomeInitParams) -> Result<HomeInitResult, RpcError> {
    local(core, move |paths| crate::home::run(paths, HomeCmd::Init(p))).await
}

pub(super) async fn home_stop(core: Ctx<'_>, _: Empty) -> Result<HomeStopResult, RpcError> {
    local(core, move |paths| crate::home::run(paths, HomeCmd::Stop)).await
}

pub(super) async fn home_invite(core: Ctx<'_>, p: HomeInviteParams) -> Result<HomeInviteResult, RpcError> {
    local(core, move |paths| crate::home::run(paths, HomeCmd::Invite(p))).await
}

pub(super) async fn home_add(core: Ctx<'_>, p: HomeAddParams) -> Result<HomeAddResult, RpcError> {
    local(core, move |paths| crate::home::run(paths, HomeCmd::Add(p))).await
}

pub(super) async fn home_list(core: Ctx<'_>, _: Empty) -> Result<HomeListResult, RpcError> {
    local(core, move |paths| crate::home::run(paths, HomeCmd::Ls)).await
}

pub(super) async fn home_rm(core: Ctx<'_>, p: HomeMemberParams) -> Result<HomeRemoveResult, RpcError> {
    local(core, move |paths| crate::home::run(paths, HomeCmd::Rm(p))).await
}

pub(super) async fn home_access(core: Ctx<'_>, p: HomeAccessParams) -> Result<HomeAccessResult, RpcError> {
    local(core, move |paths| crate::home::run(paths, HomeCmd::Access(p))).await
}

pub(super) async fn home_join(core: Ctx<'_>, p: HomeJoinParams) -> Result<HomeJoinResult, RpcError> {
    local(core, move |paths| crate::home::join(paths, p).map_err(crate::home::home_error)).await
}
