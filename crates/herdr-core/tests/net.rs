#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::framed::Framed;
use common::*;
use herdr_core::wire;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

/// A loopback server that answers each connection with `greeting`, then echoes what it reads.
fn server(greeting: Vec<u8>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let greeting = greeting.clone();
            std::thread::spawn(move || {
                stream.write_all(&greeting).unwrap();
                let mut buf = [0u8; 4096];
                while let Ok(n @ 1..) = stream.read(&mut buf) {
                    if stream.write_all(&buf[..n]).is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

/// Reads stream bytes on `channel` until `want` bytes came, granting credit as it goes.
fn take(f: &mut Framed, channel: u32, want: usize) -> Vec<u8> {
    let mut got = Vec::new();
    while got.len() < want {
        let (ch, kind, payload) = f.read(Duration::from_secs(10)).expect("stream bytes");
        if ch != channel || kind == wire::CREDIT {
            continue;
        }
        assert_eq!(kind, wire::DATA, "the stream ended after {} of {want} bytes", got.len());
        f.send(channel, wire::CREDIT, &(payload.len() as u32).to_le_bytes());
        got.extend(payload);
    }
    got
}

/// The machine's owner lists the ports others may reach (`forward_ports`).
fn allow(s: &Session, ports: &[u16], extra: &str) {
    let list = ports.iter().map(u16::to_string).collect::<Vec<_>>().join(", ");
    let dir = s.root.join("config/herdr-core");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), format!("forward_ports = [{list}]\n{extra}")).unwrap();
}

fn error_kind(reply: &Value) -> &str {
    reply["error"]["data"]["kind"].as_str().unwrap_or_default()
}

#[test]
fn a_port_here_is_carried_both_ways_past_one_credit_window() {
    let s = Session::new();
    let greeting = vec![b'g'; wire::WINDOW * 3];
    let port = server(greeting.clone());
    allow(&s, &[port], "");
    let mut f = Framed::open(&s);
    let reply = f.call("net.connect", json!({"port": port}));
    let channel = reply["result"]["channel"].as_u64().expect("a channel") as u32;
    assert_eq!(take(&mut f, channel, greeting.len()), greeting, "every byte, in order");
    f.send(channel, wire::DATA, b"ping");
    assert_eq!(take(&mut f, channel, 4), b"ping");
}

#[test]
fn a_port_nobody_listens_on_is_not_found_and_port_zero_is_refused() {
    let s = Session::new();
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    allow(&s, &[closed], "");
    let mut f = Framed::open(&s);
    assert_eq!(error_kind(&f.call("net.connect", json!({"port": closed}))), "not_found");
    assert_eq!(error_kind(&f.call("net.connect", json!({"port": 0}))), "invalid_params");
    let hello = f.call("hello", json!({}));
    assert!(hello["result"]["features"].as_array().unwrap().contains(&json!("net")), "{hello}");
}

#[test]
fn a_forward_serves_another_machines_port_until_it_is_given_up() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "can@rohan"]);
    let body = vec![b'x'; 1 << 20];
    let port = server(body.clone());
    allow(&rohan, &[port], "");

    let mut f = Framed::open(&s);
    let forward = f.call("net.forward", json!({"port": port, "on": "rohan"}))["result"].clone();
    let url = forward["url"].as_str().unwrap_or_else(|| panic!("a url: {forward}")).to_string();
    let local = forward["port"].as_u64().unwrap() as u16;
    assert_eq!(url, format!("http://127.0.0.1:{local}"));

    let mut stream = TcpStream::connect(("127.0.0.1", local)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut got = vec![0; body.len()];
    stream.read_exact(&mut got).unwrap();
    assert!(got == body, "the remote port's bytes, unchanged");
    stream.write_all(b"back").unwrap();
    let mut echo = [0u8; 4];
    stream.read_exact(&mut echo).unwrap();
    assert_eq!(&echo, b"back");

    let gone = f.call("net.unforward", json!({"id": forward["id"]}));
    assert!(gone.get("error").is_none(), "{gone}");
    wait_until("the forward stops listening", || TcpStream::connect(("127.0.0.1", local)).is_err());
    assert_eq!(error_kind(&f.call("net.unforward", json!({"id": forward["id"]}))), "not_found");

    // A forward lives as long as the connection that asked for it.
    let again = f.call("net.forward", json!({"port": port, "on": "rohan"}))["result"]["port"].as_u64().unwrap() as u16;
    assert!(TcpStream::connect(("127.0.0.1", again)).is_ok());
    drop(f);
    wait_until("the forward ends with its connection", || TcpStream::connect(("127.0.0.1", again)).is_err());
}

#[test]
fn a_port_its_machine_did_not_list_is_refused_and_named() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "can@rohan"]);
    let port = server(b"secret".to_vec());
    let mut f = Framed::open(&s);
    let refused = f.call("net.connect", json!({"port": port, "on": "rohan"}));
    assert_eq!(error_kind(&refused), "not_allowed", "nothing is reachable until rohan lists it: {refused}");
    assert!(refused["error"]["data"]["hint"].as_str().unwrap().contains("forward_ports"), "{refused}");
    let forward = f.call("net.forward", json!({"port": port, "on": "rohan"}))["result"]["port"].as_u64().unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", forward as u16)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut got = Vec::new();
    let _ = stream.read_to_end(&mut got);
    assert!(got.is_empty(), "a forward to an unlisted port carries nothing");
}

#[test]
fn a_lost_line_closes_the_forward_listening_here() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "can@rohan"]);
    let port = server(b"hi".to_vec());
    allow(&rohan, &[port], "");
    let mut f = Framed::open(&s);
    let local = f.call("net.forward", json!({"port": port, "on": "rohan"}))["result"]["port"].as_u64().unwrap() as u16;
    assert!(TcpStream::connect(("127.0.0.1", local)).is_ok());
    rohan.hc(&["server", "stop"]);
    wait_until("the forward stops listening", || TcpStream::connect(("127.0.0.1", local)).is_err());
    let list = f.call("net.unforward", json!({"id": 1}));
    assert_eq!(error_kind(&list), "not_found", "it ended with the line: {list}");
}

#[test]
fn a_private_forward_listens_on_a_socket_only_this_account_opens() {
    use std::os::unix::fs::PermissionsExt;
    let s = Session::new();
    let port = server(b"hello".to_vec());
    allow(&s, &[port], "shared_host = true\n");
    let mut f = Framed::open(&s);
    let tcp = f.call("net.forward", json!({"port": port, "private": true}));
    assert_eq!(error_kind(&tcp), "shared_host", "no 127.0.0.1 listener on a shared host when asked: {tcp}");
    let forward = f.call("net.forward", json!({"port": port, "private": true, "socket": true}))["result"].clone();
    let path = forward["socket"].as_str().unwrap_or_else(|| panic!("a socket: {forward}")).to_string();
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    let mut stream = std::os::unix::net::UnixStream::connect(&path).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut got = [0u8; 5];
    stream.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"hello");
    f.call("net.unforward", json!({"id": forward["id"]}));
    wait_until("the socket is removed", || !std::path::Path::new(&path).exists());
}
