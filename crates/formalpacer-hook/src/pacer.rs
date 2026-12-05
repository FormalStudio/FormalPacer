//! The limiter. It sleeps before present until the next deadline, keeping deadlines on one
//! cadence so frames leave at even intervals, and records every frame for the app. A frame that
//! comes after its deadline is never slept (see [`next_deadline`] for the cadence after it).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use formalpacer_shm::{Mapping, Sample, VrrState, now_ns};

use crate::game::Game;
use crate::hotkey::Hotkey;
use crate::overlay::{self, Bitmap, Text};

/// A cap the app has not refreshed for this long is dropped: the app was closed or crashed.
const STALE_NS: u64 = 3_000_000_000;
/// The last stretch before a deadline is spun rather than slept, because a timer wakeup can land
/// up to a few tens of microseconds late.
const SPIN_NS: u64 = 250_000;

static X11_WINDOW: AtomicU32 = AtomicU32::new(0);

/// The overlay's frame rate is counted over this long.
const FPS_WINDOW_NS: u64 = 500_000_000;
/// The overlay's graph moves on this often rather than every frame, which would mean a new
/// picture for the GPU every frame.
const GRAPH_EVERY_NS: u64 = 33_000_000;

/// The window of the newest X11 surface; the app asks the X server where it is.
pub fn note_x11_window(window: u32) {
    X11_WINDOW.store(window, Ordering::Relaxed);
}

/// The size of the newest swapchain; the app matches it against display modes when no
/// compositor says where the window is.
pub fn note_extent(width: u32, height: u32) {
    if let Ok(state) = STATE.lock()
        && let Some(page) = &state.page
    {
        page.set_swap_extent(width, height);
    }
    if let Ok(mut extent) = EXTENT.lock() {
        *extent = (width, height);
    }
}

static EXTENT: Mutex<(u32, u32)> = Mutex::new((0, 0));

/// The overlay picture, and a number that changes whenever the picture does.
#[derive(Clone)]
pub struct Frame {
    pub generation: u64,
    pub bitmap: Arc<Bitmap>,
}

struct State {
    page: Option<Mapping>,
    page_failed: bool,
    last_mark: u64,
    deadline: u64,
    hotkey: Hotkey,
    fps_since: u64,
    fps_frames: u32,
    fps: u32,
    /// The newest frame intervals, for the graph.
    intervals_us: VecDeque<u32>,
    graph_at: u64,
    graph: Vec<u32>,
    frame: Option<(Text, Frame)>,
}

static STATE: Mutex<State> = Mutex::new(State {
    page: None,
    page_failed: false,
    last_mark: 0,
    deadline: 0,
    hotkey: Hotkey::new(),
    fps_since: 0,
    fps_frames: 0,
    fps: 0,
    intervals_us: VecDeque::new(),
    graph_at: 0,
    graph: Vec::new(),
    frame: None,
});

/// What to draw over a swapchain `swap_height` pixels tall this frame, if the overlay is on.
pub fn overlay(swap_height: u32) -> Option<Frame> {
    let mut state = STATE.lock().ok()?;
    let page = state.page.as_ref()?;
    let wanted = page.overlay();
    if !wanted.show {
        return None;
    }
    let now = now_ns();
    let target = page.target(now, STALE_NS);
    if now.saturating_sub(state.graph_at) >= GRAPH_EVERY_NS {
        state.graph_at = now;
        state.graph = state.intervals_us.iter().copied().collect();
    }
    let text = Text {
        fps: state.fps,
        cap: if target > 0 { (1e9 / target as f64).round() as u32 } else { 0 },
        next: 0,
        vrr: wanted.vrr,
        refresh_hz: u32::from(wanted.refresh_hz),
        vrr_min_hz: u32::from(wanted.vrr_min_hz),
        frames_us: state.graph.clone(),
    };
    let scale = overlay::scale_for(swap_height);
    if let Some((shown, frame)) = &state.frame
        && *shown == text
        && frame.bitmap.scale == scale
    {
        return Some(frame.clone());
    }
    let generation = state.frame.as_ref().map_or(1, |(_, f)| f.generation + 1);
    let frame = Frame { generation, bitmap: Arc::new(Bitmap::render(&text, scale)) };
    state.frame = Some((text, frame.clone()));
    Some(frame)
}

