//! `~/.config/herdr-core/config.toml`. A missing file means defaults.

use crate::rpc::RpcError;
use serde::Deserialize;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Deserialize, Default)]
pub struct Config {
    /// Executable and arguments for new shells (default: this machine's shell).
    pub shell: Option<Vec<String>>,
    /// The chord that detaches `hc attach`: `ctrl+<key>`, default `ctrl+\`.
    pub detach_key: Option<String>,
    /// Seconds a `wait` runs before it checks in (default 180).
    pub wait_timeout: Option<f64>,
    /// Notes to parent agents and `<hc>` tags on messages between agents, on
    /// or off (default on). Off: hc types nothing on its own.
    pub notes: Option<bool>,
    /// Seconds of quiet before a note (default 3); after Enter or a clear it goes in at once.
    #[serde(default, deserialize_with = "seconds")]
    pub notes_quiet: Option<Duration>,
    /// Seconds an unfinished draft holds sends and notes after the last key (default 60); 0 disables it.
    #[serde(default, deserialize_with = "seconds")]
    pub draft_wait: Option<Duration>,
    /// Initial size for terminals started without a size, `COLSxROWS` (default 200x120).
    pub headless: Option<String>,
    /// Scrollback kept per live terminal, in MB (default 5).
    pub history_mb: Option<f64>,
    /// After a kept program is lost, show its last saved screen above its replacement (default off).
    pub restore_screen: Option<bool>,
    /// Where the core listens (default under $XDG_RUNTIME_DIR). `HC_SOCKET` wins.
    pub socket: Option<String>,
    /// Seconds another machine gets to answer a call (a wait gets its own
    /// timeout on top), and to send anything at all before its line is
    /// given up and dialed again (default 30).
    pub machine_timeout: Option<f64>,
    /// Hosted Herdr Cloud control plane URL (default https://cloud.herdr.dev).
    pub cloud_url: Option<String>,
}

fn seconds<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    Option::<f64>::deserialize(d)?
        .map(|s| {
            if !s.is_finite() {
                return Err(serde::de::Error::custom("seconds must be finite and fit in a duration"));
            }
            Duration::try_from_secs_f64(s.max(0.0))
                .map_err(|_| serde::de::Error::custom("seconds must be finite and fit in a duration"))
        })
        .transpose()
}

impl Config {
    pub fn shell(&self) -> Result<Vec<String>, RpcError> {
        match &self.shell {
            None => Ok(crate::platform::own_shell()),
            Some(argv) if argv.first().is_some_and(|exe| !exe.is_empty()) => Ok(argv.clone()),
            Some(_) => Err(invalid("shell: give an executable and optional arguments, like [\"nu\"]".into())),
        }
    }

    pub fn headless(&self) -> Result<(u16, u16), RpcError> {
        let Some(spec) = &self.headless else { return Ok((200, 120)) };
        spec.split_once('x')
            .and_then(|(c, r)| Some((c.trim().parse().ok()?, r.trim().parse().ok()?)))
            .filter(|(c, r): &(u16, u16)| *c > 0 && *r > 0)
            .ok_or_else(|| invalid(format!("headless {spec:?}: use COLSxROWS, like \"200x120\"")))
    }

    pub fn machine_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs_f64(self.machine_timeout.filter(|s| s.is_finite() && *s > 0.0).unwrap_or(30.0))
    }

    pub fn history_bytes(&self) -> usize {
        (self.history_mb.unwrap_or(5.0).max(0.0) * 1024.0 * 1024.0) as usize
    }

    pub fn cloud_url(&self) -> String {
        self.cloud_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(crate::network::DEFAULT_CLOUD_URL)
            .to_string()
    }
}

fn invalid(message: String) -> RpcError {
    RpcError::new("config", message, "fix ~/.config/herdr-core/config.toml")
}

pub fn load(path: &Path) -> Result<Config, RpcError> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|e| invalid(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(invalid(format!("{}: {e}", path.display()))),
    }
}

/// Delivery must keep running even while the config is being fixed.
pub(crate) fn delivery(result: Result<Config, RpcError>) -> Config {
    result.unwrap_or_else(|error| {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            let _ = std::thread::Builder::new().spawn(move || {
                let _ = writeln!(io::stderr(), "core: {}; using delivery defaults", error.message);
            });
        });
        Config::default()
    })
}

/// A single detached reader. Blocking path lookup never holds up the Core
/// or its shutdown, and slow reads do not create more worker threads.
pub(crate) struct Reader {
    pending: std::sync::mpsc::SyncSender<()>,
    generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    latest: tokio::sync::watch::Receiver<(u64, Result<Config, RpcError>)>,
}

