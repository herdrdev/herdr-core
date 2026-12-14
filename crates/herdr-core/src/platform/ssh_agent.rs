//! A persistent session endpoint for explicitly forwarded, connection-scoped SSH agents.

use crate::wire::{Conn, Heard};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, watch};

const OPEN_WAIT: Duration = Duration::from_secs(5);
const IDLE_WAIT: Duration = Duration::from_secs(120);
const MAX_CONNECTIONS: usize = 64;

struct Endpoint {
    path: PathBuf,
    inode: (u64, u64),
    _lock: File,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| inode(&m) == self.inode) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

struct Provider {
    path: PathBuf,
    live: watch::Sender<bool>,
}

/// Owned by the framed connection, even if its reader is cancelled.
pub(crate) struct Registration {
    pub heard: Arc<Heard>,
    relay: Arc<SshAgent>,
    provider: Arc<Provider>,
    expiry: tokio::task::AbortHandle,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.expiry.abort();
        self.relay.remove(&self.provider);
    }
}

pub struct SshAgent {
    endpoint: Option<Endpoint>,
    listener: Mutex<Option<std::os::unix::net::UnixListener>>,
    accept_task: Mutex<Option<tokio::task::AbortHandle>>,
    providers: Mutex<Vec<Arc<Provider>>>,
    slots: Arc<Semaphore>,
    lookups: Arc<Semaphore>,
    expiry: Duration,
}

