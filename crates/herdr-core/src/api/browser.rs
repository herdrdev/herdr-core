//! `browser.*`: browsers this core hosts (`browser.rs`).

use super::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct BrowserParams {
    /// The browser's id, opaque to hc (a client's pane address): 1 to 256 characters.
    pub id: String,
    /// On another machine (see `hc machine ls`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
    /// Who is calling (`HC_TERMINAL_ID` inside a terminal): stamped on its events as an agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct BrowserOpenParams {
    #[serde(flatten)]
    pub browser: BrowserParams,
    /// The first page: http, https or about:blank (default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct BrowserOpenResult {
    pub id: String,
    pub pid: u32,
    /// False: it was running already.
    pub started: bool,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct BrowserConnectResult {
    /// The stream channel on this connection: NUL-terminated CDP messages both ways, by credit.
    pub channel: u32,
    /// A person is looking through another client right now (it sent FOCUS 1).
    pub focused: bool,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct BrowserListParams {
    /// On another machine (see `hc machine ls`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct BrowserInfo {
    pub id: String,
    pub pid: u32,
    /// Streams open on it.
    pub clients: usize,
    pub focused: bool,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct BrowserListResult {
    pub browsers: Vec<BrowserInfo>,
}

pub(super) async fn browser_open(call: Ctx<'_>, p: BrowserOpenParams) -> Result<BrowserOpenResult, RpcError> {
    crate::browser::open(call.core, &p.browser.id, p.url.as_deref(), p.browser.caller.as_deref()).await
}

pub(super) async fn browser_connect(call: Ctx<'_>, p: BrowserParams) -> Result<BrowserConnectResult, RpcError> {
    let conn = call.conn.ok_or_else(crate::net::needs_framed)?;
    crate::browser::connect(call.core, conn, &p.id, p.caller.as_deref())
}

pub(super) async fn browser_share(call: Ctx<'_>, p: BrowserParams) -> Result<Empty, RpcError> {
    crate::browser::share(call.core, &p.id, p.caller.as_deref())?;
    Ok(Empty {})
}

pub(super) async fn browser_close(call: Ctx<'_>, p: BrowserParams) -> Result<Empty, RpcError> {
    crate::browser::close(call.core, &p.id)?;
    Ok(Empty {})
}

pub(super) async fn browser_list(call: Ctx<'_>, _: BrowserListParams) -> Result<BrowserListResult, RpcError> {
    Ok(crate::browser::list(call.core))
}