pub fn before_present(game: &Game) {
    let Ok(mut state) = STATE.lock() else { return };
    if state.page.is_none() && !state.page_failed {
        match Mapping::create(&game.name, game.steam_app_id) {
            Ok(page) => {
                if let Ok(extent) = EXTENT.lock() {
                    page.set_swap_extent(extent.0, extent.1);
                }
                state.page = Some(page);
                // SAFETY: registers a plain extern "C" function.
                unsafe { atexit(unlink_at_exit) };
            }
            Err(_) => state.page_failed = true,
        }
    }
    if let Some(page) = &state.page {
        page.set_x11_window(X11_WINDOW.load(Ordering::Relaxed));
    }
    let now = now_ns();
    let target = state.page.as_ref().map_or(0, |p| p.target(now, STALE_NS));
    let mut mark = now;
    if target > 0 {
        let deadline = state.deadline;
        if holds(deadline, now, target) {
            sleep_until(deadline);
            mark = now_ns();
        }
        let vrr = state.page.as_ref().is_some_and(|p| p.overlay().vrr == VrrState::On);
        state.deadline = next_deadline(deadline, now, mark, target, vrr);
    } else {
        state.deadline = 0;
    }
    if state.hotkey.pressed(mark)
        && let Some(page) = &state.page
    {
        page.request_toggle();
    }
    state.fps_frames += 1;
    if mark.saturating_sub(state.fps_since) >= FPS_WINDOW_NS {
        if state.fps_since != 0 {
            state.fps = (f64::from(state.fps_frames) * 1e9 / (mark - state.fps_since) as f64).round() as u32;
        }
        state.fps_since = mark;
        state.fps_frames = 0;
    }
    if state.last_mark != 0 {
        let us = |ns: u64| (ns / 1000).min(u64::from(u32::MAX)) as u32;
        let interval_us = us(mark - state.last_mark);
        if state.intervals_us.len() == overlay::GRAPH_FRAMES {
            state.intervals_us.pop_front();
        }
        state.intervals_us.push_back(interval_us);
        if let Some(page) = &state.page {
            page.push(Sample { interval_us, slept_us: us(mark - now) }, mark);
        }
    }
    state.last_mark = mark;
}

/// Whether a frame reaching the limiter at `now` waits for `deadline`. A deadline more than two
/// frames out means the cap just got tighter, and the cadence starts over instead.
pub fn holds(deadline: u64, now: u64, target: u64) -> bool {
    deadline > now && deadline - now <= 2 * target
}

/// The deadline for the frame after one that reached the limiter at `arrived` and left at `left`.
///
/// On a fixed refresh rate a frame up to half an interval late keeps the cadence, so the next one
/// lands on the refresh it was planned for. With VRR there is no refresh to land on: the display
/// shows each frame when it comes, and keeping the cadence would only cut the next frame short
/// after a late one. There a late frame starts the cadence over from when it left.
pub fn next_deadline(deadline: u64, arrived: u64, left: u64, target: u64, vrr: bool) -> u64 {
    let late = if vrr { arrived > deadline } else { left > deadline + target / 2 };
    let on_cadence = deadline != 0 && left + 2 * target >= deadline && !late;
    if on_cadence { deadline + target } else { left + target }
}

fn sleep_until(deadline: u64) {
    if deadline > now_ns() + SPIN_NS {
        sleep_to(deadline - SPIN_NS);
    }
    while now_ns() < deadline {
        std::hint::spin_loop();
    }
}

#[cfg(target_os = "linux")]
fn sleep_to(wake: u64) {
    let ts = libc::timespec {
        tv_sec: (wake / 1_000_000_000) as libc::time_t,
        tv_nsec: (wake % 1_000_000_000) as libc::c_long,
    };
    // SAFETY: absolute sleep on the monotonic clock; an early EINTR return is covered by the spin.
    unsafe { libc::clock_nanosleep(libc::CLOCK_MONOTONIC, libc::TIMER_ABSTIME, &ts, std::ptr::null_mut()) };
}

/// A high resolution waitable timer per thread: `Sleep` rounds up to the 1 to 15.6 ms scheduler
/// tick, far too coarse to hold a frame interval.
#[cfg(windows)]
fn sleep_to(wake: u64) {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer, TIMER_ALL_ACCESS,
        WaitForSingleObject,
    };
    thread_local! {
        static TIMER: HANDLE = {
            // SAFETY: creates an unnamed timer owned by this thread for its lifetime.
            unsafe {
                CreateWaitableTimerExW(
                    std::ptr::null(),
                    std::ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            }
        };
    }
    let wait = wake.saturating_sub(now_ns());
    TIMER.with(|&timer| {
        if timer.is_null() {
            return;
        }
        // Negative due times are relative, in 100 ns units.
        let due = -((wait / 100) as i64);
        // SAFETY: a live timer handle and a due time; the wait returns when it fires.
        unsafe {
            if SetWaitableTimer(timer, &due, 0, None, std::ptr::null(), 0) != 0 {
                WaitForSingleObject(timer, INFINITE);
            }
        }
    });
}

#[cfg(not(any(target_os = "linux", windows)))]
fn sleep_to(wake: u64) {
    std::thread::sleep(std::time::Duration::from_nanos(wake.saturating_sub(now_ns())));
}

unsafe extern "C" {
    fn atexit(f: extern "C" fn()) -> std::ffi::c_int;
}

extern "C" fn unlink_at_exit() {
    if let Ok(state) = STATE.lock()
        && let Some(page) = &state.page
    {
        page.unlink();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u64 = 12_500_000;

    #[test]
    fn a_frame_on_time_keeps_the_cadence() {
        for vrr in [false, true] {
            assert_eq!(next_deadline(100 * T, 99 * T, 100 * T, T, vrr), 101 * T);
        }
    }

    #[test]
    fn a_late_frame_restarts_the_cadence_only_under_vrr() {
        let late = 100 * T + 2_000_000;
        // A fixed refresh rate gets the next frame back on the refresh it was planned for.
        assert_eq!(next_deadline(100 * T, late, late, T, false), 101 * T);
        // With VRR the next frame gets its whole interval.
        assert_eq!(next_deadline(100 * T, late, late, T, true), late + T);
        // Over half an interval late, both start over.
        let later = 100 * T + T;
        assert_eq!(next_deadline(100 * T, later, later, T, false), later + T);
    }
}
