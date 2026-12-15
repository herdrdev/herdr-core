use crate::{
    client,
    paths::Paths,
    platform,
    rpc::RpcError,
    stream::{self, Frame},
    wire,
};
use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

pub(super) fn ports(value: &str) -> Result<(u16, u16), String> {
    let (local, remote) = value.split_once(':').unwrap_or((value, value));
    let port = |s: &str| {
        s.parse::<u16>()
            .ok()
            .filter(|v| *v != 0 && s.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| "ports must be 1-65535".to_string())
    };
    Ok((port(local)?, port(remote)?))
}

pub(super) fn run(work: impl Future<Output = io::Result<i32>>) -> ! {
    let result = tokio::runtime::Builder::new_current_thread().enable_all().build().and_then(|rt| {
        let result = rt.block_on(async {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => Ok(130),
                result = work => result,
            }
        });
        rt.shutdown_background();
        result
    });
    std::process::exit(result.unwrap_or_else(|e| {
        eprintln!("hc: {e}");
        1
    }))
}

fn rpc_error(e: RpcError) -> io::Error {
    if e.hint.is_empty() {
        io::Error::other(e.message)
    } else {
        io::Error::other(format!("{}\nhint: {}", e.message, e.hint))
    }
}

async fn start(paths: Paths) -> io::Result<platform::Stream> {
    tokio::task::spawn_blocking(move || client::connect_or_start(&paths).map_err(rpc_error))
        .await
        .map_err(io::Error::other)?
}

async fn upgrade(
    socket: platform::Stream,
    method: &str,
    params: Value,
) -> io::Result<(impl AsyncRead + Unpin, impl AsyncWrite + Unpin, Value)> {
    let (r, mut write) = socket.into_async()?;
    let mut read = BufReader::new(r);
    for (id, method, params) in [(1, "hello", json!({})), (2, method, params)] {
        stream::line(&mut write, &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).await?;
        let reply = stream::header(&mut read, stream::SETUP + Duration::from_secs(2)).await?;
        if let Some(e) = reply.get("error") {
            return Err(rpc_error(RpcError::from_json(e)));
        }
        if id == 1 {
            if !stream::supports(&reply["result"]) {
                return Err(io::Error::other("update the local Core for network streams"));
            }
        } else if reply["result"]["ready"] == true {
            return Ok((read, write, reply["result"].clone()));
        }
    }
    Err(io::Error::other("stream not ready"))
}

pub(super) async fn forward(paths: Paths, on: String, (local, remote): (u16, u16)) -> io::Result<i32> {
    use tokio::io::AsyncReadExt;
    let endpoint = paths.socket.clone();
    let (mut watch, _watch_writer, ready) = upgrade(start(paths).await?, "stream.check", json!({"on":on})).await?;
    let session = ready["session"].as_str().ok_or_else(|| io::Error::other("missing session"))?;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, local)).await?;
    eprintln!("127.0.0.1:{local} -> {on}:{remote}");
    let mut jobs = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = watch.read_u8() => return Err(io::Error::other("network stream session ended")),
            Some(done) = jobs.join_next(), if !jobs.is_empty() => {
                if let Err(e) = done.map_err(io::Error::other)? {
                    eprintln!("hc forward: {e}");
                }
            }
            accepted = listener.accept() => {
                let socket = match accepted {
                    Ok((socket, _)) => socket,
                    Err(e) => {
                        eprintln!("hc forward: accept: {e}");
                        // Back off on persistent failures such as EMFILE and ENFILE.
                        if !matches!(e.kind(), io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted) {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        continue;
                    }
                };
                if jobs.len() >= 32 {
                    eprintln!("hc forward: too many connections");
                    continue;
                }
                let endpoint = endpoint.clone();
                let params = json!({"on":on,"kind":"tcp","port":remote,"session":session});
                jobs.spawn(async move {
                    let ipc = tokio::task::spawn_blocking(move || platform::connect(&endpoint))
                        .await.map_err(io::Error::other)??;
                    let (mut read, mut write, _) = upgrade(ipc, "stream.open", params).await?;
                    stream::tcp(socket, &mut read, &mut write).await
                });
            }
        }
    }
}

pub(super) async fn command(paths: Paths, on: String, cwd: Option<String>, argv: Vec<String>) -> io::Result<i32> {
    let mut params = json!({"on":on,"cwd":cwd,"kind":"exec"});
    if let Some(line) = super::shell_line(&argv) {
        params["line"] = line.into()
    } else {
        params["argv"] = argv.into()
    }
    let (mut read, mut write, _) = upgrade(start(paths).await?, "stream.open", params).await?;
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    // A terminal read can stay blocked after the remote process exits.
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut buf = vec![0; stream::MAX];
        loop {
            let n = match stdin.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => n,
                Err(e) => {
                    let _ = sender.blocking_send(Err(e));
                    return;
                }
            };
            if sender.blocking_send(Ok(wire::encode(1, wire::DATA, &buf[..n]))).is_err() {
                return;
            }
        }
    });
    let send = async {
        while let Some(bytes) = receiver.recv().await {
            write.write_all(&bytes?).await?
        }
        write.write_all(&wire::encode(1, wire::CLOSE, &[])).await?;
        std::future::pending::<io::Result<i32>>().await
    };
    let receive = async {
        loop {
            match stream::frame(&mut read, true).await? {
                Frame::Data(channel, bytes) => {
                    let result = tokio::task::spawn_blocking(move || {
                        if channel == 1 {
                            let mut out = io::stdout().lock();
                            out.write_all(&bytes)?;
                            out.flush()
                        } else {
                            io::stderr().write_all(&bytes)
                        }
                    })
                    .await
                    .map_err(io::Error::other)?;
                    if result.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::BrokenPipe) {
                        return Ok(141);
                    }
                    result?;
                }
                Frame::Exit(code, _) => return Ok(code),
                Frame::Eof => return Err(io::Error::other("missing exit status")),
            }
        }
    };
    tokio::pin!(receive);
    tokio::select! {
        biased;
        result = &mut receive => result,
        result = send => match result {
            Err(e) if matches!(e.kind(),io::ErrorKind::BrokenPipe|io::ErrorKind::ConnectionReset) => receive.await,
            other => other,
        }
    }
}

#[test]
fn forward_port_pairs() {
    assert_eq!(ports("1").unwrap(), (1, 1));
    assert_eq!(ports("42:65535").unwrap(), (42, 65535));
    for bad in ["0", "1:0", "65536", ":80", "1:2:3", "localhost:80", "+1"] {
        assert!(ports(bad).is_err())
    }
}
