//! While Amp subprocesses run in separate process groups, let the parent
//! clean up those groups before honoring the terminal's SIGINT.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

const ACTIVE: usize = 1;
const INTERRUPTED: usize = 2;
static SIGNAL_STATE: AtomicUsize = AtomicUsize::new(0);
static HANDLER: Mutex<Handler> = Mutex::new(Handler {
    users: 0,
    previous: None,
});

struct Handler {
    users: usize,
    previous: Option<libc::sigaction>,
}

extern "C" fn record_interrupt(_: libc::c_int) {
    if SIGNAL_STATE.fetch_or(INTERRUPTED, Ordering::SeqCst) & ACTIVE == 0 {
        // A handler already in flight can run after the last guard restored
        // the original disposition. Deliver that pending signal again.
        unsafe { libc::kill(libc::getpid(), libc::SIGINT) };
    }
}

pub(super) struct InterruptGuard;

impl InterruptGuard {
    pub(super) fn install() -> io::Result<Option<Self>> {
        let mut handler = HANDLER.lock().unwrap();
        if handler.users == 0 {
            let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
            if unsafe { libc::sigaction(libc::SIGINT, std::ptr::null(), &mut previous) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // Respect an explicitly ignored or externally managed SIGINT.
            if previous.sa_sigaction != libc::SIG_DFL {
                return Ok(None);
            }
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = record_interrupt as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            unsafe { libc::sigemptyset(&mut action.sa_mask) };
            SIGNAL_STATE.store(ACTIVE, Ordering::SeqCst);
            if unsafe { libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut()) } != 0 {
                SIGNAL_STATE.store(0, Ordering::SeqCst);
                return Err(io::Error::last_os_error());
            }
            handler.previous = Some(previous);
        }
        handler.users += 1;
        Ok(Some(Self))
    }

    pub(super) fn interrupted() -> bool {
        SIGNAL_STATE.load(Ordering::SeqCst) & INTERRUPTED != 0
    }
}

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        let mut handler = HANDLER.lock().unwrap();
        handler.users -= 1;
        if handler.users == 0 {
            let previous = handler.previous.take().unwrap();
            unsafe { libc::sigaction(libc::SIGINT, &previous, std::ptr::null_mut()) };
            if SIGNAL_STATE.swap(0, Ordering::SeqCst) & INTERRUPTED != 0 {
                unsafe { libc::kill(libc::getpid(), libc::SIGINT) };
            }
        }
    }
}
