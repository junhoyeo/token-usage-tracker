use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

// Some diagnostics (e.g. cache save failures) fall back to a direct
// eprintln! when no tracing subscriber is guaranteed to be installed, so
// non-TUI commands still surface them. The TUI owns raw mode and the
// crossterm alternate screen for its whole lifetime, and a stray stdio
// write there corrupts the rendered display instead of being visible as a
// normal log line. Diagnostics routed through this module are held until the
// TUI releases the terminal, then written once the normal screen is restored.
static TUI_ACTIVE: AtomicBool = AtomicBool::new(false);
static DEFERRED_STDERR: OnceLock<Mutex<DeferredStderr>> = OnceLock::new();

#[derive(Default)]
struct DeferredStderr {
    messages: Vec<String>,
    codex_scan_warnings: Vec<String>,
    dsh_scan_warnings: Vec<String>,
    zed_observed_growth: bool,
}

impl DeferredStderr {
    fn take(&mut self) -> Vec<String> {
        let mut messages = std::mem::take(&mut self.messages);
        messages.append(&mut self.codex_scan_warnings);
        messages.append(&mut self.dsh_scan_warnings);
        if std::mem::take(&mut self.zed_observed_growth) {
            messages.push(ZED_OBSERVED_GROWTH_NOTE.to_owned());
        }
        messages
    }
}

fn deferred_stderr() -> &'static Mutex<DeferredStderr> {
    DEFERRED_STDERR.get_or_init(|| Mutex::new(DeferredStderr::default()))
}

fn transition_tui_active(active: bool) -> Vec<String> {
    // Coordinate the state transition with routing a diagnostic. Without the
    // shared lock, a writer could observe active, lose a race with the flush,
    // and enqueue a message after the queue had already been drained.
    let mut deferred = deferred_stderr()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    TUI_ACTIVE.store(active, Ordering::Relaxed);

    if active {
        Vec::new()
    } else {
        deferred.take()
    }
}

pub fn set_tui_active(active: bool) {
    for message in transition_tui_active(active) {
        eprintln!("{message}");
    }
}

pub fn is_tui_active() -> bool {
    TUI_ACTIVE.load(Ordering::Relaxed)
}

fn route_stderr(message: String) -> Option<String> {
    let mut deferred = deferred_stderr()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if is_tui_active() {
        deferred.messages.push(message);
        None
    } else {
        Some(message)
    }
}

pub fn emit_or_defer_stderr(message: String) {
    if let Some(message) = route_stderr(message) {
        eprintln!("{message}");
    }
}

// Source diagnostics describe the latest scan. Keep them separate
// from event diagnostics so refreshes replace the complete set and a resolved
// scan clears it.
fn route_scan_warnings(
    messages: Vec<String>,
    slot: fn(&mut DeferredStderr) -> &mut Vec<String>,
) -> Vec<String> {
    let mut deferred = deferred_stderr().lock().unwrap_or_else(|p| p.into_inner());
    if is_tui_active() {
        *slot(&mut deferred) = messages;
        Vec::new()
    } else {
        slot(&mut deferred).clear();
        messages
    }
}

fn route_codex_scan_warnings(messages: Vec<String>) -> Vec<String> {
    route_scan_warnings(messages, |state| &mut state.codex_scan_warnings)
}

const ZED_OBSERVED_GROWTH_NOTE: &str =
    "tokscale: local Zed dates include observed usage growth, dated to the thread update.";

pub(crate) fn note_zed_observed_growth() {
    let mut deferred = deferred_stderr().lock().unwrap_or_else(|p| p.into_inner());
    if is_tui_active() {
        deferred.zed_observed_growth = true;
    } else {
        eprintln!("{ZED_OBSERVED_GROWTH_NOTE}");
    }
}

pub(crate) fn update_dsh_scan_warnings(messages: Vec<String>) {
    for message in route_scan_warnings(messages, |state| &mut state.dsh_scan_warnings) {
        eprintln!("{message}");
    }
}

pub(crate) fn update_codex_scan_warnings(messages: Vec<String>) {
    for message in route_codex_scan_warnings(messages) {
        eprintln!("{message}");
    }
}

