//! Browser host: a headless Chromium per id, run by this core on its own
//! machine and spoken to over `--remote-debugging-pipe`, so no port is ever
//! open. Clients reach it with `browser.connect`: a stream of NUL-terminated
//! CDP messages, one browser-target session each (`browser/mux.rs`). The id
//! is opaque to hc (a client's pane address); hc keeps no layout. A browser
//! belongs to the actor that opened it: nobody else opens or connects to it
//! until that actor shares it (`browser.share`).

use crate::rpc::RpcError;
use crate::runtime::Core;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

mod clients;
mod guard;
pub mod mux;
pub use clients::{conn_gone, connect, input};

/// Browsers one core runs at once, and clients one browser takes at once.
pub const MAX_BROWSERS: usize = 8;
pub const MAX_CLIENTS: usize = 8;

#[derive(Default)]
pub struct Browsers {
    open: HashMap<String, Arc<Browser>>,
    /// Which browser a client stream is on, by (connection, channel).
    streams: HashMap<(usize, u32), Arc<Browser>>,
    next_client: u64,
}

pub struct Browser {
    pub id: String,
    pub pid: u32,
    profile: PathBuf,
    /// Messages for the browser, and whose credit they free once written.
    pipe: mpsc::UnboundedSender<(Vec<u8>, Option<clients::Credit>)>,
    state: Mutex<clients::Joined>,
    kill: tokio::sync::Notify,
    /// Who opened it, and whether it shared it with every client of the core.
    owner: Value,
    shared: std::sync::atomic::AtomicBool,
}

impl Browser {
    /// Refuses `who` unless it opened this browser or the browser is shared.
    fn admits(&self, who: &Value) -> Result<(), RpcError> {
        if *who == self.owner || self.shared.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        Err(RpcError::new(
            "not_shared",
            format!("browser {:?} belongs to whoever opened it", self.id),
            "its opener shares it with browser.share",
        ))
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Who did something: an agent (the caller's terminal) or a client of the core.
pub fn actor(caller: Option<&str>) -> Value {
    match caller {
        Some(terminal) => json!({"kind": "agent", "terminal": terminal}),
        None => json!({"kind": "client"}),
    }
}

fn event(core: &Core, id: &str, what: &str, actor: Value, more: Value) {
    let mut data = json!({"id": id, "event": what, "actor": actor});
    if let (Some(data), Some(more)) = (data.as_object_mut(), more.as_object()) {
        data.extend(more.clone());
    }
    let mut st = core.lock();
    core.browser_event(&mut st, data, None);
}

fn checked(id: &str, url: Option<&str>) -> Result<(), RpcError> {
    if id.is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
        return Err(RpcError::invalid_params("id: 1 to 256 characters, no control characters"));
    }
    match url {
        Some(u) if !(u.starts_with("http://") || u.starts_with("https://") || u == "about:blank") => {
            Err(RpcError::invalid_params("url: http, https or about:blank"))
        }
        _ => Ok(()),
    }
}

/// `browser.open`: the browser for `id`, started unless it runs.
pub async fn open(
    core: &Arc<Core>,
    id: &str,
    url: Option<&str>,
    caller: Option<&str>,
) -> Result<crate::api::BrowserOpenResult, RpcError> {
    checked(id, url)?;
    if let Some(b) = core.lock().browsers.open.get(id).cloned() {
        b.admits(&actor(caller))?;
        return Ok(crate::api::BrowserOpenResult { id: b.id.clone(), pid: b.pid, started: false });
    }
    if core.lock().browsers.open.len() >= MAX_BROWSERS {
        return Err(RpcError::new("busy", format!("{MAX_BROWSERS} browsers are open"), "browser.close one first"));
    }
    let program = crate::platform::browser_program().ok_or_else(|| {
        RpcError::new("unsupported", "no Chromium or Chrome found here", "install one, or set HC_BROWSER to its path")
    })?;
    let name = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(id.as_bytes()));
    let profile = core.paths.state.join("browsers").join(&name[..16]);
    let io = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::Unsupported => RpcError::new("unsupported", e.to_string(), "use a Linux or macOS machine"),
        _ => RpcError::new("io", e.to_string(), ""),
    };
    crate::platform::private_dir(&profile).map_err(io)?;
    let args = vec![
        "--headless=new".into(),
        "--remote-debugging-pipe".into(),
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        url.unwrap_or("about:blank").into(),
    ];
    let (mut child, mut replies, mut commands) = crate::platform::spawn_cdp_pipe(&program, &args).map_err(io)?;
    let pid = child.id().unwrap_or_default();
    let (pipe, mut queued) = mpsc::unbounded_channel::<(Vec<u8>, Option<clients::Credit>)>();
    let browser = Arc::new(Browser {
        id: id.into(),
        pid,
        profile,
        pipe,
        state: Mutex::default(),
        kill: tokio::sync::Notify::new(),
        owner: actor(caller),
        shared: false.into(),
    });
    core.lock().browsers.open.insert(id.into(), browser.clone());
    event(core, id, "opened", actor(caller), json!({"pid": pid}));
    let (core, b) = (core.clone(), browser);
    tokio::spawn(async move {
        let writing = async {
            while let Some((bytes, credit)) = queued.recv().await {
                if commands.write_all(&bytes).await.is_err() {
                    return;
                }
                if let Some(credit) = credit {
                    credit.give();
                }
            }
        };
        let reading = async {
            let mut frames = Vec::new();
            let mut buf = vec![0; crate::wire::CHUNK];
            while let Ok(n @ 1..) = replies.read(&mut buf).await {
                frames.extend_from_slice(&buf[..n]);
                while let Some(end) = frames.iter().position(|b| *b == 0) {
                    let frame: Vec<u8> = frames.drain(..=end).collect();
                    if let Ok(message) = serde_json::from_slice::<Value>(&frame[..end]) {
                        clients::from_browser(&b, message);
                    }
                }
            }
        };
        tokio::select! {
            () = writing => {}
            () = reading => {}
            _ = child.wait() => {}
            () = b.kill.notified() => {}
        }
        let _ = child.kill().await;
        ended(&core, &b);
    });
    Ok(crate::api::BrowserOpenResult { id: id.into(), pid, started: true })
}