impl Reader {
    pub(crate) fn new(path: std::path::PathBuf) -> io::Result<Self> {
        Self::start(move || load(&path))
    }

    fn start(mut read: impl FnMut() -> Result<Config, RpcError> + Send + 'static) -> io::Result<Self> {
        use std::sync::atomic::Ordering;
        let (pending, requests) = std::sync::mpsc::sync_channel(1);
        let generation = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let requested = generation.clone();
        let (send, latest) = tokio::sync::watch::channel((0, Ok(Config::default())));
        std::thread::Builder::new().name("config-reader".into()).spawn(move || {
            while requests.recv().is_ok() {
                let version = requested.load(Ordering::SeqCst);
                if send.send((version, read())).is_err() {
                    break;
                }
            }
        })?;
        let reader = Self { pending, generation, latest };
        reader.request();
        Ok(reader)
    }

    fn request(&self) -> u64 {
        let version = self.generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let _ = self.pending.try_send(());
        version
    }

    pub(crate) fn cached(&self) -> Result<Config, RpcError> {
        self.request();
        self.latest.borrow().1.clone()
    }

    pub(crate) async fn fresh(&self) -> Result<Config, RpcError> {
        let version = self.request();
        let mut latest = self.latest.clone();
        let _ = tokio::time::timeout(Duration::from_millis(250), latest.wait_for(|(seen, _)| *seen >= version)).await;
        let value = latest.borrow().1.clone();
        value
    }
}

#[cfg(test)]
#[tokio::test]
async fn a_blocked_config_read_keeps_the_last_snapshot() {
    let (started, entering) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let mut calls = 0;
    let mut started = Some(started);
    let reader = Reader::start(move || {
        calls += 1;
        if calls == 2 {
            started.take().unwrap().send(()).unwrap();
            blocked.recv().unwrap();
        }
        Ok(Config { history_mb: Some(calls as f64), ..Default::default() })
    })
    .unwrap();
    let mut latest = reader.latest.clone();
    let _ = latest.wait_for(|(generation, _)| *generation > 0).await.unwrap();
    let _ = reader.cached();
    entering.await.unwrap();
    assert_eq!(reader.fresh().await.unwrap().history_mb, Some(1.0));
    assert_eq!(reader.cached().unwrap().history_mb, Some(1.0));
    release.send(()).unwrap();
    assert!(reader.fresh().await.unwrap().history_mb.unwrap() >= 2.0);
}

/// A detach chord: the control byte it sends, and its key code for the
/// kitty and modifyOtherKeys encodings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DetachKey {
    pub byte: u8,
    pub code: u32,
}

impl Config {
    pub fn detach_key(&self) -> Result<DetachKey, RpcError> {
        let spec = self.detach_key.as_deref().unwrap_or("ctrl+\\");
        let key = spec.strip_prefix("ctrl+").and_then(|k| {
            let mut chars = k.chars();
            let c = chars.next()?.to_ascii_lowercase();
            (chars.next().is_none() && (c.is_ascii_lowercase() || "@[\\]^_".contains(c))).then_some(c)
        });
        let c = key.ok_or_else(|| {
            invalid(format!("detach_key {spec:?}: use a ctrl chord like \"ctrl+\\\\\" or \"ctrl+]\""))
        })?;
        Ok(DetachKey { byte: c as u8 & 0x1f, code: c as u32 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(spec: &str) -> Result<DetachKey, RpcError> {
        Config { detach_key: Some(spec.into()), ..Default::default() }.detach_key()
    }

    #[test]
    fn delivery_seconds_keep_negative_quiet_compatible_and_reject_nonfinite_or_overflow() {
        let c: Config = toml::from_str("notes_quiet = -1\nshell = ['sh']").unwrap();
        assert_eq!(c.notes_quiet, Some(Duration::ZERO));
        assert_eq!(c.shell().unwrap(), ["sh"]);
        for setting in ["notes_quiet", "draft_wait"] {
            for value in ["nan", "inf", "-inf", "1e100"] {
                assert!(toml::from_str::<Config>(&format!("{setting} = {value}")).is_err());
            }
        }
    }

    #[test]
    fn detach_keys_are_ctrl_chords_only() {
        assert_eq!(Config::default().detach_key().unwrap(), DetachKey { byte: 0x1c, code: 92 });
        assert_eq!(key("ctrl+]").unwrap(), DetachKey { byte: 0x1d, code: 93 });
        assert_eq!(key("ctrl+A").unwrap(), DetachKey { byte: 0x01, code: 97 });
        for bad in ["alt+x", "ctrl+", "ctrl+ab", "ctrl+1", "x"] {
            assert_eq!(key(bad).unwrap_err().kind, "config", "{bad}");
        }
    }
}