#[cfg(test)]
pub(crate) fn take_deferred_stderr_for_test() -> Vec<String> {
    let mut deferred = deferred_stderr()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    deferred.take()
}

/// Sets `TUI_ACTIVE` for the duration of a test and restores the previous
/// value on `Drop`, so an unwind restores it too.
///
/// `TUI_ACTIVE` and the deferred queue behind it are process-global. Restoring
/// them by hand just before a test's final assertion leaks the mutation into
/// every later test in the binary if anything in between panics, and the next
/// test to run then defers diagnostics it expected to see on stderr — a
/// failure with nothing to do with what it asserts. This mirrors
/// `paths::test_env::EnvGuard`, which exists for the same reason.
///
/// `Drop` restores through `transition_tui_active`, which makes the queue
/// follow the state being restored. Restoring to inactive drains whatever the
/// test deferred: restoring through `set_tui_active` would instead `eprintln!`
/// the test's synthetic diagnostics onto the real stderr, and leaving them
/// queued would surface in the next test's `take_deferred_stderr_for_test`.
/// Restoring to *active* leaves the queue alone, because an enclosing active
/// scope still owns the terminal and its deferred diagnostics are owed to the
/// eventual restore, not to this guard.
#[cfg(test)]
pub(crate) struct TuiActiveGuard {
    previous: bool,
}

#[cfg(test)]
impl TuiActiveGuard {
    pub(crate) fn capture() -> Self {
        Self {
            previous: is_tui_active(),
        }
    }

    /// Takes `&mut self` for the same reason `EnvGuard::set` does: it reads
    /// correctly for a method whose whole purpose is to mutate process-global
    /// state, and it keeps the guard's owner from being aliased away.
    pub(crate) fn set(&mut self, active: bool) {
        let _discarded = transition_tui_active(active);
    }
}

