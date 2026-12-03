//! `net.*`: localhost ports carried as streams (`net.rs`).

use super::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct NetPortParams {
    /// The port on that machine's loopback (127.0.0.1, then ::1); it must be in that machine's forward_ports.
    pub port: u16,
    /// On another machine (see `hc machine ls`).
    #[arg(long, value_name = "MACHINE")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct NetForwardParams {
    #[command(flatten)]
    #[serde(flatten)]
    pub at: NetPortParams,
    /// Listen on a socket only this account can open (mode 0600) instead of 127.0.0.1.
    #[arg(long)]
    #[serde(default)]
    pub socket: bool,
    /// Refuse a 127.0.0.1 listener on a machine whose config sets shared_host.
    #[arg(long)]
    #[serde(default)]
    pub private: bool,
    /// Who is asking (`HC_TERMINAL_ID` inside a terminal), for the log.
    #[arg(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct NetConnectResult {
    /// The stream channel on this connection: the port's bytes both ways, by credit.
    pub channel: u32,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct NetForwardResult {
    /// For net.unforward.
    pub id: u32,
    /// `http://127.0.0.1:<port>`: the forward on this machine's loopback (none with `socket`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// The private socket the forward listens on (with `socket`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct NetUnforwardParams {
    pub id: u32,
}

pub(super) async fn net_connect(call: Ctx<'_>, p: NetPortParams) -> Result<NetConnectResult, RpcError> {
    let conn = call.conn.ok_or_else(crate::net::needs_framed)?;
    let channel = crate::net::connect(call.core, conn, p.port).await?;
    Ok(NetConnectResult { channel })
}

pub(super) async fn net_forward(call: Ctx<'_>, p: NetForwardParams) -> Result<NetForwardResult, RpcError> {
    let conn = call.conn.ok_or_else(crate::net::needs_framed)?;
    crate::net::forward(call.core, conn, p).await
}

pub(super) async fn net_unforward(call: Ctx<'_>, p: NetUnforwardParams) -> Result<Empty, RpcError> {
    crate::net::unforward(call.core, p.id)?;
    Ok(Empty {})
}
