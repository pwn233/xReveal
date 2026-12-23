//! Platform-independent pieces of the frame pipeline (docs/spec/v1.md §3.3).

pub mod fill;
pub mod flat;
pub mod framegen;
pub mod gpu_time;
#[cfg(any(target_os = "windows", test))]
pub mod mjpeg;
pub mod picture;
pub mod signal;
pub mod slot;
pub mod synth_content;
pub mod timing;

use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// What the UI and the video thread share: how to draw, how much to delay, and what happened.
#[derive(Default)]
pub struct VideoShared {
    pub picture: Mutex<picture::PictureSettings>,
    pub delay: Mutex<timing::DelaySettings>,
    pub stats: Mutex<timing::FrameStats>,
    /// How long the picture has been one flat colour (#108).
    pub flat: Mutex<flat::FlatWatch>,
    /// The video pass's own GPU time (#218; macOS only for now).
    pub gpu: Mutex<gpu_time::GpuTime>,
    /// Frame generation (#265): whether it's wanted, and what the video thread is doing with it.
    pub framegen: Mutex<FrameGenShared>,
}

/// Frame generation between the UI and the video thread.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameGenShared {
    /// The setting (the UI writes it).
    pub on: bool,
    /// The Target in fps, or `None` to fill the refresh (the UI writes it).
    pub target: Option<f64>,
    /// How xReveal's engine makes the in-between frames (#303; the UI writes it, the video thread
    /// follows within a pair — it may force this down to Flow when the probe hides Fine motion).
    pub quality: crate::setup::Quality,
    /// Which engine makes the in-betweens (#303; the UI writes what the machine can run, the
    /// video thread writes back what actually runs — a vendor engine that failed to start falls
    /// back to xReveal's with a plain line, ADR 0004).
    pub engine: crate::setup::Engine,
    /// Whether this machine can hold Fine motion: `None` until a probe ran, `Some(false)` when its
    /// pre-pass missed the budget (§4) so the chip hides and the quality falls back to Flow (the
    /// video thread writes it after probing).
    pub fine_ok: Option<bool>,
    /// Whether this machine can hold the MetalFX engine (§4's probe, ADR 0004): `None` until the
    /// video thread probed it, `Some(false)` when it can't — the Engine row hides MetalFX and the
    /// session runs xReveal's (the video thread writes it after probing). macOS only.
    #[cfg(target_os = "macos")]
    pub metalfx_ok: Option<bool>,
    /// The probes' answers in ms a pair (#308), measured this launch or remembered from an
    /// earlier one on the same machine; `None` until known, or when a probe couldn't run.
    /// macOS only: Windows doesn't remember its probe.
    #[cfg(target_os = "macos")]
    pub fine_ms: Option<f64>,
    #[cfg(target_os = "macos")]
    pub metalfx_ms: Option<f64>,
    /// The monitor's refresh rate while it runs, for the Target row's warning (the video thread
    /// writes it; 0 until known).
    pub refresh_hz: f64,
    /// What the video thread is doing (it writes it).
    pub state: framegen::State,
    /// The highest refresh of the window's screen (the UI writes it on macOS, where AppKit is
    /// only asked on the main thread; 0 until known).
    #[cfg(target_os = "macos")]
    pub screen_hz: f64,
    /// The window is minimised (the UI writes it on macOS): generation pauses.
    #[cfg(target_os = "macos")]
    pub minimised: bool,
    /// The window is in Fullscreen (the UI writes it on macOS): generating takes a third drawable.
    #[cfg(target_os = "macos")]
    pub fullscreen: bool,
}

/// Locks a mutex, ignoring poisoning (a panicked holder can't leave these in a broken state).
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// When the process started (set first thing in `main`).
pub static LAUNCH: OnceLock<Instant> = OnceLock::new();

/// Launch → the video surface's first presented frame (black is enough). The ≤ 1 s launch budget
/// (docs/spec/v1.md §4) and the CI smoke launch (`XREVEAL_SMOKE_TEST=1`) both read it.
pub static FIRST_PRESENT: OnceLock<Duration> = OnceLock::new();

/// Launch → Camera access granted, when xReveal had to wait for it (#113): the wait is the
/// person's, not xReveal's, so the performance box counts from the grant instead.
pub static ACCESS_GRANTED: OnceLock<Duration> = OnceLock::new();

/// Records the first present; later calls do nothing.
pub fn mark_first_present() {
    let _ = FIRST_PRESENT.set(LAUNCH.get().map_or(Duration::ZERO, Instant::elapsed));
}

/// Camera access came during this run, before any picture: time the picture from now.
pub fn mark_access_granted() {
    if FIRST_PRESENT.get().is_none() {
        let _ = ACCESS_GRANTED.set(LAUNCH.get().map_or(Duration::ZERO, Instant::elapsed));
    }
}

/// How long the first picture took, and from what: launch, or the Camera access granted after it.
pub fn time_to_picture(first: Option<Duration>, granted: Option<Duration>) -> Option<(&'static str, Duration)> {
    let first = first?;
    Some(match granted {
        Some(granted) => ("access → picture", first.saturating_sub(granted)),
        None => ("launch → picture", first),
    })
}

#[cfg(test)]
mod tests {
    use super::time_to_picture;
    use std::time::Duration;

    #[test]
    fn a_wait_for_camera_access_isnt_counted_as_launch_time() {
        let ms = Duration::from_millis;
        assert_eq!(time_to_picture(None, None), None, "no picture yet");
        assert_eq!(time_to_picture(Some(ms(430)), None), Some(("launch → picture", ms(430))));
        // Seen on the MacBook: 483 s "launch → picture" after waiting on the access prompt.
        assert_eq!(time_to_picture(Some(ms(483_671)), Some(ms(483_200))), Some(("access → picture", ms(471))));
    }
}
