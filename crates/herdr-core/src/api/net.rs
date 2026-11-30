//! `net.*`: localhost ports carried as streams (`net.rs`).

use super::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct NetPortParams {
    /// The port on that machine's loopback (127.0.0.1, then ::1).
    pub port: u16,
    /// On another machine (see `hc machine ls`).
    #[arg(long, value_name = "MACHINE")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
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
    /// `http://127.0.0.1:<port>`: the forward, listening here.
    pub url: String,
    /// The port listening on this machine's loopback.
    pub port: u16,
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

pub(super) async fn net_forward(call: Ctx<'_>, p: NetPortParams) -> Result<NetForwardResult, RpcError> {
    let conn = call.conn.ok_or_else(crate::net::needs_framed)?;
    let (id, port) = crate::net::forward(call.core, conn, p.port, p.on.as_deref()).await?;
    Ok(NetForwardResult { id, url: format!("http://127.0.0.1:{port}"), port })
}

pub(super) async fn net_unforward(call: Ctx<'_>, p: NetUnforwardParams) -> Result<Empty, RpcError> {
    crate::net::unforward(call.core, p.id)?;
    Ok(Empty {})
}
