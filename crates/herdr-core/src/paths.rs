//! Where a core lives (socket, holder socket, state, config) and how its
//! state files are read and written.

use crate::rpc::RpcError;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Where one core keeps its socket and state. `HC_SESSION` names an isolated core.
/// `HC_MACHINE` names this machine's state folder in a home other machines share.
pub struct Paths {
    pub socket: PathBuf,
    pub holder_socket: PathBuf,
    pub state: PathBuf,
    pub config: PathBuf,
}

fn xdg(var: &str, fallback: PathBuf) -> PathBuf {
    std::env::var_os(var).filter(|v| !v.is_empty()).map_or(fallback, PathBuf::from)
}

pub(crate) fn config_path(config_home: PathBuf) -> PathBuf {
    xdg("XDG_CONFIG_HOME", config_home).join("herdr-core").join("config.toml")
}

impl Paths {
    pub fn from_env() -> Result<Paths, RpcError> {
        let session = session(std::env::var("HC_SESSION").ok())?;
        let machine = std::env::var("HC_MACHINE").ok();
        let machine = machine.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let (state_home, config_home) = crate::platform::data_dirs();
        let state_home = xdg("XDG_STATE_HOME", state_home);
        let owner = || {
            let core = state_home.join("herdr-core").join(&session).join("core.json");
            read_state::<Option<Owner>>(&core).ok().flatten()?.machine_id
        };
        let folder = match machine {
            Some(name) => format!("herdr-core@{}", folder_name("HC_MACHINE", name)?),
            None => state_folder(owner, crate::platform::home_machine_id()),
        };
        let state = state_home.join(folder).join(&session);
        let config = config_path(config_home);
        // Where sockets go (Windows: the named pipe namespace), and their name prefix.
        let (run, prefix) = crate::platform::endpoints(&state);
        // HC_SOCKET, else `socket` in config, else the runtime dir. The holder sits beside it.
        let chosen = std::env::var_os("HC_SOCKET")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| crate::config::load(&config).ok()?.socket.map(PathBuf::from));
        let (socket, holder_socket) = match chosen {
            Some(socket) => (socket.clone(), socket.with_extension("holder.sock")),
            None => (run.join(format!("{prefix}{session}.sock")), run.join(format!("{prefix}{session}.holder.sock"))),
        };
        // Holders listen on `<holder_socket minus .sock>.<id>.sock`: the longest path.
        let longest = holder_socket.as_os_str().len() + 1 + HOLDER_ID;
        let max = crate::platform::MAX_SOCKET_PATH;
        if socket.as_os_str().len().max(longest) > max {
            return Err(RpcError::new(
                "usage",
                format!(
                    "the socket path for session {session:?} is too long here ({longest} bytes; this system allows {max})"
                ),
                "use a shorter HC_SESSION (or socket in the config)",
            ));
        }
        crate::platform::check_socket(&socket)?;
        Ok(Paths { socket, holder_socket, config, state })
    }

    pub fn create_dirs(&self) -> std::io::Result<()> {
        use crate::platform::private_dir;
        private_dir(&self.state)?;
        private_dir(self.socket.parent().expect("socket has a parent"))?;
        private_dir(self.holder_socket.parent().expect("socket has a parent"))
    }
}

/// Who `core.json` says the state belongs to.
#[derive(serde::Deserialize)]
struct Owner {
    machine_id: Option<String>,
}

/// A home several machines share (NFS) has one state home. Whoever's core
/// first wrote `herdr-core/<session>` keeps it, so nothing moves on one
/// machine; any other machine gets its own `herdr-core@<id>` beside it, never
/// someone else's terminals. Without an id here, it is ours, as before.
fn state_folder(owner: impl FnOnce() -> Option<String>, this: Option<String>) -> String {
    use sha2::Digest;
    match this {
        Some(this) if owner().is_some_and(|owner| owner != this) => {
            let digest = sha2::Sha256::digest(format!("herdr-core {this}"));
            format!("herdr-core@{}", digest[..6].iter().map(|b| format!("{b:02x}")).collect::<String>())
        }
        _ => "herdr-core".into(),
    }
}

