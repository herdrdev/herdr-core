#![cfg(unix)]

#[path = "../common/mod.rs"]
mod common;

mod add;
mod lifecycle;
mod membership;
mod security;
mod transport;

pub(crate) use common::{Session, framed::Viewer};
pub(crate) use serde_json::{Value, json};
pub(crate) use std::net::TcpListener;
pub(crate) use std::time::{Duration, Instant};

pub(crate) fn rpc(session: &Session, method: &str, params: Value) -> Value {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(session.socket()).unwrap();
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    writeln!(stream, "{request}").unwrap();
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).unwrap();
    serde_json::from_str(&reply).unwrap()
}

pub(crate) struct Home(pub(crate) Session);

impl Home {
    pub(crate) fn new() -> Self {
        Self::start("--ip", "127.0.0.1")
    }

    pub(crate) fn start(host_flag: &str, host: &str) -> Self {
        let home = Self(Session::new());
        home.init(&[host_flag, host]);
        home
    }

    pub(crate) fn start_private() -> Self {
        let home = Self(Session::new());
        home.init(&[]);
        home
    }

    pub(crate) fn init(&self, args: &[&str]) -> (String, Value) {
        with_free_port(|port| json_output(self.0.hc(&[&["--json", "home", "init", "--port", port][..], args].concat())))
    }

    pub(crate) fn init_in_terminal(&self, args: &[&str]) -> (String, Value) {
        with_free_port(|port| {
            let bin = self.0.bin.to_str().unwrap();
            let run = self.0.json(&[&["run", "--", bin, "home", "init", "--port", port][..], args].concat());
            if run["wait"]["exit_code"] == 0 { Ok(run) } else { Err(run.to_string()) }
        })
    }

    pub(crate) fn invite(&self) -> String {
        self.invite_with(&[])
    }

    pub(crate) fn invite_with(&self, options: &[&str]) -> String {
        self.0.json(&[&["home", "invite"][..], options].concat())["token"].as_str().unwrap().to_owned()
    }

    pub(crate) fn state(&self) -> Value {
        load(&self.0, "state/herdr-home/test/home.json")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.0.hc(&["home", "stop"]);
    }
}

pub(crate) fn free_port() -> String {
    loop {
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        if std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok() {
            return port.to_string();
        }
    }
}

pub(crate) fn with_free_port<T>(mut start: impl FnMut(&str) -> Result<T, String>) -> (String, T) {
    let busy = std::io::Error::from_raw_os_error(libc::EADDRINUSE).to_string();
    let mut remaining = 5;
    loop {
        remaining -= 1;
        let port = free_port();
        match start(&port) {
            Ok(value) => return (port, value),
            // Both the init preflight and the daemon have to bind after free_port releases the port.
            Err(error) if remaining > 0 && (error.contains(&busy) || error.contains("is already in use.")) => {}
            Err(error) => panic!("home init failed on port {port}: {error}"),
        }
    }
}

pub(crate) fn json_output(output: std::process::Output) -> Result<Value, String> {
    if output.status.success() {
        Ok(serde_json::from_slice(&output.stdout).unwrap())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

pub(crate) fn load(session: &Session, file: &str) -> Value {
    serde_json::from_slice(&std::fs::read(session.root.join(file)).unwrap()).unwrap()
}

pub(crate) fn machine(session: &Session, name: &str) -> Value {
    session.json(&["machine", "ls"])["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|machine| machine["name"] == name)
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn join(session: &Session, token: &str, args: &[&str]) -> Value {
    let raw = session.hc_input(&[&["join"][..], args].concat(), token.as_bytes());
    assert!(raw.status.success(), "{}", String::from_utf8_lossy(&raw.stderr));
    serde_json::from_slice(&raw.stdout).unwrap()
}

pub(crate) fn session_paths(session: &Session) -> herdr_core::paths::Paths {
    herdr_core::paths::Paths {
        socket: session.socket(),
        holder_socket: session.root.join("run/herdr-core/test.holder.sock"),
        state: session.root.join("state/herdr-core/test"),
        config: session.root.join("config/herdr-core/config.toml"),
    }
}

pub(crate) fn try_join_client(session: &Session, token: &str, name: Option<&str>) -> std::io::Result<Value> {
    let paths = session_paths(session);
    let token = token.to_owned();
    let name = name.map(str::to_owned);
    std::thread::spawn(move || herdr_core::home::join_client(&paths, &token, name.as_deref())).join().unwrap()
}

pub(crate) fn join_client(session: &Session, token: &str, name: Option<&str>) -> Value {
    try_join_client(session, token, name).unwrap()
}

#[cfg(target_os = "linux")]
pub(crate) fn home_socket_status(session: &Session) -> Value {
    use std::io::{Read, Write};
    let mut stream =
        std::os::unix::net::UnixStream::connect(session.root.join("run/herdr-core/home/test.sock")).unwrap();
    let req = serde_json::to_vec(&json!({"method": "status"})).unwrap();
    stream.write_all(&(req.len() as u32).to_be_bytes()).unwrap();
    stream.write_all(&req).unwrap();
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).unwrap();
    let mut buf = vec![0u8; u32::from_be_bytes(len) as usize];
    stream.read_exact(&mut buf).unwrap();
    let reply: Value = serde_json::from_slice(&buf).unwrap();
    reply["result"].clone()
}

pub(crate) fn eventually(within: Duration, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < within, "condition timed out after {within:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
}
