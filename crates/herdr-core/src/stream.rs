//! A single byte stream on a dedicated IPC or QUIC connection.
use crate::{rpc::RpcError, wire};
use serde_json::Value;
use std::io;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

mod bridge;
pub(crate) use bridge::{local, serve};
#[cfg(test)]
mod tests;

pub const FEATURE: &str = "network_stream_v1";
pub const MAX: usize = 32 * 1024;
pub const SETUP: Duration = Duration::from_secs(10);
const LINE: usize = 65536;

pub fn supports(hello: &Value) -> bool {
    hello["features"].as_array().is_some_and(|fs| fs.iter().any(|f| f == FEATURE))
}

pub async fn header(read: &mut (impl AsyncBufRead + Unpin), limit: Duration) -> io::Result<Value> {
    let mut bytes = Vec::new();
    tokio::time::timeout(limit, read.take(LINE as u64).read_until(b'\n', &mut bytes)).await??;
    if bytes.last() != Some(&b'\n') {
        return Err(io::Error::other("missing or oversized stream header"));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

pub async fn line(write: &mut (impl AsyncWrite + Unpin), value: &Value) -> io::Result<()> {
    let bytes = format!("{value}\n");
    if bytes.len() > LINE {
        return Err(io::Error::other("stream header exceeds 64 KiB"));
    }
    write.write_all(bytes.as_bytes()).await
}

#[derive(Debug, PartialEq)]
pub enum Frame {
    Data(u32, Vec<u8>),
    Eof,
    Exit(i32, Vec<u8>),
}

pub async fn frame(read: &mut (impl AsyncRead + Unpin), exec_reply: bool) -> io::Result<Frame> {
    let mut h = [0; wire::HEADER];
    read.read_exact(&mut h).await.map_err(|e| io::Error::other(format!("stream interrupted: {e}")))?;
    let (channel, kind, len) = wire::decode_header(&h).map_err(io::Error::other)?;
    if len > MAX {
        return Err(io::Error::other("stream frame exceeds 32 KiB"));
    }
    let mut bytes = vec![0; len];
    read.read_exact(&mut bytes).await?;
    match (channel, kind) {
        (1, wire::DATA) | (2, wire::DATA) if channel == 1 || exec_reply => Ok(Frame::Data(channel, bytes)),
        (1, wire::CLOSE) if !exec_reply && len == 0 => Ok(Frame::Eof),
        (0, wire::CLOSE) => {
            let value: Value = serde_json::from_slice(&bytes)?;
            if let Some(error) = value.get("error") {
                return Err(io::Error::other(RpcError::from_json(error).message));
            }
            if exec_reply {
                match (value["code"].as_i64(), value["signal"].as_i64()) {
                    (Some(code), None) if value["signal"].is_null() => {
                        return Ok(Frame::Exit(i32::try_from(code).map_err(io::Error::other)?, bytes));
                    }
                    (None, Some(sig @ 1..=127)) if value["code"].is_null() => {
                        return Ok(Frame::Exit(128 + sig as i32, bytes));
                    }
                    _ => {}
                }
            }
            Err(io::Error::other("invalid stream status"))
        }
        _ => Err(io::Error::other("invalid stream frame")),
    }
}

async fn eof(read: &mut (impl AsyncRead + Unpin)) -> io::Result<()> {
    let mut byte = [0];
    match read.read(&mut byte).await? {
        0 => Err(io::Error::other("stream disconnected")),
        _ => Err(io::Error::other("data after EOF")),
    }
}

async fn input(read: &mut (impl AsyncRead + Unpin), mut sink: impl AsyncWrite + Unpin) -> io::Result<()> {
    while let Frame::Data(_, bytes) = frame(read, false).await? {
        if let Err(e) = sink.write_all(&bytes).await {
            // A child may finish reading before it finishes writing.
            if e.kind() == io::ErrorKind::BrokenPipe {
                return std::future::pending().await;
            }
            return Err(e);
        }
    }
    sink.shutdown().await?;
    drop(sink);
    eof(read).await
}

async fn output(mut src: impl AsyncRead + Unpin, write: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
    let mut buf = vec![0; MAX];
    loop {
        let n = src.read(&mut buf).await?;
        if n == 0 {
            return write.write_all(&wire::encode(1, wire::CLOSE, &[])).await;
        }
        write.write_all(&wire::encode(1, wire::DATA, &buf[..n])).await?;
    }
}

/// The first EOF only closes one direction. Keep the other pump alive.
pub async fn tcp(
    socket: tokio::net::TcpStream,
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
) -> io::Result<()> {
    let (reader, mut writer) = socket.into_split();
    let receive = async {
        while let Frame::Data(_, bytes) = frame(read, false).await? {
            writer.write_all(&bytes).await?;
        }
        writer.shutdown().await?;
        Ok::<_, io::Error>(read)
    };
    let send = output(reader, write);
    tokio::pin!(send, receive);
    tokio::select! {
        result = &mut send => {
            result?;
            receive.await.map(|_| ())
        }
        result = &mut receive => {
            let read = result?;
            tokio::select! {
                r = send => r,
                r = eof(read) => r,
            }
        }
    }
}
