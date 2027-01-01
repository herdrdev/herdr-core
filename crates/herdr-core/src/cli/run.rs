//! `hc run …`: flags after a template's task, and what a run that waited prints.

use super::*;

/// A template's task is plain text, so `--name x` after it is hc's, not part
/// of the task. A program's arguments stay its own.
/// Flags given before the program stay; flags after the task are added.
/// Also says whether those flags asked for --json.
pub(super) fn flags_after_task(paths: &Paths, p: RunParams) -> Result<(RunParams, bool), RpcError> {
    let Some((Cli { cmd: Some(Cmd::Run(q)), json, .. },)) = trailing_flags(paths, &["run"], &p.argv)? else {
        return Ok((p, false));
    };
    if p.prompt.is_some() && q.prompt.is_some() {
        return Err(RpcError::new(
            "usage",
            "the argument '--prompt <PROMPT>' cannot be used multiple times",
            "see `hc run --help`",
        ));
    }
    let merged = RunParams {
        argv: q.argv,
        name: q.name.or(p.name),
        cwd: q.cwd.or(p.cwd),
        on: q.on.or(p.on),
        labels: [p.labels, q.labels].concat(),
        parent: q.parent.or(p.parent),
        no_parent: p.no_parent || q.no_parent,
        no_notify: p.no_notify || q.no_notify,
        outlive_parent: p.outlive_parent || q.outlive_parent,
        rm: p.rm || q.rm,
        keep: p.keep || q.keep,
        bg: p.bg || q.bg,
        timeout: q.timeout.or(p.timeout),
        prompt: q.prompt.or(p.prompt),
        ..p
    };
    if merged.parent.is_some() && merged.no_parent {
        return Err(RpcError::new("usage", "--parent and --no-parent together", "see `hc run --help`"));
    }
    Ok((merged, json))
}

pub(super) fn handoff_flags_after_task(paths: &Paths, p: HandoffNewArgs) -> Result<(HandoffNewArgs, bool), RpcError> {
    let Some((Cli { cmd: Some(Cmd::Handoff { action: HandoffCmd::New(q) }), json, .. },)) =
        trailing_flags(paths, &["handoff", "new"], &p.argv)?
    else {
        return Ok((p, false));
    };
    if p.prompt.is_some() && q.prompt.is_some() {
        return Err(RpcError::new(
            "usage",
            "the argument '--prompt <PROMPT>' cannot be used multiple times",
            "see `hc handoff new --help`",
        ));
    }
    if p.file.is_some() && q.file.is_some() {
        return Err(RpcError::new(
            "usage",
            "the argument '--file <PATH>' cannot be used multiple times",
            "see `hc handoff new --help`",
        ));
    }
    let merged = HandoffNewArgs {
        argv: q.argv,
        name: q.name.or(p.name),
        cwd: q.cwd.or(p.cwd),
        on: q.on.or(p.on),
        labels: [p.labels, q.labels].concat(),
        keep: p.keep || q.keep,
        prompt: q.prompt.or(p.prompt),
        file: q.file.or(p.file),
    };
    if merged.prompt.is_some() && merged.file.is_some() {
        return Err(RpcError::new(
            "usage",
            "--prompt and --file cannot be used together",
            "see `hc handoff new --help`",
        ));
    }
    Ok((merged, json))
}

/// The task with hc's flags moved out of it, parsed on their own (behind a
/// `--`, so a flag missing its value can't take the template's name).
fn trailing_flags(paths: &Paths, sub: &[&str], argv: &[String]) -> Result<Option<(Cli,)>, RpcError> {
    use clap::CommandFactory;
    if argv.len() < 2 || !matches!(crate::templates::load(paths, &argv[0]), Ok(Some(_))) {
        return Ok(None);
    }
    let cli = Cli::command();
    let mut target = &cli;
    for word in sub {
        let Some(next) = target.find_subcommand(word) else { return Ok(None) };
        target = next;
    }
    let (mut flags, mut task) = (Vec::new(), Vec::new());
    let mut rest = argv[1..].iter();
    while let Some(a) = rest.next() {
        let long = a.strip_prefix("--").map(|l| l.split('=').next().unwrap_or(l));
        match long.and_then(|l| target.get_arguments().chain(cli.get_arguments()).find(|arg| arg.get_long() == Some(l)))
        {
            Some(arg) => {
                flags.push(a.clone());
                if arg.get_action().takes_values() && !a.contains('=') {
                    flags.extend(rest.next().cloned());
                }
            }
            None => task.push(a.clone()),
        }
    }
    if flags.is_empty() {
        return Ok(None);
    }
    let args = std::iter::once("hc".to_string())
        .chain(sub.iter().map(|s| (*s).to_string()))
        .chain(flags)
        .chain(["--".into(), argv[0].clone()])
        .chain(task);
    let help = format!("see `hc {} --help`", sub.join(" "));
    match Cli::try_parse_from(args) {
        Ok(parsed) => Ok(Some((parsed,))),
        Err(e) => Err(RpcError::new("usage", usage_message(&e), help)),
    }
}

/// A run that waited: its output as text (like read), a last line when there
/// is more to say, and the program's exit code as hc's (124: still running).
pub(super) fn ran(r: &Value) -> Result<Option<Out>, RpcError> {
    use std::io::Write;
    let t = r["address"].as_str().unwrap_or("?");
    // An older hc (on another machine) ignores the wait: it only started it.
    if r.get("wait").is_none() {
        let fix = t.split_once('/').map(|(m, _)| format!(": hc machine update {m}")).unwrap_or_default();
        println!("[hc] started as {t}, not waited on: that hc is older{fix}");
        std::process::exit(0);
    }
    let w = &r["wait"];
    let status = w["status"].as_str().unwrap_or("no status");
    let (note, code) = match w["reason"].as_str() {
        Some("timeout") => (Some(format!("still running as {t}: hc wait {t}, hc read {t}")), 124),
        Some("exit") => match (w["exit_code"].as_i64(), w["signal"].as_i64()) {
            (Some(0), _) => (None, 0),
            (Some(c), _) => (Some(format!("{t} exited (exit {c})")), c as i32),
            (_, Some(sig)) => (Some(format!("{t} ended by signal {sig}")), 128 + sig as i32),
            _ => (Some(format!("{t} ended")), 1),
        },
        _ if status == "blocked" => (Some(format!("{t} is blocked: read it, then answer with hc send or hc keys")), 0),
        _ => (Some(format!("{t} is {status}: hc send {t} <text>")), 0),
    };
    let mut text = r["output"].as_str().unwrap_or_default().trim_end().to_string();
    if let Some(first) = r.get("first_message").filter(|f| f["sent"] != true) {
        text.push_str(&format!("\n[hc] first message NOT sent: {}", first["reason"].as_str().unwrap_or("?")));
    }
    if let Some(note) = note {
        text.push_str(&format!("\n[hc] {note}"));
    }
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{}", text.trim_start_matches('\n')).and_then(|_| out.flush());
    std::process::exit(code);
}