/// The browser is gone: its clients' streams end, its profile goes with it.
fn ended(core: &Arc<Core>, b: &Arc<Browser>) {
    {
        let mut st = core.lock();
        st.browsers.open.retain(|_, open| !Arc::ptr_eq(open, b));
        st.browsers.streams.retain(|_, on| !Arc::ptr_eq(on, b));
    }
    clients::close_all(b, "the browser ended");
    let _ = std::fs::remove_dir_all(&b.profile);
    event(core, &b.id, "closed", Value::Null, json!({}));
}

/// `browser.share`: its opener lets every client of the core open and connect to it.
pub fn share(core: &Core, id: &str, caller: Option<&str>) -> Result<(), RpcError> {
    let b = core.lock().browsers.open.get(id).cloned();
    let b = b.ok_or_else(|| RpcError::new("not_found", format!("no browser {id:?} here"), "browser.open starts it"))?;
    if actor(caller) != b.owner {
        return Err(RpcError::new("not_shared", format!("only the opener of {id:?} shares it"), ""));
    }
    b.shared.store(true, std::sync::atomic::Ordering::Relaxed);
    event(core, id, "shared", actor(caller), json!({}));
    Ok(())
}

/// `browser.close`: ends the browser and every client stream on it.
pub fn close(core: &Core, id: &str) -> Result<(), RpcError> {
    let b = core.lock().browsers.open.get(id).cloned();
    match b {
        Some(b) => {
            b.kill.notify_one();
            Ok(())
        }
        None => Err(RpcError::new("not_found", format!("no browser {id:?} here"), "browser.list shows them")),
    }
}

/// `browser.list`: what runs here.
pub fn list(core: &Core) -> crate::api::BrowserListResult {
    let st = core.lock();
    let browsers = st
        .browsers
        .open
        .values()
        .map(|b| {
            let j = lock(&b.state);
            crate::api::BrowserInfo { id: b.id.clone(), pid: b.pid, clients: j.count(), focused: j.focused() }
        })
        .collect();
    crate::api::BrowserListResult { browsers }
}
