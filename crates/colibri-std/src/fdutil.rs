//! Descriptors that the calls of this crate make for themselves (Unix).

// Unsafe by nature: descriptors.
#![allow(unsafe_code)]

use std::io;

/// A pipe, `[read end, write end]`, whose two ends are closed on `exec` from the moment they exist.
///
/// `pipe` followed by `fcntl(F_SETFD, FD_CLOEXEC)` leaves a window in which a thread that starts a
/// program (`process.run`, `std::process::Command`) forks with both ends open, and the program
/// keeps them. Where there is `pipe2` the flag is set by the call itself; elsewhere (macOS) the
/// window is closed as far as the system allows, and the descriptors are the process's own
/// bookkeeping pipes, which a program that is started in that moment would hold but never use.
pub(crate) fn cloexec_pipe() -> io::Result<[libc::c_int; 2]> {
    let mut fds = [0 as libc::c_int; 2];
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    {
        // SAFETY: `fds` has room for the two descriptors `pipe2` writes.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    {
        // SAFETY: `fds` has room for the two descriptors `pipe` writes.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for fd in fds {
            // SAFETY: a descriptor `pipe` just made, which this function owns.
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
                let e = io::Error::last_os_error();
                // SAFETY: both descriptors are this function's and are not used again.
                unsafe {
                    libc::close(fds[0]);
                    libc::close(fds[1]);
                }
                return Err(e);
            }
        }
    }
    Ok(fds)
}

/// Makes `fd` non-blocking (it must be open).
pub(crate) fn set_nonblocking(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: plain calls on a descriptor of the caller's, which the caller keeps open.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn closes_on_exec(fd: libc::c_int) -> bool {
        // SAFETY: `fd` is open in the tests below.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        flags >= 0 && flags & libc::FD_CLOEXEC != 0
    }

    fn close(fds: [libc::c_int; 2]) {
        for fd in fds {
            // SAFETY: descriptors the tests made and are done with.
            unsafe { libc::close(fd) };
        }
    }

    #[test]
    fn both_ends_of_a_pipe_close_on_exec() {
        let fds = cloexec_pipe().expect("a pipe");
        assert!(closes_on_exec(fds[0]), "the read end is inherited");
        assert!(closes_on_exec(fds[1]), "the write end is inherited");
        close(fds);
    }

    #[test]
    fn a_non_blocking_end_has_the_flag_and_the_other_end_does_not() {
        let fds = cloexec_pipe().expect("a pipe");
        set_nonblocking(fds[0]).expect("non-blocking");
        // SAFETY: both are open descriptors of this test.
        let flags = unsafe {
            (
                libc::fcntl(fds[0], libc::F_GETFL),
                libc::fcntl(fds[1], libc::F_GETFL),
            )
        };
        assert!(
            flags.0 & libc::O_NONBLOCK != 0,
            "the end was not made non-blocking"
        );
        assert!(
            flags.1 & libc::O_NONBLOCK == 0,
            "only the end asked for changes"
        );
        close(fds);
    }

    #[test]
    fn a_descriptor_that_is_not_open_is_an_error_not_a_flag_change() {
        // A number no process has open (the limit is far below it), so that no other test can be
        // using it.
        assert!(set_nonblocking(libc::c_int::MAX).is_err());
    }
}
