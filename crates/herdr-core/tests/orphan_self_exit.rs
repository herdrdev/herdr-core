#![cfg(unix)]

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_herdr-core");

struct Core {
    root: PathBuf,
    child: Child,
}

impl Core {
    fn start() -> Self {
        let root = PathBuf::from("/var/tmp").join(format!(
            "hc-orphan-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        for dir in ["run", "state", "config"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let child = Command::new(BIN)
            .arg("serve")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &root)
            .env("SHELL", "/bin/sh")
            .env("HC_SESSION", "test")
            .env("HC_TEST_ISOLATED", "1")
            .env("HC_LAUNCHD_DIRECT", std::process::id().to_string())
            .env("HC_LIVENESS_INTERVAL_MS", "100")
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(root.join("stderr.log")).unwrap()))
            .spawn()
            .unwrap();
        let core = Self { root, child };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !core.socket().exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            core.socket().exists(),
            "core failed to create its socket: {}",
            std::fs::read_to_string(core.root.join("stderr.log")).unwrap_or_default()
        );
        core
    }

    fn socket(&self) -> PathBuf {
        self.root.join("run/herdr-core/test.sock")
    }

    fn exits(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                break;
            }
            assert!(Instant::now() < deadline, "core did not exit promptly");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn deleted_state_and_socket_make_core_exit_cleanly() {
    let mut core = Core::start();
    std::fs::remove_dir_all(core.root.join("state")).unwrap();
    std::fs::remove_file(core.socket()).unwrap();
    core.exits();
}

#[test]
fn exiting_core_does_not_unlink_replacement_socket() {
    let mut core = Core::start();
    std::fs::remove_file(core.socket()).unwrap();
    std::fs::write(core.socket(), b"replacement").unwrap();
    core.exits();
    assert_eq!(std::fs::read(core.socket()).unwrap(), b"replacement");
}

#[test]
fn sigterm_after_state_removal_exits_cleanly() {
    let mut core = Core::start();
    std::fs::remove_dir_all(core.root.join("state")).unwrap();
    unsafe {
        libc::kill(core.child.id() as i32, libc::SIGTERM);
    }
    core.exits();
}
