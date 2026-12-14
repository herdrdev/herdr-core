# Machines

Run a program on another machine and come back to it from here.
The program lives there. On Linux with systemd, hc tries to enable lingering
so it survives your last login ending. If the server refuses and logind has a finite stop delay,
adding still succeeds with a warning and `hc machine ls` shows `! stops at logout`.
Run the suggested `sudo loginctl enable-linger -- <user>` on that machine once.
The warning clears automatically when an administrator enables it.

The API reports `keeps_running_after_logout` and `logout_linger_user` in
`hello`, `server.status` and machine results. False means lingering is off
and logind has a finite user stop delay. An infinite or unreadable delay
returns null, as do older cores and other OSes. Checks run in the background
at startup, after the core's own enable attempt, and about every minute.
Until the first check finishes, the result is null.
This reports logout protection, not survival across a reboot.

[Back to the README](../README.md) · [Command reference](commands.md#hc-machine)

## Add a machine over SSH

Use the same target you would give SSH, including a Host from your SSH config:

```sh
hc machine add user@host --name box
hc machine ls
hc run --on box --cwd /srv/app cargo test
```

The target can be any of these:

| You write | ssh connects to |
| --- | --- |
| `vps` | the Host `vps` from `~/.ssh/config` (its user, port and key) |
| `user@10.0.0.7` | `10.0.0.7` as `user`, on port 22 |
| `user@10.0.0.7:2222` | `10.0.0.7` as `user`, on port 2222 |
| `ssh://user@10.0.0.7:2222` | the same, in ssh's own URL form |

A port goes after a colon, as in `user@host:2222`; hc passes it to ssh as `ssh://user@host:2222`.
For a machine you use often, a Host entry keeps the details in one place:

```text
Host box
  HostName 10.0.0.7
  Port 2222
  User user
```

Then `hc machine add box` is enough. The same targets work in Herdr's add-machine dialog, which also lists the Hosts from your SSH config.

Without `--name`, the first host label becomes its name (IPs stay whole), shortened to 32 characters.
Names that are taken or look like terminal ids get a numbered suffix: `t14` becomes `t14-2`.

The other machine needs hc. In an interactive terminal, add asks before copying hc there if it is missing or too old to talk to.
For a script, `hc machine add user@host --name box --install` allows that copy without asking.
When the OS and CPU match, it copies your current build. Otherwise it uses this version's released build for that target.

SSH passwords, codes, and host-key prompts need a person at a terminal.
On Windows, use SSH keys or an SSH agent; hc does not share interactive password logins there.

To reach a separate core session on the same host:

```sh
hc machine add user@host --name sandbox --session scratch
```

Sessions separate terminals and state, not permissions. See [security](security.md).

## Forward an SSH agent into persistent terminals

On a trusted Linux or macOS destination, opt in in that machine's
`~/.config/herdr-core/config.toml`:

```toml
ssh_agent_forwarding = true
```

Restart that destination's core once with `hc server restart` from a normal
terminal, then reconnect the saved machine. The setting is read at core
startup. The destination's `hc connect` and running core must both support it;
older clients and cores still attach without the relay.

Enable OpenSSH agent forwarding for that trusted host in your local SSH config,
using `ForwardAgent yes` or an explicit agent socket path. hc does not enable
forwarding or start an SSH agent for you. Check ordinary `ssh host` first.

New terminals, recovered kept terminals, and `hc exec` receive a stable
`SSH_AUTH_SOCK`, `<core-client-socket>.ssh-agent`. Terminals opened before
enabling the relay need reopening once. The endpoint stays the same after an
SSH reconnect or a core restart; you do not need shell startup scripts or
symlinks to `/tmp/ssh-*`. Explicit per-program environment overrides still win.

Each new agent connection tries the most recently registered live client's
forwarded socket first. Live clients share a single five-second opening budget.
When opening fails or stalls, another live client can supply the connection;
an already delivered request is never retried. Existing channels stay with
their original client and close when it disconnects. This selection can change
which SSH identities programs see. With no provider, agent connections close
immediately; terminals and their programs keep running.

Idle Herdr app/core connections remain live through acknowledged event
heartbeats. A client that sends nothing for `machine_timeout` plus one
heartbeat interval (45 seconds by default) loses its registration until it
reconnects. Opening an upstream socket takes at most 5 seconds, and a proxy
connection closes after 120 seconds without bytes in either direction,
including while waiting for a user to approve signing. Each session permits
64 concurrent proxy connections. Ordinary SSH forwarding must remain usable
for the relay to work; a disconnected laptop cannot sign requests.

This is off by default and is not supported on Windows destinations. Enabling
it gives programs under the destination account, including coding agents,
access to the attached client's SSH identities. See [security](security.md).

## Use another way in

A custom connection command receives a shell line as its last argument.
It must carry stdin and stdout unchanged and ask no questions:

```sh
hc machine add --name box --via 'ssh -i /home/me/.ssh/key -o ProxyJump=bastion user@host'
hc machine add --name sandbox --hidden --via 'fly ssh console -a my-app --pty=false -C'
```

The command runs on your local machine. The shell line runs on the destination and connects to hc there.
Log in with that tool first if it needs credentials.
The temporary marker only helps clients show short-lived machines apart; it does not delete anything for you.

On Windows, `--via` is a program and its arguments (CommandLineToArgvW split,
no shell), with the remote line appended as one argument, no console window.
Double quotes keep an executable path or argument with spaces together.
Unix stays an sh line.
Name the `.exe` explicitly, or use the full path to a `.cmd` shim; bare names
do not search Windows' other executable extensions (PATHEXT).
Type a quoted `--via` command from PowerShell 7 (`pwsh`): Windows PowerShell 5.1
and cmd mangle embedded quotes.

For a WSL distro, without an SSH server:

```powershell
hc machine add --via 'wsl.exe -d Ubuntu -e sh -c' --name wsl
```

### Vercel Sandbox

The `sandbox` CLI does not carry stdin as a plain pipe, so it needs a small helper:
[`via/vercel-sandbox.py`](via/vercel-sandbox.py) (Python 3, macOS or Linux).
Log in with `sandbox login` first, and give the sandbox a timeout long enough for the work:
when it stops, its terminals stop with it.

```sh
sandbox create --name my-box --timeout 1h
hc machine add --name my-box --hidden --install --via '/path/to/vercel-sandbox.py my-box'
hc run --bg --on my-box --cwd /vercel/app npm run build
```

## What runs where

Your local core keeps the machine connection and combines terminal lists and events.
The remote core owns its programs, terminal history, and files.
A local name such as `box` is your name for that connection, not a remote hostname requirement.

```sh
hc run --bg --on box --cwd /srv/app --name build cargo build
hc ls
hc read box/build --lines 100
hc attach box/build
```

A returned address such as `box/t3` points to a terminal on box.
Use the full address when sending, reading, waiting, or attaching from here.
Ctrl+\ leaves an attached terminal without ending its program.

Remote paths start at the remote user's home unless you set a working directory.
Local paths start at your current folder. Prefer explicit remote paths.

## Commands and files without a terminal

Use exec for a short command whose exact output you need:

```sh
hc exec --on box --cwd /srv/app git diff
printf 'hello\n' | hc exec -i --on box cat
```

Use file for remote reads and exact edits:

```sh
hc file read --on box /srv/app/src/main.rs --offset 1 --limit 100
hc file edit --on box /srv/app/config.txt --old 'port=3000' --new 'port=4000'
hc file write --on box /srv/app/note.txt < note.txt
```

Write replaces the whole file and creates parent folders.
Edit requires the old text exactly once. Add context if it is missing or repeated.
Repeat old/new pairs for several edits; all succeed or none do.
`hc put box/build ./report.txt` sends a local file beside that terminal and prints where it landed.
It travels in small pieces, so typing and other calls to that machine keep going on a slow link,
and it takes as long as the link needs. A machine with an hc older than this one gets the file in one piece,
which holds up everything else on its connection and gives up after `machine_timeout`.

## When something goes wrong

- Check `hc machine ls` first. It shows the connection state and the last observed hc version.
- If SSH needs a password or code again, run `hc machine login box` in a terminal. On Windows, fix the keys first and use login to reconnect.
- If hc is missing or incompatible, use `hc machine update box` to copy this hc there and restart that core. Its terminals keep running.
- If the connection closes at once, check that the remote login prints no extra text to stdout. The connection carries a byte protocol, not a terminal session.
- With a custom connection, check that it passes bytes unchanged and does not prompt. Do not request a remote PTY.
- If a socket path is too long, use a shorter session name or socket path. See [state and endpoints](security.md#state-and-endpoints).

Once a machine is added, core retries a lost connection. If SSH authentication fails,
it shows `needs_login` and retries after 2 minutes, then 5 minutes, then every 10 minutes.
Run `hc machine login box` in a terminal to log in and reconnect immediately.
A successful connection resets these delays. Reattach after it returns.
To forget the connection here, use `hc machine rm box`. That does not stop its remote terminals.
