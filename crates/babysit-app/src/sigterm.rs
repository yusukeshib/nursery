//! SIGTERM (`babysit-app update` stopping the app, `kill`) quits the app the
//! way Quit does. By default the signal ends the process at once, without
//! the quit handlers: the `babysit attach` processes would keep running.
//!
//! A signal handler may do almost nothing, so it only writes a byte to a
//! pipe; a thread waiting on the pipe runs the callback, which asks GPUI
//! to quit on the main thread. The handler resets itself to the default
//! action (`SA_RESETHAND`), so a second SIGTERM ends an app that hangs
//! while it quits.

use std::io::Read as _;
use std::os::fd::IntoRawFd as _;
use std::sync::atomic::{AtomicI32, Ordering};

/// The pipe's write end, for the handler.
static PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_: libc::c_int) {
    let fd = PIPE.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    // SAFETY: write(2) and errno access are async-signal-safe; errno is put
    // back for the code the signal interrupted.
    unsafe {
        let errno = errno_location();
        let saved = *errno;
        let byte = 1u8;
        libc::write(fd, (&raw const byte).cast(), 1);
        *errno = saved;
    }
}

#[cfg(target_vendor = "apple")]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: the calling thread's errno.
    unsafe { libc::__error() }
}

#[cfg(not(target_vendor = "apple"))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: the calling thread's errno.
    unsafe { libc::__errno_location() }
}

/// Runs `quit` (on a thread of its own) on the first SIGTERM to this
/// process. A SIGTERM before `quit` can act waits in the pipe. Call once.
pub fn on_sigterm(quit: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    let (mut reader, writer) = std::io::pipe()?;
    std::thread::Builder::new()
        .name("babysit-app-sigterm".into())
        .spawn(move || {
            let mut byte = [0u8];
            if reader.read_exact(&mut byte).is_ok() {
                quit();
            }
        })?;
    // The write end stays open for the life of the process.
    PIPE.store(writer.into_raw_fd(), Ordering::Relaxed);
    // SAFETY: a zeroed sigaction with an empty mask, a handler that only
    // writes to the pipe, and flags; the old action is not needed.
    let installed = unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESETHAND | libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut())
    };
    if installed != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// The handler stays installed only for the first SIGTERM, so the test
    /// binary's handling of the signal is the default again afterwards.
    #[test]
    fn the_first_sigterm_runs_the_callback_and_restores_the_default() {
        let (tx, rx) = std::sync::mpsc::channel();
        on_sigterm(move || tx.send(()).unwrap()).unwrap();
        // SAFETY: the handler is installed; it only writes to the pipe.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        rx.recv_timeout(Duration::from_secs(10))
            .expect("the callback ran");
        // SAFETY: reads the current action only.
        let current = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            assert_eq!(
                libc::sigaction(libc::SIGTERM, std::ptr::null(), &mut action),
                0
            );
            action.sa_sigaction
        };
        assert_eq!(current, libc::SIG_DFL);
    }
}
