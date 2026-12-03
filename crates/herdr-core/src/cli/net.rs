//! `hc net forward`: a forward lives as long as its connection, so the
//! command holds one open until it is interrupted, like `ssh -L`.

use super::*;
use crate::api::NetForwardParams;
use crate::wire;
use std::io::{BufRead, BufReader, Write};

#[derive(Subcommand)]
pub(super) enum NetCmd {
    /// Serve a port on a machine's loopback here until interrupted: prints its local URL.
    Forward(NetForwardParams),
}

pub(super) fn net(paths: &Paths, action: NetCmd) -> Result<(), RpcError> {
    let NetCmd::Forward(mut p) = action;
    p.caller = crate::client::terminal_id();
    let stream = crate::client::connect_or_start(paths)?;
    let lost = |e: std::io::Error| RpcError::new("unavailable", format!("lost the core: {e}"), "");
    let mut reader = BufReader::new(stream.try_clone().map_err(lost)?);
    let mut writer = stream;
    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"hello\",\"params\":{\"framed\":true}}\n")
        .map_err(lost)?;
    reader.read_line(&mut String::new()).map_err(lost)?;
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "net.forward", "params": p});
    writer.write_all(&wire::encode(0, wire::DATA, req.to_string().as_bytes())).map_err(lost)?;
    let reply = loop {
        match crate::attach::read_frame(&mut reader) {
            Some((0, wire::DATA, payload)) => break serde_json::from_slice::<Value>(&payload).unwrap_or_default(),
            Some(_) => {}
            None => return Err(lost(std::io::ErrorKind::UnexpectedEof.into())),
        }
    };
    if let Some(err) = reply.get("error") {
        return Err(RpcError::from_json(err));
    }
    let result = &reply["result"];
    match std::io::stdout().is_terminal() {
        true => {
            let at = result["url"].as_str().or_else(|| result["socket"].as_str()).unwrap_or_default();
            println!("{at} (until ctrl+c)");
        }
        false => println!("{result}"),
    }
    let _ = std::io::stdout().flush();
    while crate::attach::read_frame(&mut reader).is_some() {}
    Err(RpcError::new("unavailable", "the core went away: the forward ended", ""))
}
