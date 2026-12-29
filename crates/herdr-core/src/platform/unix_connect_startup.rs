//! Watch the reply side before socket and config lookup can block.

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

pub(crate) struct ConnectStartup {
    _done: UnixStream,
}

impl ConnectStartup {
    pub(crate) fn watch() -> io::Result<Self> {
        let (done, wake) = UnixStream::pair()?;
        std::thread::Builder::new().name("connect-startup".into()).spawn(move || {
            let output = super::console::stdout();
            let mut fds = [
                libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: output.as_raw_fd(), events: libc::POLLHUP | libc::POLLERR, revents: 0 },
            ];
            loop {
                let half_closed = fds[1].fd < 0;
                if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, if half_closed { 25 } else { -1 }) } < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return;
                }
                if fds[0].revents != 0 {
                    return;
                }
                if half_closed || fds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    // Darwin also signals HUP when a socket caller has only stopped sending.
                    let result = unsafe {
                        libc::send(output.as_raw_fd(), std::ptr::null(), 0, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)
                    };
                    if result < 0
                        && matches!(
                            io::Error::last_os_error().raw_os_error(),
                            Some(libc::ENOTSOCK | libc::EPIPE | libc::ECONNRESET | libc::ENOTCONN | libc::EBADF)
                        )
                    {
                        // Setup may still be stuck in a system call. No caller can read a reply.
                        unsafe { libc::_exit(0) };
                    }
                    fds[1].fd = -1;
                }
            }
        })?;
        Ok(Self { _done: done })
    }
}