fn inode(meta: &std::fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn owned(meta: &std::fs::Metadata) -> bool {
    meta.uid() == unsafe { libc::geteuid() }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Nonblocking even if a live socket's accept backlog is full. Only an explicit
/// refusal proves that removing a stale endpoint cannot steal a live listener.
fn refused(path: &Path) -> bool {
    super::unix::connect_nonblocking(path, false).is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
}

async fn accept_client<F: Future<Output = io::Result<UnixStream>>>(mut accept: impl FnMut() -> F) -> UnixStream {
    loop {
        match accept().await {
            Ok(input) => return input,
            Err(error) => {
                use std::io::Write;
                let _ = writeln!(io::stderr(), "core: SSH agent accept failed: {error}");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }
}

impl SshAgent {
    pub fn bind(socket: &Path, enabled: bool, expiry: Duration) -> io::Result<Arc<Self>> {
        let mut agent = Self {
            endpoint: None,
            listener: Mutex::new(None),
            accept_task: Mutex::new(None),
            providers: Mutex::new(Vec::new()),
            slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            lookups: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            expiry,
        };
        if enabled {
            let mut name = socket.as_os_str().to_os_string();
            name.push(".ssh-agent");
            let path = PathBuf::from(name);
            if !path.is_absolute()
                || path.to_str().is_none()
                || path.as_os_str().as_bytes().len() > super::MAX_SOCKET_PATH
            {
                return Err(invalid("SSH agent relay needs an absolute socket path within the Unix socket limit"));
            }
            let parent = std::fs::metadata(path.parent().ok_or_else(|| invalid("agent socket has no parent"))?)?;
            if !parent.is_dir() || !owned(&parent) || parent.mode() & 0o077 != 0 {
                return Err(invalid("SSH agent relay directory must belong to this account and have mode 0700"));
            }
            let lock = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path.with_extension("ssh-agent.lock"))?;
            let meta = lock.metadata()?;
            if !meta.is_file() || !owned(&meta) || meta.mode() & 0o077 != 0 || !super::try_lock(&lock) {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "SSH agent relay ownership is unsafe or already held",
                ));
            }
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_socket() && owned(&meta) && refused(&path) => {
                    if inode(&std::fs::symlink_metadata(&path)?) != inode(&meta) {
                        return Err(invalid("SSH agent relay endpoint changed while checking it"));
                    }
                    std::fs::remove_file(&path)?;
                }
                Ok(_) => {
                    return Err(io::Error::new(io::ErrorKind::AddrInUse, "SSH agent relay endpoint already exists"));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let listener = std::os::unix::net::UnixListener::bind(&path)?;
            agent.endpoint = Some(Endpoint { inode: inode(&std::fs::metadata(&path)?), path, _lock: lock });
            std::fs::set_permissions(&agent.endpoint.as_ref().unwrap().path, std::fs::Permissions::from_mode(0o600))?;
            listener.set_nonblocking(true)?;
            *agent.listener.get_mut().unwrap() = Some(listener);
        }
        Ok(Arc::new(agent))
    }

    pub fn enabled(&self) -> bool {
        self.endpoint.is_some()
    }

    pub fn environment(&self, env: &mut BTreeMap<String, String>) {
        if let Some(endpoint) = &self.endpoint {
            env.insert("SSH_AUTH_SOCK".into(), endpoint.path.to_string_lossy().into_owned());
        }
    }

    pub fn start(self: &Arc<Self>) -> io::Result<()> {
        let Some(bound) = self.listener.lock().unwrap_or_else(|p| p.into_inner()).take() else { return Ok(()) };
        let listener = UnixListener::from_std(bound)?;
        let weak = Arc::downgrade(self);
        let task = tokio::spawn(async move {
            loop {
                let input = accept_client(|| async { listener.accept().await.map(|(stream, _)| stream) }).await;
                let Some(agent) = weak.upgrade() else { break };
                let Ok(slot) = agent.slots.clone().try_acquire_owned() else { continue };
                tokio::spawn(async move {
                    let _slot = slot;
                    agent.proxy(input).await;
                });
            }
        });
        *self.accept_task.lock().unwrap_or_else(|p| p.into_inner()) = Some(task.abort_handle());
        Ok(())
    }

    async fn with_socket<T: Send + 'static>(
        &self,
        path: PathBuf,
        action: impl FnOnce(PathBuf) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let bytes = path.as_os_str().as_bytes();
        if !path.is_absolute() || bytes.contains(&0) || bytes.len() > super::MAX_SOCKET_PATH {
            return Err(invalid("forwarded agent needs an absolute path within the Unix socket limit"));
        }
        // Both stat and connect can block in path resolution. A stuck lookup must neither
        // hold up Tokio shutdown nor release its worker slot when the caller times out.
        let slot = self.lookups.clone().try_acquire_owned().map_err(|_| io::ErrorKind::WouldBlock)?;
        let own = self.endpoint.as_ref().map(|endpoint| endpoint.inode);
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new().name("ssh-agent-open".into()).spawn(move || {
            let _slot = slot;
            // Validate through aliases but retain their short spelling for connect.
            let result = std::fs::metadata(&path).and_then(|meta| {
                if !meta.file_type().is_socket() || !owned(&meta) {
                    return Err(invalid("forwarded agent must be a Unix socket owned by this account"));
                }
                if Some(inode(&meta)) == own {
                    return Err(invalid("SSH agent relay cannot forward to itself"));
                }
                if tx.is_closed() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                action(path)
            });
            let _ = tx.send(result);
        })?;
        rx.await.map_err(io::Error::other)?
    }

    pub(crate) async fn register(self: &Arc<Self>, conn: &Conn, path: &str) -> io::Result<Option<Registration>> {
        if !self.enabled() || conn.network {
            return Ok(None);
        }
        let path = tokio::time::timeout(OPEN_WAIT, self.with_socket(path.into(), Ok))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)??;
        let provider = Arc::new(Provider { path, live: watch::channel(true).0 });
        self.providers.lock().unwrap_or_else(|p| p.into_inner()).push(provider.clone());
        let heard = Arc::new(Heard::default());
        let progress = heard.clone();
        let agent = Arc::downgrade(self);
        let offered = provider.clone();
        let expiry = self.expiry;
        let task = tokio::spawn(async move {
            progress.silent_for(expiry).await;
            if let Some(agent) = agent.upgrade() {
                agent.remove(&offered);
            }
        });
        Ok(Some(Registration { heard, relay: self.clone(), provider, expiry: task.abort_handle() }))
    }

    fn remove(&self, provider: &Arc<Provider>) {
        provider.live.send_replace(false);
        self.providers.lock().unwrap_or_else(|p| p.into_inner()).retain(|p| !Arc::ptr_eq(p, provider));
    }

    async fn upstream(&self) -> Option<(UnixStream, watch::Receiver<bool>)> {
        self.open_with(|path| async move {
            let socket = self.with_socket(path, |path| super::unix::connect_nonblocking(&path, false)).await?;
            UnixStream::from_std(socket)
        })
        .await
    }

    async fn open_with<F: Future<Output = io::Result<UnixStream>>>(
        &self,
        open: impl Fn(PathBuf) -> F,
    ) -> Option<(UnixStream, watch::Receiver<bool>)> {
        let providers = self.providers.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let deadline = tokio::time::Instant::now() + OPEN_WAIT;
        // Divide the remaining budget, so a stalled newest provider cannot starve the others.
        for (index, provider) in providers.into_iter().enumerate().rev() {
            let mut live = provider.live.subscribe();
            if !*live.borrow() {
                continue;
            }
            let remaining = deadline.checked_duration_since(tokio::time::Instant::now())?;
            let wait = remaining / (index + 1) as u32;
            tokio::select! {
                biased;
                _ = live.changed() => continue,
                result = tokio::time::timeout(wait, open(provider.path.clone())) => {
                    if let Ok(Ok(stream)) = result {
                        return Some((stream, live));
                    }
                }
            }
        }
        None
    }

    async fn proxy(&self, input: UnixStream) {
        let Some((upstream, mut live)) = self.upstream().await else { return };
        if !*live.borrow() {
            return;
        }
        let heard = Heard::default();
        let (mut input_read, mut input_write) = input.into_split();
        let (mut agent_read, mut agent_write) = upstream.into_split();
        let transfer = async {
            let to_agent = async {
                tokio::io::copy(&mut heard.watch(&mut input_read), &mut agent_write).await?;
                agent_write.shutdown().await
            };
            let from_agent = async {
                tokio::io::copy(&mut heard.watch(&mut agent_read), &mut input_write).await?;
                input_write.shutdown().await
            };
            tokio::try_join!(to_agent, from_agent)
        };
        tokio::select! {
            biased;
            _ = live.changed() => {},
            () = heard.silent_for(IDLE_WAIT) => {},
            _ = transfer => {},
        }
    }

    pub fn stop(&self) {
        if let Some(task) = self.accept_task.lock().unwrap_or_else(|p| p.into_inner()).take() {
            task.abort();
        }
        for provider in self.providers.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
            provider.live.send_replace(false);
        }
    }
}

impl Drop for SshAgent {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
#[path = "ssh_agent_tests.rs"]
mod tests;
