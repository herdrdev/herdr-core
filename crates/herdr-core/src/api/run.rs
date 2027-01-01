//! `terminal.run`: start a program or template, and with `wait` see it through like a shell.

use super::*;

pub(super) async fn terminal_run(core: Ctx<'_>, mut p: RunParams) -> Result<RunResult, RpcError> {
    if p.handoff {
        if p.parent.is_some() {
            return Err(RpcError::invalid_params("handoff terminals cannot have a parent"));
        }
        if p.wait {
            return Err(RpcError::invalid_params("handoff does not wait"));
        }
        if p.argv.is_empty() && p.line.is_none() {
            return Err(RpcError::invalid_params("give a command or template to hand off to"));
        }
        p.no_parent = true;
        p.outlive_parent = true;
        p.no_notify = true;
    }
    // A template is found only by template lookup, never by terminal name.
    let template = match p.argv.first() {
        Some(name) => crate::templates::load(&core.paths, name)?,
        None => None,
    };
    let prompt = p.prompt.take();
    let first = match &template {
        Some(t) => {
            let task = [p.argv[1..].join(" "), prompt.unwrap_or_default()]
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            Some(crate::templates::first_message(t, &task))
        }
        None => prompt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
    };
    match (&template, p.line.take(), p.argv.is_empty()) {
        // A shell line (VAR=value prefixes, quotes, ~); sh replaces itself with a single command.
        (Some(t), None, _) => p.argv = vec!["sh".into(), "-c".into(), t.command.clone()],
        // The shell is this machine's: the caller may be on another kind.
        (None, Some(line), true) => p.argv = crate::platform::shell_line(&line),
        (None, None, true) => p.argv = crate::config::load(&core.paths.config)?.shell()?,
        (None, None, false) => {}
        _ => return Err(RpcError::invalid_params("give argv or line, not both")),
    }
    let quiet_ready = template.as_ref().is_some_and(|t| t.ready_when_quiet);
    let handoff = p.handoff;
    let caller = p.caller.clone();
    let timeout = if p.wait { Some(wait_timeout(core, p.timeout)?) } else { None }; // checked before it starts
    if p.wait {
        // A pager in a real terminal waits for a person: a waited run would hang on it.
        for pager in ["PAGER", "GIT_PAGER", "GH_PAGER"] {
            p.env.insert(pager.into(), "cat".into());
        }
    }
    let (mut started, removal) = start(core, p, template).await?;
    if started.parent.as_ref().is_some_and(|p| p.contains('/')) && from_afar(core) {
        started.parent = caller.clone();
    }
    let id = started.id();
    let first_message = match first.filter(|text| !text.is_empty()) {
        Some(text) => Some(core.first_message(id, quiet_ready, &text, caller.as_deref(), handoff).await),
        None => None,
    };
    if let Some(failed) = first_message.as_ref().filter(|f| !f.sent) {
        let mut st = core.lock();
        if let Some(t) = st.reg.terminals.get_mut(&id) {
            t.first_message = Some(failed.clone());
            core.save(&st);
        }
    }
    let waited = match timeout {
        None => Ok((None, None)),
        Some(timeout) => {
            // A template's task: wait for the turn it started, not the idle before it.
            let after_turn = first_message.as_ref().and_then(|f| f.turn);
            let spec = WaitSpec { output: None, timeout, after_turn };
            tokio::select! {
                biased;
                () = crate::server::request_cancelled() => Err(crate::server::cancelled()),
                r = watch(core, caller.clone(), id, spec) => {
                    let full_screen = core.lock().screens.get(&id).is_some_and(|s| s.alt_screen());
                    let read = ReadParams {
                        terminal: crate::terminals::address(id),
                        caller: None,
                        lines: if full_screen { 0 } else { FINISHED_LINES },
                    };
                    let text = tail(terminal_read(core, read).await.map(|r| r.text).unwrap_or_default(), id);
                    has_seen(core, caller.as_deref(), id);
                    Ok((Some(r), Some(text)))
                }
            }
        }
    };
    drop(removal);
    core.flush_saved().await?;
    let (wait, output) = waited?;
    Ok(RunResult { terminal: Public(started), first_message, wait, output })
}

/// Output a run hands back: at most `RUN_OUTPUT` bytes, whole lines from the
/// end (errors are at the end), saying where the rest is.
pub(crate) fn tail(text: String, id: u32) -> String {
    const RUN_OUTPUT: usize = 50_000;
    if text.len() <= RUN_OUTPUT {
        return text;
    }
    let mut from = text.len() - RUN_OUTPUT;
    while !text.is_char_boundary(from) {
        from += 1;
    }
    let from = text[from..].find('\n').map_or(from, |at| from + at + 1);
    format!(
        "[hc] earlier output cut: hc read {} --lines {FINISHED_LINES}\n{}",
        crate::terminals::address(id),
        &text[from..]
    )
}

/// A stopping core starts nothing: whatever it started now would outlive the stop.
pub(crate) fn not_stopping(st: &crate::runtime::State) -> Result<(), RpcError> {
    match st.stopping {
        true => Err(RpcError::new("unavailable", "the core is stopping", "run it again once it has stopped")),
        false => Ok(()),
    }
}

