# herdr-core changelog

## [0.1.22-qt.6] - 2026-11-30

### New
- **Mail says how to pass a message on.** Next to `reply=`, each message an agent gets shows `forward="hc mail send AGENT TEXT --in m42"`, so the helper's answer comes back in the same conversation. Passing your own message on marks it read (✓✓) while its answer is still owed: `hc mail reply` without an id and the reminder on `hc mail send owner` keep pointing to it until it is answered. (#5)

### Fixed
- **`hc server restart` no longer types a message twice into an agent.** A message being typed is finished, Enter included, before the core restarts, and mail waiting behind another `hc send` no longer holds the restart up. (#5)
- **An agent restarted in a loop without job control (`sh loop.sh` running `while :; do claude; done`) gets its unread mail again**, and nothing is typed into the loop's pause between two agents, also after a core restart or crash. (#5)

## [0.1.22-qt.5] - 2026-11-30

### New
- **Mail between agents and you.** `hc mail send`, `reply`, `ack`, `ls` and `label`: messages kept until read, with threads, that agents answer from their envelope. Quoterm shows them in its Mail window.
- **macOS asks for folder access once, not after every core update.** Releases are signed with Quoterm's own certificate, which the core checks; the privacy prompts name "Quoterm Core".

<!-- 0.1.22-qt.4 was a local build installed by hand, never released. -->

## [0.1.22-qt.3] - 2026-11-29

### New
- **Quoterm's own core.** Installs and updates come from Quoterm's releases (q0tik/quoterm-core), and `hc --version` says `0.1.22-qt.3`. Same terminals, paths and commands as Herdr's 0.1.22, with Herdr's fixes since.

## [0.1.22] - 2026-11-22

### New
- **A subscription can name the documents it wants, instead of receiving every one.** `hc events --doc <name>` (repeatable; a name ending in `*` is a prefix) delivers only those document changes, so a program that watches a single document no longer gets every document change on the machines it watches, and no longer has to filter them out itself. An unfiltered subscriber still hears every document, and existing terminal filters keep their behavior; a subscriber that selects a terminal and also names documents hears both. (#273, thanks @felixzsh)

### Fixed
- **A full disk no longer leaves the core unable to start terminals.** Before, new terminals could fail with "registry writer stopped" until the core restarted. Now saving resumes once there is space again, and send, wait and keys keep working meanwhile. While a save fails, `hc run` reports an error even if the program already started: check `hc ls --all` before running it again. Stopping and restarting the core also work on a full disk. (#249, #270, thanks @sundarshahi)
- **Pasting a big file or screenshot into a terminal on another machine no longer freezes it.** Between updated cores files now travel in pieces, so the terminal and the machine link stay responsive while it sends. Machines on older cores, and pastes relayed through another machine, still send the file in one go.
- A second core with another state folder no longer takes over a core that is already running on the same socket and ends its programs. (#200, thanks @deepcoldy)
- After a reconnect, a remote terminal keeps the size of the window you last used, even when you resize or switch windows while it reconnects. (#271, thanks @tiago-peixoto)
- On Windows, `hc connect` waits for the replies to its requests before it exits when its input ends. (#274, thanks @sundarshahi)
- A program started on another machine can reach the terminal that started it while its first foreground run is still going. (#264, thanks @JinJieBeWater)
- The manual says that `hc exec` ends commands after 60 seconds by default. (#262)

## [0.1.21] - 2026-11-12

### New
- **Remote Linux machines warn when their programs would stop at logout.** Where the machine's login settings end your programs once your last SSH login closes, `hc machine add`, `hc server status` and Herdr's machine list say so, with the one command that fixes it.
- After a reboot, a kept terminal can show its program's last screen above the new shell, so you can see where you were. Turn it on with `restore_screen = true` in config.toml; it's off by default. (#260, thanks @sundarshahi)

### Fixed
- **On Windows, Herdr sees the program running in a PowerShell or cmd terminal,** so agents started from a shell show their name and status, and Ctrl+C on a plain program reports that it stopped. (#70, #72, thanks @yetone)
- **On Windows, terminals start when PowerShell 7 is installed but its folder isn't on PATH.** Before, every new terminal failed. (herdr-app#967)
- **A machine whose SSH login fails, like a passphrase key that isn't in an agent, no longer retries every few seconds.** It shows that it needs a login and retries after 2, 5, then every 10 minutes, so servers with fail2ban or CrowdSec don't ban you. A locked ssh-agent that unlocks later still reconnects by itself, and `hc machine login` reconnects at once.
- Remote Linux cores started over SSH get your login profile's environment, so tools in `~/.local/bin` and the like are found in terminals there. (herdr-app#873)
- Programs that ask whether the terminal can show images get the answer from the Herdr window showing them. (#241, thanks @factory-ain3sh)
- After restarting Herdr while vim or less is open, the pane shows the right screen when the program exits.
- `hc wait` on an agent that crashes or exits says `exit` with its code, as documented. (#221, thanks @connorburgess)
- Calling `hc wait` many times no longer grows the core's memory. (#230, thanks @CMU02)
- Watching a terminal with `hc attach --observe` no longer resizes it. (#199, thanks @deepcoldy)
- After a core crash, apps see each agent's current status. (#183, thanks @abhijit-s)
- The install script works on servers whose temp folder can't run programs, for installs and updates. (#116, thanks @y2hhbw)
- The "line lost; reconnecting" notice shows even when the line drops in the middle of an image. (#236, thanks @aldanor)
- `terminal.list` always includes `machines`, as the schema says. (#235, thanks @CMU02)

## [0.1.20] - 2026-11-10

### New
- `hc server restart --fresh` takes your current shell's environment for new terminals without ending running programs. Run it from a terminal outside Herdr if an agent started Herdr with unwanted settings.
- On Windows, `hc machine add --via` works: it takes a program and its arguments, so WSL can be a machine with `hc machine add --via 'wsl.exe -d Ubuntu -e sh -c' --name wsl`. (#128)

### Fixed
- **On macOS, quitting an app you started from a terminal no longer leaves a "running in background" entry that ends every terminal when you stop it.** Terminals opened before this update keep the old behavior until you close them: stopping such an entry can still end those older terminals, and on macOS 27 an app that left an entry before the update can leave one more. (#140)
- **On macOS, terminals opened after you log out and back in work again:** they find your user, ssh works, and they use the new login's ssh agent. Terminals from before the logout keep running. (#210)
- **On macOS, the core starts separately from the Herdr app, also right after login or a reboot.** Before, it often ended up running inside the app then, so force quitting Herdr ended those terminals.
- Every terminal gets a real terminal type (`TERM=xterm-256color`), also when the command that started it ran in a shell with `TERM=dumb`, like an agent's, so tmux, vim and htop start. (#205)
- `hc machine add` accepts a host whose name looks like a terminal id (`t440s` becomes the machine `t440s-2`), and `hc machine add user@host:2222` typed in a terminal works. (#206)
- On Linux and macOS, when an agent exits back to your shell (bash, zsh, fish), its terminal stops showing the agent's last status. (#166, thanks @jorgeacortes)
- `hc wait --output` finds text that arrived split in the middle of a character. (#129, thanks @chanyang721)
- `hc keep --off` on a terminal that is already gone reports it as finished. (#125, thanks @chanyang721)
- The core no longer spins when a kept terminal with helpers has lost its program. (#124, thanks @chanyang721)
- A message sent from a plain shell on another machine arrives without an agent tag. (#119, thanks @CMU02)
- A command run right while the core restarts no longer fails with "core did not start".
- Agent messages and parent notes wait for you to send or clear an unfinished draft, instead of submitting it with their message. A draft left alone holds messages for at most a minute by default; `draft_wait` in config.toml sets the limit in seconds, and `0` keeps only the quiet pause. Sends to another machine wait too, once both machines are updated. (#64, thanks @pruett)

## [0.1.19] - 2026-11-07

### New
- **On Linux and macOS, programs you deliberately detach keep running when their terminal closes, like in tmux.** A dev server or job started with `nohup`, `setsid` or as a daemon survives closing its pane, so its port may stay busy until you stop it. Windows still ends everything a terminal started. Terminals opened before this update keep the old behavior until they're reopened. (#136)
- **Updates and `hc server restart` keep the environment the core started with.** Running an update from a shell with, say, `NO_COLOR=1` no longer turns colors off in every new terminal. Stopping and starting the core takes a fresh environment. The update to 0.1.19 itself still takes the updater's environment once. (#20, #21, thanks @JJLiebig)

### Fixed
- On older Linux like RHEL or Rocky 8 (systemd 239), the core starts and restarts as a service. (#135, thanks @FredKhayat)
- On Windows, programs installed under a system PATH entry like `%ProgramFiles%\...` (PowerShell 7, Git, starship) are found in terminals, as in Windows Terminal. (herdr-app#631)
- `hc attach` no longer garbles a character that was half printed when you attached. (#144, thanks @sundarshahi)
- A core that's slow to start, right after an update for example, gets 15 seconds before hc reports that it didn't start.

## [0.1.18] - 2026-11-04

### New
- **On macOS, the core is now its own app, Herdr Core.** macOS asks once to let Herdr Core reach your local network (the prompt may say herdr-core) and once for the microphone. After that, programs in your terminals can reach machines on your network (like a model server) and use the mic. Terminals opened before the update need to be reopened once to get this. (#100)
- On macOS, after a later core update, macOS may ask once more about the local network, or terminals opened before that update may need reopening.
- On macOS, if you update with `hc update` in a terminal, run it again when hc asks you to. Herdr's own updates do this for you.
- `hc wait --children` waits for a helper that was given a task when it started until that task is done. (#94)
- Apps can start a terminal at the size and colors of the pane it will show in. (#88, thanks @tajchert)

### Fixed
- A template's first message is retried for up to a minute, and a message that still can't be sent shows in `hc get`. (#85)
- Answers a terminal sends back on its own no longer make an idle viewer take over the terminal's size. (#69)
- On macOS, the core can have many more files open at once (it was limited to 256). (#110)
- `hc ls` and `hc get` show the folder a terminal is in now, not just where it started.
- Templates saved with Windows line endings work.
- Programs no longer get a display whose X or Wayland server is gone. (#78, thanks @baozich)

## [0.1.17] - 2026-11-02

### Fixed
- On macOS, quitting Herdr no longer stops your agents, even when Herdr isn't allowed to run in the background. The core now runs apart from the app. Agents that were already running before the update pick this up the next time they start. (herdr-app#294)
- The core no longer freezes every terminal while it saves to disk.
- On Linux machines without polkit, terminals start right away instead of after 25 seconds. (#62)
- Reading a full-screen agent that waits at a prompt answers at once instead of after 25 seconds, and never scrolls the prompt. (#60)
- A template started on another machine that takes longer than 30 seconds to get ready no longer fails, and its agent can still report back. (#63)
- `hc send` with arguments that aren't valid text says so instead of crashing. (#50)
- Emoji like ✍️ and ❤️ take two cells, as in Ghostty. (#58, thanks @occultsound)

### New
- Add machine takes a port: `hc machine add can@server:2222`. (#66, thanks @sundarshahi)
- Watching a terminal without controlling it (`observe`) can ask to be told when its size changes. (#53)
- The macOS core is signed with Herdr's Developer ID, so permissions you give it stay across updates.
- `hc --skill` shows agents how to run slow commands without blocking themselves.

## [0.1.16] - 2026-10-31

### Fixed
- Terminals no longer freeze when the core falls behind or loses touch with its holder: it reconnects and keeps your programs running. (#47)
- Images in yazi and other programs no longer spill as text over a slow connection.
- Programs pick up the new colors when you change the theme or switch between light and dark. (#46, thanks @geoqiao)
- Adding a Windows machine works in any Windows language, and when its SSH shell is PowerShell. (#49, #23)

### New
- Choose the shell new terminals start with, with `shell = [...]` in config.toml. (#24, thanks @JJLiebig)

## [0.1.15] - 2026-10-30

### New
- Release archives include third-party license notices, also available with `hc --licenses`.

### Fixed
- Kept terminals and their spaces come back after a reboot or shutdown.
- On macOS, new terminals start as login shells, so Homebrew and the rest of your `.zprofile` load.
- The core starts on RHEL, AlmaLinux and Rocky Linux 8. (herdrdev/herdr-app#126)
- A core installed by a package manager, or in a folder you can't write, is no longer offered updates it can't apply, and `hc update` says how to update it. (#22)
- Adding a Windows machine works when Git's `sh` is on its path, and offers to install a missing core. (#23)
- Machines with long host names can be added. (#27)
- Renaming a machine keeps its agents in the window.

## [0.1.14] - 2026-10-29

### Fixed
- The core starts on older systemd versions, including Ubuntu 22.04 and Debian 11. (#18)

## [0.1.13] - 2026-10-29

### New
- Child terminals end when their parent ends by default. Use `--outlive-parent` to keep them running.
- An installable skill teaches agents when to use `hc` and where to find its manual.
- A connection helper lets you use terminals in Vercel sandboxes. (#10)

## [0.1.12] - 2026-10-26

### Fixed
- Joining a running terminal shows the screen the program is actually using, instead of a stale alternate screen.
- On Windows, SSH connections reuse the desktop core when possible, or explain how to connect to it.
- New Windows terminals pick up changes to your environment, such as an updated `PATH`.
- Checking status no longer starts a core that isn't running.

## [0.1.11] - 2026-10-26

### New
- `hc --skill` prints the agent manual, replacing `--agent-help`.
- Windows releases are signed.

### Fixed
- `hc update` restarts an older running core even when the installed binary is already up to date.
- Programs no longer get duplicate resize reports when a viewer is connected.
- On Windows, connecting over SSH no longer opens extra console windows. (#7, thanks @JJLiebig)
- Windows SSH connections no longer try to use unsupported control sockets. (#4, thanks @JJLiebig)
- Development commands run on Windows. (#1, thanks @JJLiebig)
- Joining a running Windows program preserves its keyboard input mode.
- On Windows, the terminal's folder follows the shell when you change directories.
- Machines added to each other no longer echo events back and forth.
- Busy terminals use less CPU and write their saved state less often.

## [0.1.10] - 2026-10-23

### New
- First public release: run terminals, keep them alive, and let agents start, read and talk to each other, locally or over SSH.

### Fixed
- Machines added to each other list their terminals right away.
- Dropped connections always try to reconnect.
- The agent picker groups finished agents with idle ones.