/// A state file, or the empty default only when it doesn't exist yet: an
/// unreadable or broken one is an error, never silently replaced.
pub fn read_state<T: serde::de::DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    let at = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| io::Error::other(at(&e))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(io::Error::new(e.kind(), at(&e))),
    }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_with(path, bytes, crate::platform::open_state_temp, true)
}

pub(crate) fn write_secret(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_with(path, bytes, crate::platform::open_secret_temp, true)
}

pub(crate) fn write_secret_nosync(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_with(path, bytes, crate::platform::open_secret_temp, false)
}

fn write_with(
    path: &Path,
    bytes: &[u8],
    open: impl FnOnce(&Path) -> io::Result<std::fs::File>,
    sync: bool,
) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = open(&tmp)?;
    file.write_all(bytes)?;
    if sync {
        file.sync_all()?;
    }
    drop(file);
    std::fs::rename(tmp, path)
}

/// Hex digits in a holder's socket name.
pub const HOLDER_ID: usize = 8;

pub(crate) fn session_name() -> Result<String, RpcError> {
    session(std::env::var("HC_SESSION").ok())
}

/// The session name goes into folder and pipe names. Spaces around it are
/// dropped (cmd's `set X=a & ...` keeps the one before `&`); characters a
/// path can't hold are refused.
fn session(raw: Option<String>) -> Result<String, RpcError> {
    folder_name("HC_SESSION", raw.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("default"))
}

fn folder_name(var: &str, name: &str) -> Result<String, RpcError> {
    if name == "." || name == ".." || name.chars().any(|c| c.is_control() || r#"/\:*?"<>|"#.contains(c)) {
        return Err(RpcError::new(
            "usage",
            format!("{var} {name:?} can't be a folder name"),
            "use letters, digits, - _ .",
        ));
    }
    Ok(name.into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_missing_state_file_starts_fresh() {
        let dir = std::env::temp_dir().join(format!("hc-state-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("unreadable.json")).unwrap();
        assert_eq!(super::read_state::<Vec<u32>>(&dir.join("missing.json")).unwrap(), Vec::<u32>::new());
        let err = super::read_state::<Vec<u32>>(&dir.join("unreadable.json")).unwrap_err();
        assert!(err.to_string().contains("unreadable.json"), "{err}");
        super::write_atomic(&dir.join("broken.json"), b"[1,").unwrap();
        assert!(super::read_state::<Vec<u32>>(&dir.join("broken.json")).is_err());
        super::write_atomic(&dir.join("ok.json"), b"[1,2]").unwrap();
        assert_eq!(super::read_state::<Vec<u32>>(&dir.join("ok.json")).unwrap(), [1, 2]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_shared_home_keeps_each_machines_state_apart() {
        let folder = |owner: Option<&str>, this: Option<&str>| {
            super::state_folder(|| owner.map(Into::into), this.map(Into::into))
        };
        assert_eq!(folder(None, Some("a")), "herdr-core", "the first machine takes the usual folder");
        assert_eq!(folder(Some("a"), Some("a")), "herdr-core", "and keeps it");
        assert_eq!(folder(Some("a"), None), "herdr-core", "no id here: as before");
        let b = folder(Some("a"), Some("b"));
        assert!(b.starts_with("herdr-core@") && b.len() == "herdr-core@".len() + 12, "{b}");
        assert_eq!(folder(Some("c"), Some("b")), b, "the same machine finds the same folder");
        assert_ne!(folder(Some("a"), Some("c")), b);
    }

    #[test]
    fn a_session_name_is_trimmed_and_must_fit_in_a_path() {
        let s = |raw: Option<&str>| super::session(raw.map(Into::into)).ok();
        assert_eq!(s(Some("smoke ")).as_deref(), Some("smoke"), "cmd's set keeps the space");
        assert_eq!(s(None).as_deref(), Some("default"));
        assert_eq!(s(Some("  ")).as_deref(), Some("default"));
        assert_eq!(s(Some("MyTest")).as_deref(), Some("MyTest"), "names that worked keep working");
        for bad in ["a/b", r"a\b", "a:b", "..", "a\tb"] {
            assert_eq!(s(Some(bad)), None, "{bad:?}");
        }
    }
}
