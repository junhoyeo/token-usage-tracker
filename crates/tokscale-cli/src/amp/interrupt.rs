//! While Amp subprocesses run in separate process groups, let the parent
//! clean up those groups before honoring terminal and job shutdown signals.

use std::io;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Mutex;

const SIGNALS: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];
const INACTIVE: libc::c_int = 0;
const ARMED: libc::c_int = -1;
static PENDING_SIGNAL: AtomicI32 = AtomicI32::new(INACTIVE);
static HANDLER: Mutex<Handler> = Mutex::new(Handler {
    users: 0,
    previous: [None; SIGNALS.len()],
});

struct Handler {
    users: usize,
    previous: [Option<libc::sigaction>; SIGNALS.len()],
}

fn redeliver(signal: libc::c_int) {
    unsafe { libc::kill(libc::getpid(), signal) };
}

extern "C" fn record_interrupt(signal: libc::c_int) {
    if PENDING_SIGNAL.compare_exchange(ARMED, signal, Ordering::SeqCst, Ordering::SeqCst)
        == Err(INACTIVE)
    {
        // A handler already in flight can run after the last guard restored
        // the original disposition. Deliver that pending signal again.
        redeliver(signal);
    }
}

impl Handler {
    fn install(&mut self) -> io::Result<bool> {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = record_interrupt as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        PENDING_SIGNAL.store(ARMED, Ordering::SeqCst);
        for (signal, saved) in SIGNALS.into_iter().zip(&mut self.previous) {
            let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
            if unsafe { libc::sigaction(signal, std::ptr::null(), &mut previous) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // Respect explicitly ignored or externally managed signals.
            if previous.sa_sigaction != libc::SIG_DFL {
                continue;
            }
            if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            *saved = Some(previous);
        }
        Ok(self.previous.iter().any(Option::is_some))
    }

    fn restore(&mut self) {
        for (signal, previous) in SIGNALS.into_iter().zip(&mut self.previous) {
            if let Some(previous) = previous.take() {
                unsafe { libc::sigaction(signal, &previous, std::ptr::null_mut()) };
            }
        }
        let signal = PENDING_SIGNAL.swap(INACTIVE, Ordering::SeqCst);
        if signal > 0 {
            redeliver(signal);
        }
    }
}

pub(super) struct InterruptGuard;

impl InterruptGuard {
    pub(super) fn install() -> io::Result<Option<Self>> {
        let mut handler = HANDLER.lock().unwrap();
        if handler.users == 0 {
            match handler.install() {
                Ok(true) => (),
                other => {
                    handler.restore();
                    return other.map(|_| None);
                }
            }
        }
        handler.users += 1;
        Ok(Some(Self))
    }

    pub(super) fn interrupted() -> bool {
        PENDING_SIGNAL.load(Ordering::SeqCst) > 0
    }
}

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        let mut handler = HANDLER.lock().unwrap();
        handler.users -= 1;
        if handler.users == 0 {
            handler.restore();
        }
    }
}
