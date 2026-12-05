use super::*;
use crate::home::{HomeCmd, format_remote_err, home_error};

fn ssh_login(paths: &Paths, target: &str) -> Result<(), RpcError> {
    let reach = crate::machines::Reach { target, via: false };
    if at_terminal() {
        crate::machines::login(paths, reach)
    } else {
        crate::machines::login_batch(paths, reach);
        Ok(())
    }
}

pub(super) fn home(
    paths: &Paths,
    action: HomeCmd,
    call: impl Fn(&str, Value) -> Result<Value, RpcError>,
) -> Result<Option<Out>, RpcError> {
    let tty_size = std::io::stdout().is_terminal().then(crate::attach::window_size);
    let value = match action {
        HomeCmd::Serve => unreachable!(),
        HomeCmd::Init(p) => call("home.init", to(&p))?,
        HomeCmd::Stop => call("home.stop", json!({}))?,
        HomeCmd::Invite(p) => {
            let value = call("home.invite", to(&p))?;
            let human = home_output(&value, !p.is_restricted(), tty_size);
            return Ok(Some(Out { json: value, human }));
        }
        HomeCmd::Add(mut p) => {
            let target =
                p.via.clone().or_else(|| p.target.clone().map(crate::machines::ssh_target)).unwrap_or_default();
            if p.via.is_none() {
                p.check = true;
                call("home.add", to(&p))?;
                p.check = false;
                ssh_login(paths, &target).map_err(|err| home_error(format_remote_err(&target, err)))?;
            }
            p.install = !at_terminal();
            add_installing(&target, "home.add", to(&p), &call, |err| RpcError::new("home", err.message, ""))?
        }
        HomeCmd::Ls => call("home.list", json!({}))?,
        HomeCmd::Rm(p) => {
            let value = call("home.rm", to(&p))?;
            return Ok(Some(Out { json: value, human: format!("Removed {} from Home.", p.member) }));
        }
        HomeCmd::Access(p) => call("home.access", to(&p))?,
        HomeCmd::Block(p) => call("home.block", to(&p))?,
        HomeCmd::Status => match client::connect_if_listening(paths)? {
            Some(stream) => client::call(&stream, "home.status", json!({}))?,
            None => to(&crate::home::status_offline(paths)?),
        },
        HomeCmd::Leave => match client::connect_if_listening(paths)? {
            Some(stream) => client::call(&stream, "home.leave", json!({}))?,
            None => to(&crate::home::leave_offline(paths)?),
        },
    };
    Ok(Some(Out { human: home_output(&value, true, tty_size), json: value }))
}

pub(super) fn join_home(
    paths: &Paths,
    mut p: HomeJoinParams,
    call: impl Fn(&str, Value) -> Result<Value, RpcError>,
) -> Result<Out, RpcError> {
    if let Some(target) = &p.target {
        if !crate::home::is_invite_code(target) {
            let target = crate::machines::ssh_target(target.clone());
            ssh_login(paths, &target).map_err(|e| RpcError::new("home", e.message, e.hint))?;
        }
    } else {
        p.target = Some(crate::home::stdin_invite().map_err(home_error)?);
    }
    let value = call("home.join", to(&p))?;
    let human = format!("joined Home as {}", value["joined"].as_str().unwrap_or_default());
    Ok(Out { json: value, human })
}
