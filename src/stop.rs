//! Turns Ctrl-C and `kill` into a flag, so that work can end cleanly.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);
static CRITICAL: AtomicUsize = AtomicUsize::new(0);

pub fn flag() -> &'static AtomicBool {
    &STOP
}

pub fn requested() -> bool {
    STOP.load(Ordering::Relaxed)
}

#[cfg(unix)]
extern "C" fn handle(signal: libc::c_int) {
    // Asking twice means now. But a closed terminal sends SIGHUP twice by
    // itself: once from the shell and once from the kernel.
    if STOP.swap(true, Ordering::Relaxed) && signal != libc::SIGHUP {
        end_by(signal);
    }
}

#[cfg(unix)]
extern "C" fn handle_unless_critical(signal: libc::c_int) {
    if CRITICAL.load(Ordering::SeqCst) == 0 {
        end_by(signal);
    }
    STOP.store(true, Ordering::Relaxed);
}

#[cfg(unix)]
fn end_by(signal: libc::c_int) {
    // `raise` is async-signal-safe; restoring the default disposition
    // from inside the handler is not, so only raise and let the
    // previously installed default (or a second signal) terminate.
    unsafe {
        libc::raise(signal);
    }
}

/// While one of these exists, `on_terminate_unless_critical` holds off.
pub struct Critical;

impl Critical {
    pub fn enter() -> Self {
        CRITICAL.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Critical {
    fn drop(&mut self) {
        CRITICAL.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(unix)]
fn catch(signals: &[libc::c_int], handler: extern "C" fn(libc::c_int)) {
    for s in signals {
        unsafe { libc::signal(*s, handler as *const () as libc::sighandler_t) };
    }
}

/// Ctrl-C sets the flag; a second one ends the program.
pub fn on_interrupt() {
    #[cfg(unix)]
    catch(&[libc::SIGINT], handle);
}

/// The same for being killed or losing the terminal.
pub fn on_terminate() {
    #[cfg(unix)]
    catch(&[libc::SIGTERM, libc::SIGHUP], handle);
}

/// End at once as usual, except while something critical is going on: then
/// only set the flag.
pub fn on_terminate_unless_critical() {
    #[cfg(unix)]
    catch(
        &[libc::SIGINT, libc::SIGTERM, libc::SIGHUP],
        handle_unless_critical,
    );
}

/// Wait for `time`, or until `cancel` is set.
pub fn sleep(time: Duration, cancel: &AtomicBool) {
    let end = Instant::now() + time;
    while !cancel.load(Ordering::Relaxed) {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}
