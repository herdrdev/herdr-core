use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::Stdio;

#[test]
fn streams_share_a_live_terminal_line() {
    let rt = TestRuntime::new();
    let relay = SelfHostedRelay::start(&rt.handle());
    let a = Session::new();
    let b = Session::new();
    a.json(&[
        "network",
        "new",
        "--relay",
        &relay.url,
        "--ca-sha256",
        &relay.ca_sha256,
        "--claim",
        &relay.claim_token,
        "--name",
        "box-a",
    ]);
    a.json(&["server", "status"]);
    wait_until("mirror", || a.json(&["network", "status"])["sync_state"] == "connected");
    let invite = a.json(&["invite", "--outbound", "off"]);
    b.json(&["join", invite["token"].as_str().unwrap(), "--name", "box-b"]);
    b.json(&["server", "status"]);
    wait_connected(&a, "box-b");
    let mut rpc = a.connect();
    let list = rpc.call(1, "machine.list", json!({}));
    let row = &list["result"]["machines"][0];
    let net = row["target"].as_str().unwrap();
    assert_ne!(row["id"], net);
    assert_eq!(row["route_id"], net);
    let core = format!("core:{}", row["id"].as_str().unwrap());
    for on in [net, &core] {
        assert_eq!(exec_stdout(&a, on, &["echo", "ok"]).trim(), "ok");
        assert_eq!(a.hc(&["stream", "--on", on, "echo", "ok"]).stdout, b"ok\n");
    }
    let write = rpc.call(2, "file.write", json!({"on":net,"path":"example","data":STANDARD.encode("old")}));
    assert!(write["error"].is_null(), "{write}");
    let edit = rpc.call(3, "file.edit", json!({"on":core,"path":"example","edits":[{"old":"old","new":"new"}]}));
    assert!(edit["error"].is_null(), "{edit}");
    assert_eq!(rpc.call(4, "file.read", json!({"on":net,"path":"example"}))["result"]["text"], "new");
    assert_eq!(std::fs::read_to_string(b.root.join("example")).unwrap(), "new");
    let set = rpc.call(5, "doc.set", json!({"on":net,"name":"example","value":42,"version":0}));
    assert_eq!(set["result"]["version"], 1, "{set}");
    assert_eq!(rpc.call(6, "doc.get", json!({"on":core,"name":"example"}))["result"]["value"], 42);
    assert_eq!(b.hc(&["stream", "--on", "box-a", "true"]).status.code(), Some(1));
    let mut plain = a.connect();
    let hello = plain.call(1, "hello", json!({}));
    assert!(hello["result"].get("stream_session").is_none());
    let stale = plain.call(2, "stream.open", json!({"kind":"exec","on":"box-b","argv":["true"],"session":"expired"}));
    assert_eq!(stale["error"]["data"]["kind"], "unavailable");
    // Disconnect in the middle of an input frame while the command has no output.
    let mut partial = a.connect();
    partial.call(1, "hello", json!({}));
    let opened = partial.call(
        2,
        "stream.open",
        json!({"kind":"exec","on":"box-b","argv":["sh","-c","echo $$ > partial.pid; exec sleep 60"]}),
    );
    assert_eq!(opened["result"]["ready"], true);
    let mut pid = 0;
    wait_until("remote command started", || {
        pid = std::fs::read_to_string(b.root.join("partial.pid")).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        pid > 0
    });
    let bytes = herdr_core::wire::encode(1, herdr_core::wire::DATA, b"partial");
    partial.writer.write_all(&bytes[..bytes.len() - 1]).unwrap();
    drop(partial);
    wait_until("mid-frame disconnect ends remote command", || !common::pid_alive(pid));
    let mut framed = common::framed::Framed::open(&a);
    let denied = framed.call("stream.check", json!({"on":"box-b"}));
    assert_eq!(denied["error"]["data"]["kind"], "denied");
    let args = a.hc(&["stream", "--on", "box-b", "--cwd", "state", "--", "printf", "%s", "--literal value"]);
    assert_eq!(args.stdout, b"--literal value");
    let pwd = a.hc(&["stream", "--on", "box-b", "--cwd", "state", "pwd"]);
    assert_eq!(
        std::path::Path::new(String::from_utf8_lossy(&pwd.stdout).trim()).canonicalize().unwrap(),
        b.root.join("state").canonicalize().unwrap()
    );
    let t = common::run(&a, &["--on", net, "cat"]);
    let local = t.strip_prefix("box-b/").unwrap();
    for on in [net, &core] {
        let terminal = format!("{on}/{local}");
        assert_eq!(rpc.call(7, "terminal.get", json!({"terminal":terminal}))["result"]["address"], t);
        assert_eq!(rpc.call(8, "terminal.list", json!({"on":on}))["result"]["terminals"][0]["address"], t);
        wait_until("mirrored terminal", || {
            let sub = a.connect().call(1, "events.subscribe", json!({"terminal":terminal}));
            sub["result"]["terminals"][0]["address"] == t
        });
        let sub = a.connect().call(1, "events.subscribe", json!({"children_of":terminal}));
        assert_eq!(sub["result"]["terminals"], json!([]), "{sub}");
    }
    let mut viewer = common::framed::Viewer::attach(&a, &t, 80, 24, json!({}));
    let mut stalled = a.cmd().args(["stream", "--on", "box-b", "yes"]).stdout(Stdio::piped()).spawn().unwrap();
    stalled.stdout.as_mut().unwrap().read_exact(&mut [0; 1]).unwrap();
    let data = [0, 255, 128, 13, 10].repeat(40000);
    let result = a.hc_input(&["stream", "--on", "box-b", "--", "sh", "-c", "cat; printf err >&2; exit 42"], &data);
    assert_eq!(result.status.code(), Some(42));
    assert_eq!(result.stdout, data);
    assert_eq!(result.stderr, b"err");
    let mut early =
        a.cmd().args(["stream", "--on", "box-b", "sh", "-c", "kill -TERM $$"]).stdin(Stdio::piped()).spawn().unwrap();
    let _open = early.stdin.take();
    assert_eq!(early.wait().unwrap().code(), Some(143));
    let short = a.hc_input(&["stream", "--on", "box-b", "sh", "-c", "head -c 1; exit 17"], &data.repeat(10));
    assert_eq!(short.status.code(), Some(17), "{}", String::from_utf8_lossy(&short.stderr));
    assert_eq!(short.stdout, [0]);
    assert_eq!(a.hc(&["stream", "--on", "box-b", "no-such-command-xyz"]).status.code(), Some(1));
    viewer.typed(b"alive\r");
    viewer.shows("alive");
    assert_eq!(exec_stdout(&a, "box-b", &["echo", "ok"]).trim(), "ok");
    stalled.kill().unwrap();
    stalled.wait().unwrap();

    for signal in [libc::SIGKILL, libc::SIGINT] {
        let mut child = a
            .cmd()
            .args(["stream", "--on", "box-b", "sh", "-c", "sleep 60 & echo $!; wait"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pid = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut pid).unwrap();
        let pid = pid.trim().parse().unwrap();
        unsafe {
            libc::kill(child.id() as i32, signal);
        }
        let status = child.wait().unwrap();
        if signal == libc::SIGINT {
            assert_eq!(status.code(), Some(130));
        }
        wait_until("stream descendant gone", || !common::pid_alive(pid));
    }
    let mut broken = a.cmd().args(["stream", "--on", "box-b", "yes"]).stdout(Stdio::piped()).spawn().unwrap();
    drop(broken.stdout.take());
    assert_eq!(broken.wait().unwrap().code(), Some(141));

    let remote = TcpListener::bind("127.0.0.1:0").unwrap();
    let local = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = local.local_addr().unwrap();
    let ports = format!("{}:{}", addr.port(), remote.local_addr().unwrap().port());
    let args = ["forward", "box-b", &ports];
    assert_eq!(a.hc(&args).status.code(), Some(1));
    drop(local);
    let mut forward = a.cmd().args(args).stderr(Stdio::piped()).spawn().unwrap();
    let mut log = BufReader::new(forward.stderr.take().unwrap());
    let mut line = String::new();
    log.read_line(&mut line).unwrap();
    assert!(line.contains(&addr.to_string()), "{line}");
    let mut client = TcpStream::connect(addr).unwrap();
    let (mut server, _) = remote.accept().unwrap();
    {
        client.write_all(b"first").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut buf = Vec::new();
        server.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"first");
        server.write_all(b"second").unwrap();
        server.shutdown(Shutdown::Write).unwrap();
        buf.clear();
        client.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"second");
    }
    let mut client = TcpStream::connect(addr).unwrap();
    let (mut server, _) = remote.accept().unwrap();
    server.shutdown(Shutdown::Write).unwrap();
    assert_eq!(client.read(&mut [0]).unwrap(), 0);
    client.write_all(b"x").unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut data = Vec::new();
    server.read_to_end(&mut data).unwrap();
    assert_eq!(data, b"x");
    let mut connections = Vec::new();
    for _ in 0..32 {
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = remote.accept().unwrap();
        connections.push((client, server));
    }
    viewer.typed(b"saturated\r");
    viewer.shows("saturated");
    assert_eq!(exec_stdout(&a, "box-b", &["echo", "ok"]).trim(), "ok");
    assert_eq!(a.hc(&["stream", "--on", "box-b", "true"]).status.code(), Some(1));
    drop(connections);
    drop(remote);
    let mut refused = TcpStream::connect(addr).unwrap();
    assert_eq!(refused.read(&mut [0]).unwrap(), 0);
    assert!(forward.try_wait().unwrap().is_none());
    viewer.typed(b"still-here\r");
    viewer.shows("still-here");
    a.json(&["machine", "rm", "box-b"]);
    wait_until("listener exits on revoke", || forward.try_wait().unwrap().is_some());
    assert!(TcpStream::connect(addr).is_err());
}