#[cfg(test)]
impl Drop for TuiActiveGuard {
    fn drop(&mut self) {
        // One transition, so the queue's fate matches the state actually being
        // restored. Draining unconditionally first would discard diagnostics an
        // enclosing active scope had deferred and still owes its user, turning
        // "restore the previous value" into a silent teardown of state this
        // guard never owned.
        let _discarded = transition_tui_active(self.previous);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    #[serial]
    fn dsh_refresh_replaces_its_warning_without_erasing_codex_diagnostics() {
        let mut restore = TuiActiveGuard::capture();
        let _ = transition_tui_active(false);
        restore.set(true);
        update_codex_scan_warnings(vec!["codex warning".to_string()]);
        update_dsh_scan_warnings(vec!["old DSH warning".to_string()]);
        update_dsh_scan_warnings(vec!["new DSH warning".to_string()]);
        assert_eq!(
            take_deferred_stderr_for_test(),
            ["codex warning", "new DSH warning"]
        );
        update_dsh_scan_warnings(vec!["resolved DSH warning".to_string()]);
        update_dsh_scan_warnings(Vec::new());
        assert!(take_deferred_stderr_for_test().is_empty());
    }

    #[test]
    #[serial]
    fn defers_stderr_until_the_tui_is_inactive() {
        let _restore = TuiActiveGuard::capture();

        assert!(
            transition_tui_active(false).is_empty(),
            "the test must not inherit deferred diagnostics"
        );
        assert!(transition_tui_active(true).is_empty());
        assert!(is_tui_active());

        let marker = "deferred TUI diagnostic".to_string();
        assert!(route_stderr(marker.clone()).is_none());

        assert_eq!(transition_tui_active(false), vec![marker]);
        assert!(!is_tui_active());
        assert!(transition_tui_active(false).is_empty());
        assert_eq!(
            route_stderr("immediate diagnostic".to_string()),
            Some("immediate diagnostic".to_string())
        );
    }

    #[test]
    #[serial]
    fn emits_zed_observed_growth_once_on_tui_exit() {
        let _restore = TuiActiveGuard::capture();
        let _ = transition_tui_active(false);
        assert!(transition_tui_active(true).is_empty());

        note_zed_observed_growth();
        note_zed_observed_growth();

        assert_eq!(transition_tui_active(false), [ZED_OBSERVED_GROWTH_NOTE]);
        assert!(transition_tui_active(false).is_empty());
    }

    #[test]
    #[serial]
    fn codex_scan_warnings_keep_only_the_latest_scan_and_preserve_event_diagnostics() {
        let _restore = TuiActiveGuard::capture();
        let _discarded = transition_tui_active(false);
        assert!(transition_tui_active(true).is_empty());
        assert!(route_stderr("first cache error".to_string()).is_none());
        for _ in 0..100 {
            assert!(route_codex_scan_warnings(vec![
                "old source count".to_string(),
                "old archive count".to_string(),
            ])
            .is_empty());
        }
        assert!(route_stderr("second cache error".to_string()).is_none());
        assert!(route_codex_scan_warnings(vec![
            "latest source count".to_string(),
            "latest archive count".to_string(),
        ])
        .is_empty());
        assert_eq!(
            transition_tui_active(false),
            vec![
                "first cache error",
                "second cache error",
                "latest source count",
                "latest archive count",
            ]
        );
        assert_eq!(
            route_codex_scan_warnings(vec!["immediate warning".to_string()]),
            vec!["immediate warning".to_string()]
        );
        assert!(route_codex_scan_warnings(Vec::new()).is_empty());

        assert!(transition_tui_active(true).is_empty());
        assert!(route_stderr("unrelated cache error".to_string()).is_none());
        assert!(route_codex_scan_warnings(vec!["resolved source warning".to_string()]).is_empty());
        assert!(route_codex_scan_warnings(Vec::new()).is_empty());
        assert_eq!(transition_tui_active(false), vec!["unrelated cache error"]);
        assert!(transition_tui_active(false).is_empty());
    }

    /// The guard's whole reason to exist, mirroring
    /// `paths::test_env::EnvGuard`'s equivalent proof: a panic between
    /// mutating `TUI_ACTIVE` and restoring it must not leak the mutation into
    /// the next test scheduled in this binary.
    #[test]
    #[serial]
    fn tui_active_guard_restores_even_when_the_probe_panics() {
        // Practise what the test preaches: restore on the way out however
        // this test exits.
        let _restore = TuiActiveGuard::capture();
        let _discarded = transition_tui_active(false);

        // The panic below is deliberate. It unwinds on this test's own thread,
        // which libtest already captures, so no process-global panic hook is
        // swapped to keep it out of the output.
        let outcome = std::panic::catch_unwind(|| {
            let mut tui = TuiActiveGuard::capture();
            tui.set(true);
            assert!(route_stderr("deferred by the probe".to_string()).is_none());
            panic!("simulated assertion failure");
        });

        assert!(outcome.is_err(), "the probe closure must have panicked");
        assert!(
            !is_tui_active(),
            "TuiActiveGuard must restore the previous value while unwinding"
        );
        assert!(
            take_deferred_stderr_for_test().is_empty(),
            "TuiActiveGuard must drain what the probe deferred instead of \
             leaving it for the next test"
        );
    }

    /// Restoring is not the same as tearing down. When the captured previous
    /// value is active, an enclosing scope still owns the terminal, and the
    /// diagnostics queued for its eventual restore must outlive this guard.
    #[test]
    #[serial]
    fn tui_active_guard_restoring_an_active_scope_keeps_the_deferred_queue() {
        // The outermost guard is what cleans up: its own previous value is
        // inactive, so its drop drains the queue and clears TUI_ACTIVE however
        // this test exits.
        let mut outer = TuiActiveGuard::capture();
        assert!(
            take_deferred_stderr_for_test().is_empty(),
            "the test must not inherit deferred diagnostics"
        );
        outer.set(true);

        let marker = "deferred inside a nested capture".to_string();
        {
            let mut nested = TuiActiveGuard::capture();
            assert!(
                nested.previous,
                "the nested guard must capture the enclosing active state"
            );
            nested.set(true);
            assert!(route_stderr(marker.clone()).is_none());
        }

        assert!(
            is_tui_active(),
            "restoring an active previous value must leave the TUI active"
        );
        assert_eq!(
            take_deferred_stderr_for_test(),
            vec![marker],
            "restoring an active scope must not discard the diagnostics that \
             scope still owes its eventual terminal restore"
        );
    }
}