struct RemoveAfterRun<'a> {
    core: &'a Core,
    id: u32,
}

impl Drop for RemoveAfterRun<'_> {
    fn drop(&mut self) {
        let mut st = self.core.lock();
        st.waited_removals.remove(&self.id);
        if st.reg.terminals.get(&self.id).is_some_and(|t| !t.is_live()) {
            self.core.remove(&mut st, self.id);
        }
    }
}

async fn start<'a>(
    core: &'a Arc<Core>,
    p: RunParams,
    template: Option<crate::templates::Template>,
) -> Result<(Terminal, Option<RemoveAfterRun<'a>>), RpcError> {
    not_stopping(&core.lock())?;
    core.ensure_holder().await.map_err(|e| {
        RpcError::new(
            "unavailable",
            format!("no holder: {e}"),
            "run hc server restart on this machine, then retry; see holder.log and core.log in the state directory",
        )
    })?;
    let settings = crate::config::load(&core.paths.config)?;
    let (cols, rows) = match p.size {
        Some(size) if size.cols > 0 && size.rows > 0 => (size.cols, size.rows),
        Some(_) => return Err(RpcError::invalid_params("size.cols and size.rows must be at least 1")),
        None => settings.headless()?,
    };
    // A caller on another machine has no folder here: home, then.
    let from_afar = p.caller.as_deref().is_some_and(|c| c.contains('/'));
    let cwd = crate::exec::folder(p.cwd.as_deref(), from_afar);
    let env = child_env(crate::platform::program_env().await, p.env.clone());
    let identity = terminal_identity(&env);
    // Set once, at start: an explicit parent, else the calling terminal.
    let parent = match (&p.parent, &p.caller) {
        (Some(parent), _) => Some(crate::terminals::address(resolve(core, parent)?)),
        // Started from a terminal on the machine that dialed in: `desktop/t3`.
        (None, Some(caller)) if !p.no_parent && from_afar => {
            caller.split_once('/').and_then(|(_, t)| crate::terminals::parse_id(t)).map(|_| caller.clone())
        }
        (None, Some(caller)) if !p.no_parent => crate::terminals::parse_id(caller)
            .filter(|id| core.lock().reg.terminals.contains_key(id))
            .map(crate::terminals::address),
        _ => None,
    };
    let (id, rx) = {
        let mut st = core.lock();
        not_stopping(&st)?;
        let instance = st
            .current()
            .ok_or_else(|| {
                RpcError::new(
                    "unavailable",
                    "no holder: the holder disconnected before the terminal could start",
                    "retry; if it keeps failing, run hc server restart on this machine and check holder.log",
                )
            })?
            .instance
            .clone();
        let new = NewTerminal {
            template,
            die_with_parent: parent.is_some() && !p.outlive_parent,
            parent: parent.map(|p| crate::remote::display_address(&st, &p)),
            notify: !p.no_notify,
            rm: p.rm,
            keep: p.keep,
            name: p.name,
            labels: labels(&p.labels),
            argv: p.argv.clone(),
            cwd: cwd.clone(),
            cols,
            rows,
            sized: p.size.is_some(),
            identity: identity.clone(),
        };
        let id = st.reg.create(new, now_ms())?;
        let mut screen = ghostty_vt::Terminal::new(cols, rows, settings.history_bytes());
        screen.set_xtversion(&identity);
        if let Some(display) = &p.display {
            display.apply(&mut screen);
        }
        st.screens.insert(id, screen);
        let resume = crate::resume::Resume::new(&core.paths.state);
        let (env, scope) = terminal_env(core, id, &cwd, env, resume.as_ref());
        let terminal = st.reg.terminals.get_mut(&id).expect("just created");
        terminal.scope = Some(scope);
        terminal.resume = resume;
        terminal.restart_env = p.env;
        terminal.holder = Some(instance);
        let (tx, rx) = tokio::sync::oneshot::channel();
        st.pending.insert(id, tx);
        if p.wait && p.rm {
            st.waited_removals.insert(id);
        }
        let spawn = proto::Spawn { argv: p.argv, env, cwd, cols, rows };
        // Queue the snapshot before spawning; the next start kills any unrecorded spawn.
        core.save(&st);
        st.link(id).expect("assigned holder").send(&proto::json_frame(proto::SPAWN, id, &spawn));
        (id, rx)
    };
    let removal = if p.wait && p.rm { Some(RemoveAfterRun { core, id }) } else { None };
    let spawn_ms = std::env::var("HC_SPAWN_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000);
    let spawned = tokio::time::timeout(Duration::from_millis(spawn_ms), rx).await;
    let mut st = core.lock();
    match spawned {
        // As it was when it started: with --rm it may already be gone.
        Ok(Ok(Ok(started))) => Ok((started, removal)),
        other => {
            st.pending.remove(&id);
            let keep = st.reg.terminals.get(&id).is_some_and(|t| {
                t.keep && t.is_live() && (t.reason.is_some() || t.pid.is_some() || !matches!(&other, Ok(Ok(Err(_)))))
            });
            if keep {
                let t = st.reg.terminals.get_mut(&id).expect("kept live record");
                if t.pid.is_none() && t.reason.is_none() {
                    t.reason = Some("spawn_pending".into());
                    core.save(&st);
                }
            } else {
                st.screens.remove(&id);
                core.remove(&mut st, id);
            }
            let error = match other {
                Ok(Ok(Err(e))) => e,
                _ => "the holder did not answer".into(),
            };
            Err(RpcError::new("spawn_failed", error, "check the program name and cwd"))
        }
    }
}

/// Per-program runtime fields, shared by initial runs and replacement shells.
pub(crate) fn terminal_env(
    core: &Core,
    id: u32,
    cwd: &str,
    mut env: BTreeMap<String, String>,
    resume: Option<&crate::resume::Resume>,
) -> (BTreeMap<String, String>, String) {
    env.insert("HC_TERMINAL_ID".into(), crate::terminals::address(id));
    env.insert("HC_TERMINAL_SOCKET".into(), core.paths.socket.display().to_string());
    let scope = crate::sweep::token();
    env.insert(crate::sweep::VAR.into(), scope.clone());
    // Preserve the requested spelling, including symlinks.
    env.insert("PWD".into(), cwd.into());
    if let Some(resume) = resume {
        env.insert(crate::resume::TOKEN.into(), resume.token().into());
    }
    (env, scope)
}

pub(crate) fn terminal_identity(env: &BTreeMap<String, String>) -> String {
    format!(
        "{} {}",
        env.get("TERM_PROGRAM").map_or("", String::as_str),
        env.get("TERM_PROGRAM_VERSION").map_or("", String::as_str)
    )
    .trim()
    .to_string()
}

/// The core's environment with its own terminal identity and explicit client overrides.
pub(crate) fn child_env(base: BTreeMap<String, String>, extra: BTreeMap<String, String>) -> BTreeMap<String, String> {
    let identity_key =
        |key: &str| IDENTITY_VARS.iter().copied().find(|name| crate::platform::environment_key_eq(key.as_ref(), name));
    let mut env: BTreeMap<String, String> = base
        .into_iter()
        .filter(|(k, _)| {
            identity_key(k).is_none()
                && !["HC_TERMINAL_ID", crate::sweep::VAR, crate::sweep::RUNTIME].contains(&k.as_str())
        })
        .collect();
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("COLORTERM".into(), "truecolor".into());
    env.insert("TERM_PROGRAM".into(), "ghostty".into());
    let extra = extra.into_iter().map(|(key, value)| (identity_key(&key).map_or(key, str::to_owned), value)).collect();
    crate::platform::merge_env(&mut env, extra);
    env.retain(|key, _| !crate::platform::resume_env(key.as_ref()));
    if let Ok(session) = std::env::var("HC_SESSION") {
        env.insert("HC_SESSION".into(), session);
    }
    if let Some(lang) = crate::locale::for_programs(&env) {
        env.insert("LANG".into(), lang); // a core started from Finder has none
    }
    if env.get("TERM_PROGRAM").is_some_and(|p| p == "herdr") {
        env.insert("TERM_PROGRAM".into(), "ghostty".into());
        env.remove("TERM_PROGRAM_VERSION"); // the version belonged to whatever we replaced
    }
    if env.get("TERM_PROGRAM").is_some_and(|p| p == "ghostty") {
        env.entry("TERM_PROGRAM_VERSION".into()).or_insert_with(|| ghostty_vt::VERSION.into());
    }
    env
}

#[cfg(test)]
mod tests {
    #[test]
    fn child_env_replaces_herdr_and_preserves_an_explicit_empty_ghostty_version() {
        let (program, version) = if cfg!(windows) {
            ("term_program", "term_program_version")
        } else {
            ("TERM_PROGRAM", "TERM_PROGRAM_VERSION")
        };
        for (name, requested, expected) in [("herdr", "0.9.3", ghostty_vt::VERSION), ("ghostty", "", "")] {
            let overrides = [(program.into(), name.into()), (version.into(), requested.into())].into();
            let env = super::child_env(Default::default(), overrides);
            assert_eq!(env["TERM_PROGRAM"], "ghostty");
            assert_eq!(env["TERM_PROGRAM_VERSION"], expected);
        }
    }

    #[test]
    fn client_environment_cannot_override_the_resume_token() {
        let mut overrides = std::collections::BTreeMap::from([(crate::resume::TOKEN.into(), "client".into())]);
        if cfg!(windows) {
            overrides.insert("osc7577_token".into(), "client".into());
        }
        let env = super::child_env(Default::default(), overrides);
        assert!(!env.keys().any(|key| key.eq_ignore_ascii_case(crate::resume::TOKEN)));
    }

    #[test]
    fn a_long_output_keeps_whole_lines_from_its_end_even_mid_character() {
        let text = "é".repeat(30_000) + "\nlast line";
        let cut = super::tail(text, 7);
        assert!(cut.starts_with("[hc] earlier output cut: hc read t7") && cut.ends_with("\nlast line"));
        assert_eq!(super::tail("short".into(), 7), "short");
    }
}
