#![cfg(unix)]

mod common;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn connect_exits_when_reply_pipe_closes_during_config_lookup() {
    let s = common::Session::new();
    let config = s.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    assert!(Command::new("mkfifo").arg(&config).status().unwrap().success());

    let mut child = s
        .cmd()
        .env_remove("HC_SOCKET")
        .arg("connect")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(child.try_wait().unwrap().is_none());
    // Only the reply reader goes away. Closing stdin alone can still owe replies.
    drop(child.stdout.take());
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            std::fs::remove_file(&config).unwrap();
            assert!(status.success());
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            std::fs::remove_file(&config).unwrap();
            panic!("connect stayed alive after its caller left");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
