//! `hc handoff …`: one-way handoff to a new independent agent or a live terminal.

use super::*;
use crate::api::{IdleOrWorking, Label, RunParams, SendParams};
use std::io::Read;

#[derive(Subcommand)]
pub(super) enum HandoffCmd {
    /// Start a new independent agent and hand work to it (no parent, does not wait).
    New(HandoffNewArgs),
    /// Send a handoff brief to an already-running terminal (releases it if it is your child).
    To(HandoffToArgs),
}

#[derive(clap::Args)]
pub(super) struct HandoffNewArgs {
    /// Program and arguments, or a template name and its task.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub argv: Vec<String>,
    /// Name, unique among live terminals: 1-32 of a-z 0-9 - _ .
    #[arg(long)]
    pub name: Option<String>,
    /// Working directory (default: where hc runs; with --on, that machine's home).
    #[arg(long)]
    pub cwd: Option<String>,
    /// Run it on another machine (see `hc machine ls`); its address is `machine/t7`.
    #[arg(long, value_name = "MACHINE")]
    pub on: Option<String>,
    /// Labels, key=value (repeatable).
    #[arg(long = "label", value_name = "K=V")]
    pub labels: Vec<Label>,
    /// Recover a lost terminal in place using its OSC 7577 resume command, if available, or a shell.
    #[arg(long)]
    pub keep: bool,
    /// Handoff brief pasted and submitted once the agent is ready (any OSC 7501 agent, or appended to a template).
    #[arg(long, conflicts_with = "file")]
    pub prompt: Option<String>,
    /// Read the handoff brief from a file (`-` for stdin).
    #[arg(long, value_name = "PATH", conflicts_with = "prompt")]
    pub file: Option<String>,
}

#[derive(clap::Args)]
pub(super) struct HandoffToArgs {
    /// The terminal: `t7`, a name, or `machine/t7`.
    pub terminal: String,
    /// Handoff brief pasted and submitted with Enter.
    #[arg(required_unless_present = "file", conflicts_with = "file")]
    pub text: Option<String>,
    /// Read the handoff brief from a file (`-` for stdin).
    #[arg(long, value_name = "PATH", conflicts_with = "text")]
    pub file: Option<String>,
    /// Type even if the program is blocked (it may answer its dialog).
    #[arg(long)]
    pub force: bool,
    /// Only type if the status is exactly this.
    #[arg(long = "if", value_name = "STATUS")]
    pub only_if: Option<IdleOrWorking>,
}

fn read_brief(file: Option<&str>) -> Result<Option<String>, RpcError> {
    let Some(path) = file else { return Ok(None) };
    let max = crate::files::MAX_BYTES;
    let text = if path == "-" {
        let mut buf = Vec::new();
        std::io::stdin()
            .take(max as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| RpcError::new("usage", format!("cannot read stdin: {e}"), ""))?;
        if buf.len() > max {
            return Err(RpcError::invalid_params(format!("at most {} MB for a handoff brief", max >> 20)));
        }
        String::from_utf8(buf).map_err(|_| RpcError::new("usage", "handoff brief on stdin is not valid UTF-8", ""))?
    } else {
        let meta =
            std::fs::metadata(path).map_err(|e| RpcError::new("usage", format!("cannot read {path}: {e}"), ""))?;
        if meta.len() > max as u64 {
            return Err(RpcError::invalid_params(format!("at most {} MB for a handoff brief", max >> 20)));
        }
        std::fs::read_to_string(path).map_err(|e| RpcError::new("usage", format!("cannot read {path}: {e}"), ""))?
    };
    if text.trim().is_empty() {
        return Err(RpcError::new("usage", "handoff brief is empty", "pass a non-empty brief"));
    }
    Ok(Some(text))
}

pub(super) fn handoff(
    action: HandoffCmd,
    call: impl Fn(&str, Value) -> Result<Value, RpcError>,
) -> Result<Out, RpcError> {
    Ok(match action {
        HandoffCmd::New(p) => {
            if p.prompt.as_deref().is_some_and(|s| s.trim().is_empty()) {
                return Err(RpcError::new("usage", "handoff brief is empty", "pass a non-empty --prompt or omit it"));
            }
            let prompt = match p.prompt {
                Some(s) => Some(s),
                None => read_brief(p.file.as_deref())?,
            };
            let mut req = RunParams {
                argv: p.argv,
                line: None,
                size: None,
                display: None,
                name: p.name,
                cwd: if p.on.is_none() { from_here(p.cwd) } else { p.cwd },
                on: p.on,
                env: Default::default(),
                labels: p.labels,
                parent: None,
                no_parent: true,
                no_notify: true,
                outlive_parent: true,
                die_with_parent: false,
                rm: false,
                keep: p.keep,
                wait: false,
                bg: true,
                timeout: None,
                prompt,
                handoff: true,
                caller: Some(caller()),
            };
            if let Some(line) = shell_line(&req.argv) {
                (req.line, req.argv) = (Some(line), Vec::new());
            }
            let r = call("terminal.run", to(&req))?;
            format_bg_run(&r)
        }
        HandoffCmd::To(p) => {
            let text = match (p.text, p.file.as_deref()) {
                (Some(text), None) => {
                    if text == "-" && !std::io::stdin().is_terminal() {
                        return Err(RpcError::new(
                            "usage",
                            "literal '-' with redirected stdin is ambiguous",
                            "use `--file -` to read the handoff brief from stdin",
                        ));
                    }
                    if text.trim().is_empty() {
                        return Err(RpcError::new("usage", "handoff brief is empty", "pass a non-empty brief"));
                    }
                    text
                }
                (None, Some(_)) => read_brief(p.file.as_deref())?.expect("file is present"),
                _ => {
                    return Err(RpcError::new("usage", "give a handoff brief or --file", "see `hc handoff to --help`"));
                }
            };
            let params = SendParams {
                terminal: p.terminal.clone(),
                text,
                force: p.force,
                only_if: p.only_if,
                wait: false,
                timeout: None,
                handoff: true,
                caller: Some(caller()),
            };
            let r = call("terminal.send", to(&params))?;
            let started = match r["started"].as_bool() {
                Some(true) => "it started working",
                Some(false) => "it did not start working",
                None => "it doesn't report status",
            };
            let detached = if r["released"] == true { "; detached from caller" } else { "" };
            let human = format!(
                "handed off to {} at turn {} ({}); {started}{detached}",
                p.terminal,
                r["turn"],
                r["status"].as_str().unwrap_or("no status"),
            );
            Out { json: r, human }
        }
    })
}
