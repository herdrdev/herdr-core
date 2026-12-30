use super::{Session, wait_until};
use herdr_core::holder_proto as proto;
use std::time::Duration;

/// A holder on its own, driven by the test as its core; killed when dropped.
pub struct RawHolder(std::process::Child);

impl Drop for RawHolder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn raw_holder(s: &Session, name: &str) -> (RawHolder, std::path::PathBuf) {
    let socket = s.root.join(format!("run/{name}.sock"));
    let holder = s.cmd().env("HC_HOLDER_GRACE_MS", "60000").arg("hold").arg("--socket").arg(&socket).spawn().unwrap();
    wait_until("holder listening", || std::os::unix::net::UnixStream::connect(&socket).is_ok());
    (RawHolder(holder), socket)
}

pub fn raw_hello(socket: &std::path::Path) -> (std::os::unix::net::UnixStream, proto::Welcome) {
    raw_hello_mode(socket, true)
}

pub fn raw_hello_mode(
    socket: &std::path::Path,
    tail_offsets: bool,
) -> (std::os::unix::net::UnixStream, proto::Welcome) {
    let mut core = std::os::unix::net::UnixStream::connect(socket).unwrap();
    core.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let hello = if tail_offsets {
        proto::json_frame(proto::HELLO, 0, &proto::Hello { version: proto::VERSION, tail_offsets, sleeps: true })
    } else {
        proto::json_frame(proto::HELLO, 0, &serde_json::json!({ "version": proto::VERSION }))
    };
    raw_send(&mut core, hello);
    let (kind, _, payload) = proto::read(&mut core).expect("a welcome within a second").unwrap();
    assert_eq!(kind, proto::WELCOME);
    (core, proto::parse(&payload).unwrap())
}

pub fn raw_spawn(core: &mut std::os::unix::net::UnixStream, id: u32, argv: &[&str]) {
    let env = [("PATH".to_string(), std::env::var("PATH").unwrap())].into();
    let argv = argv.iter().map(|a| a.to_string()).collect();
    let spawn = proto::Spawn { argv, env, cwd: "/".into(), cols: 80, rows: 24 };
    raw_send(core, proto::json_frame(proto::SPAWN, id, &spawn));
}

pub fn raw_send(core: &mut std::os::unix::net::UnixStream, frame: Vec<u8>) {
    std::io::Write::write_all(core, &frame).unwrap();
}
