//! The terminal starting an interactive `hc run`, before its program can ask for colors.

use crate::viewers::Display;

#[cfg(unix)]
pub(crate) fn run_display() -> Option<Display> {
    use crate::attach::parse_rgb;
    use crate::platform::console;
    use std::time::{Duration, Instant};

    if std::env::var_os("TERM").is_some_and(|term| term == "dumb") {
        return None;
    }
    // A background shell job must never read the foreground job's input or change its tty.
    let group = unsafe { libc::getpgrp() };
    if unsafe { libc::tcgetpgrp(0) } != group || unsafe { libc::tcgetpgrp(1) } != group {
        return None;
    }
    let mut saved = unsafe { std::mem::zeroed::<libc::termios>() };
    if unsafe { libc::tcgetattr(0, &mut saved) } != 0 || saved.c_lflag & libc::ICANON == 0 {
        return None;
    }
    // Delay termination or suspension only until the original tty settings are back.
    let mut blocked = unsafe { std::mem::zeroed::<libc::sigset_t>() };
    let mut previous = blocked;
    unsafe { libc::sigfillset(&mut blocked) };
    if unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, &mut previous) } != 0 {
        return None;
    }
    struct Restore(libc::termios, libc::sigset_t);
    impl Drop for Restore {
        fn drop(&mut self) {
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &self.0);
                libc::pthread_sigmask(libc::SIG_SETMASK, &self.1, std::ptr::null_mut());
            }
        }
    }
    let _restore = Restore(saved, previous);
    let mut mode = saved;
    mode.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ECHONL);
    mode.c_cc[libc::VMIN] = 1;
    mode.c_cc[libc::VTIME] = 0;
    let mut input = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    if unsafe { libc::tcsetattr(0, libc::TCSANOW, &mode) } != 0 || unsafe { libc::poll(&mut input, 1, 0) } != 0 {
        return None; // Leave queued input for the shell.
    }
    // One complete OSC reply per canonical read. Bytes typed after a reply stay on the tty.
    mode.c_lflag |= libc::ICANON | libc::IEXTEN;
    mode.c_cc[libc::VEOL] = b'\\';
    mode.c_cc[libc::VEOL2] = 7;
    if unsafe { libc::tcsetattr(0, libc::TCSANOW, &mode) } != 0 {
        return None;
    }
    console::out(b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\");
    let deadline = Instant::now() + Duration::from_millis(150);
    let mut display = Display::default();
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let Some(reply) = console::read_stdin(left.as_millis() as i32) else { break };
        let Some(body) = reply.strip_suffix(b"\x1b\\").or_else(|| reply.strip_suffix(b"\x07")) else { break };
        if let Some(rgb) = body.strip_prefix(b"\x1b]10;") {
            display.fg = parse_rgb(rgb);
        } else if let Some(rgb) = body.strip_prefix(b"\x1b]11;") {
            display.bg = parse_rgb(rgb);
        }
        if display.fg.is_some() && display.bg.is_some() {
            break;
        }
    }
    (display != Display::default()).then_some(display)
}

#[cfg(windows)]
pub(crate) fn run_display() -> Option<Display> {
    // The console's indexed text attributes need not match the outer terminal's default colors.
    None
}
