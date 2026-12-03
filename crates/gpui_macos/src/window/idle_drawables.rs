//! Gives back the spare drawables of a window's `CAMetalLayer` once the window has gone quiet.
//!
//! After a burst of frames the layer keeps its whole pool (three drawables of the window's size,
//! 3.9 MiB each at 1280x800 and 1x) although a window that presents nothing needs only the one on
//! screen. Opt-in per window (`Window::set_release_idle_drawables`).
//!
//! A frame that presents arms one check on the main queue, a second later. If a frame was
//! presented since, the check moves itself to a second after that frame; otherwise it trims the
//! pool and is not armed again until the next frame. A window that is idle therefore runs no
//! timer: a burst of frames costs one wake a second, and the quiet after it one.

use super::MacWindowState;
use dispatch2::{DispatchQueue, DispatchTime};
use parking_lot::Mutex;
use std::{
    sync::Weak,
    time::{Duration, Instant},
};

/// How long a window presents nothing before its spare drawables are given back.
pub(super) const IDLE_AFTER: Duration = Duration::from_secs(1);

/// How many times a window's layer was trimmed, for the tests.
#[cfg(any(test, feature = "test-support"))]
static TRIMS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How many times a window's drawables were given back for being idle.
#[cfg(any(test, feature = "test-support"))]
pub fn idle_drawable_trims() -> usize {
    TRIMS.load(std::sync::atomic::Ordering::SeqCst)
}

#[derive(Default)]
pub(super) struct IdleDrawables {
    pub(super) enabled: bool,
    last_presented: Option<Instant>,
    /// A check is queued on the main queue.
    armed: bool,
}

/// Called after the window's base layer presented a frame.
pub(super) fn presented(state: &mut MacWindowState) {
    if !state.idle_drawables.enabled {
        return;
    }
    state.idle_drawables.last_presented = Some(Instant::now());
    if !state.idle_drawables.armed {
        state.idle_drawables.armed = true;
        schedule(state.self_handle.clone(), IDLE_AFTER);
    }
}

fn schedule(window: Weak<Mutex<MacWindowState>>, delay: Duration) {
    let when = DispatchTime::try_from(delay).expect("a delay of seconds is a dispatch time");
    DispatchQueue::main()
        .after(when, move || check(window))
        .expect("the main queue takes work");
}

fn check(window: Weak<Mutex<MacWindowState>>) {
    let Some(state) = window.upgrade() else {
        return;
    };
    let mut this = state.lock();
    let idle_for = this
        .idle_drawables
        .last_presented
        .expect("a check is armed by a presented frame")
        .elapsed();
    if idle_for < IDLE_AFTER {
        drop(this);
        schedule(window, IDLE_AFTER - idle_for);
        return;
    }
    this.idle_drawables.armed = false;
    if this.idle_drawables.enabled {
        this.renderer.trim_idle_drawables();
        #[cfg(any(test, feature = "test-support"))]
        TRIMS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}
