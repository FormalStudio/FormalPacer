//! Choosing the frame rate to hold.
//!
//! The layer reports, per frame, how long the game needed (`work`, the interval minus the time
//! the layer slept). The 95th percentile of that over the last two seconds is what the game can
//! sustain. The plan keeps 8% of it in reserve so ordinary scene changes never touch the cap,
//! then picks:
//!
//! - Fixed refresh: the largest whole fraction of the refresh rate the game can hold (144, 72,
//!   48, 36 on a 144 Hz panel). Every frame then stays on screen for the same number of
//!   refreshes, which is the console 30/40/60 rule.
//! - VRR on: anything inside the panel's VRR window is smooth, so the plan holds just under the
//!   refresh rate when the game is fast (`r - r²/3600`, which keeps frames inside the window
//!   instead of hitting the vsync wall), and otherwise the highest steady rate in 5 fps steps,
//!   snapped to a fraction of the refresh rate when that costs at most 10%.
//! - Never below the VRR window while VRR is on: under it the driver shows each frame twice or
//!   more, which many panels show as flicker. A game that can just about reach the bottom of the
//!   window is held there with less headroom; one that cannot gets no cap, since no cap helps.
//!
//! On a fixed refresh rate the cap drops as soon as the game can no longer hold it. With VRR it
//! drops only once the game has run slower than it for six seconds, longer than a dip (traffic, a
//! streaming hitch) stays in the stats window: a VRR cap over the game costs nothing, as the
//! limiter never sleeps a frame that is already late and gives the frame after it its whole
//! interval, while a cap chasing the dip would hold the game down after it. Either way the cap
//! rises only after the game has held the higher rate for five seconds.
//!
//! Work under a cap lies. An engine that builds the next frame on other threads while the layer
//! holds the present (BeamNG, Fortnite, Cyberpunk, most big engines) shows almost no work per
//! frame, so it looks able to run far faster than it can. Work plans only the first cap, from
//! frames with none; every cap after it is blind (see [`Pacer::update`]), judged by the rate the
//! game reaches, the same as a cap RTSS holds. A raise that has to be taken back within ten
//! seconds marks the game: from then on the cap rises one step at a time, and after a failed step
//! it waits 30 seconds before trying again, then twice as long after each one that fails, up to
//! five minutes (not at all when the failed raise still got the game past the old cap). Under a
//! blind cap a step that follows another goes twice as far, up to eight steps and a quarter up: a
//! game back from a heavy scene would otherwise spend minutes under a rate it holds.
//!
//! The lie only goes one way: a paced frame's work can read short, never long. So where the layer
//! paces most frames, no raise goes past the rate the 95th percentile of their work allows: a game
//! whose own frames are already late on more than one in twenty at the next cap is not sent there
//! to find out.
//!
//! What a game reaches under a blind cap is read two ways. On a fixed refresh rate it is the median
//! frame's rate, not the average: a lag spike (a burst of slow frames, a network hitch) drags the
//! average far under the cap for as long as it is in the window, and planned from would take a
//! game that holds 144 down to 72 or 20. With VRR it is the rate nine frames in ten keep up with:
//! a cap the game misses on every other frame only adds sleep to the frames that were fast, which
//! is uneven pacing with more latency. A game short of a VRR cap comes down to that rate in 5 fps
//! steps with no further reserve, and one that fails a raise goes back to the cap it held, never
//! under it. A few slow frames move neither rate. Nor does a stutter burst (asset streaming, shader
//! compiles): there the slow tenth runs far under the median frame, which still makes the cap, and
//! a cap at the burst's rate would hold every other frame down to it long after the burst. Such a
//! window is read by its median.
//!
//! Under a blind cap a game that drops far under it (a loading screen, the lobby, a heavy scene)
//! is capped under what it reaches there, and the cap it had is remembered: once the game holds
//! the lower cap, it goes straight back to the old one rather than climbing, and a game still in
//! that scene tries again after 5 seconds, doubling. With VRR one failed try is enough: the game
//! runs this slowly here, and it climbs a step at a time from then on. The drop starts the raise
//! history over.
//!
//! A game nothing measures (an anti-cheat game on Linux, capped through MangoHud) gets
//! the cap a game fast enough for any cap gets ([`unmeasured`]): just under the refresh rate with
//! VRR on, which keeps its frames inside the VRR window, and the refresh rate otherwise.

use formalpacer_shm::Sample;

use crate::display::Display;

const HEADROOM: f64 = 0.92;
/// Lower the cap when the game sustains less than the cap over this factor.
const LOWER_AT: f64 = 0.97;
const RAISE_AFTER_S: f64 = 5.0;
/// How long a game has to run slower than a VRR cap before the cap comes down: longer than a dip
/// stays in the stats window. Above the game a VRR cap costs nothing, as the limiter never sleeps
/// a frame that is already late.
const VRR_SHORT_S: f64 = 6.0;
/// The share of paced frames over which their work bounds a raise.
const PACED: f64 = 0.5;
/// Under a blind cap (see [`Pacer::update`]) the rate a game reaches is all there is, and one
/// hitch takes it a few percent under the cap for as long as the hitch is in the stats window:
/// a game falls short only when it stays under the cap longer than that.
const BLIND_SHORT_S: f64 = WINDOW_S + 0.5;
/// A game this far under the cap it had before a raise is in a loading screen or a replay, which
/// says nothing about the raise.
const BLIND_SCENE: f64 = 0.9;
/// Under VRR, a slow tenth of frames this far under the median frame is a stutter burst, not the
/// game's pace. Fortnite holding 205 with a burst in the window read 205 median and 116 for nine
/// frames in ten, and was capped at 135.
const BURST: f64 = 0.9;
/// How long the stats take to hold only frames from after a change (the stats window, and the
/// second PresentMon takes to report a frame): after a new blind cap, or a game coming back to
/// the front.
pub const SETTLE_S: f64 = WINDOW_S + 1.0;
/// A cap lowered this soon after it was raised was a raise the game could not hold.
const FAILED_WITHIN_S: f64 = 10.0;
const BACKOFF_START_S: f64 = 30.0;
const BACKOFF_MAX_S: f64 = 300.0;
/// The most steps one raise takes while stepping. Fortnite capped at 105 after a match loaded
/// took 150 seconds of single steps to reach the 180 it held.
const MAX_STRIDE: u32 = 8;
const WINDOW_S: f64 = 2.0;
const MIN_FPS: f64 = 20.0;
/// Frames longer than this are loading hitches or alt-tabs, not the game's pace.
const HITCH_US: u32 = 250_000;
const VRR_FALLBACK_MIN: f64 = 48.0;
/// Snap to a refresh fraction under VRR only when it costs at most this share of the free rate.
const SNAP_TOLERANCE: f64 = 0.90;
/// A game whose slowest 1% of frames and its work both stay within this of its average holds
/// that rate by itself.
const STEADY: f64 = 0.95;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CapKind {
    /// Just under the refresh rate with VRR on.
    VrrCeiling,
    /// A steady rate inside the VRR window.
    VrrSteady,
    /// The refresh rate divided by `n`.
    Fraction(u32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cap {
    pub fps: f64,
    pub kind: CapKind,
}

impl Cap {
    pub fn interval_ns(&self) -> u64 {
        (1e9 / self.fps).round() as u64
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    pub avg_fps: f64,
    /// The median frame interval as a rate: what most frames run at, which a lag spike of a few
    /// slow frames barely moves while it drags the average down for as long as it is in the window.
    pub median_fps: f64,
    /// The 99th percentile frame interval as a rate (the usual "1% low").
    pub low_fps: f64,
    /// The 90th percentile frame interval as a rate: what nine frames in ten keep up with. A few
    /// slow frames do not move it; a game that runs slower than a cap on more than one frame in
    /// ten does.
    pub steady_fps: f64,
    /// The share of frames the limiter slept before. Where it is high, the work is the layer's
    /// own measure: an engine that works on other threads makes it read short, never long.
    pub paced: f64,
    /// What the game could run at with no cap, from the 95th percentile of its work.
    pub capacity_fps: f64,
    pub frames: usize,
    pub span_s: f64,
}

/// Stats over the newest `WINDOW_S` seconds of `samples` (oldest first).
pub fn stats(samples: &[Sample]) -> Stats {
    let mut intervals = Vec::new();
    let mut works = Vec::new();
    let mut slept = 0usize;
    let mut span = 0u64;
    for s in samples.iter().rev() {
        if s.interval_us == 0 || s.interval_us > HITCH_US {
            continue;
        }
        span += u64::from(s.interval_us);
        intervals.push(s.interval_us);
        works.push(s.work_us().max(1));
        slept += usize::from(s.slept_us > 0);
        if span as f64 >= WINDOW_S * 1e6 {
            break;
        }
    }
    if intervals.is_empty() {
        return Stats::default();
    }
    let span_s = span as f64 / 1e6;
    Stats {
        avg_fps: intervals.len() as f64 / span_s,
        median_fps: 1e6 / f64::from(percentile(&mut intervals, 0.5)),
        low_fps: 1e6 / f64::from(percentile(&mut intervals, 0.99)),
        steady_fps: 1e6 / f64::from(percentile(&mut intervals, 0.9)),
        paced: slept as f64 / intervals.len() as f64,
        capacity_fps: 1e6 / f64::from(percentile(&mut works, 0.95)),
        frames: intervals.len(),
        span_s,
    }
}

fn percentile(values: &mut [u32], p: f64) -> u32 {
    values.sort_unstable();
    let i = ((values.len() - 1) as f64 * p).round() as usize;
    values[i]
}

/// What the game can sustain. A game locked to the refresh rate by vsync spends the rest of each
/// frame blocked in present, which reads as work; it can do at least the refresh rate. The same
/// goes for a game holding a steady rate of its own (its own limiter, or the driver's) with
/// nothing left to spare: the wait is in its work, so it can do at least that rate, and keeping
/// headroom under it would cap it below a rate it already holds evenly.
pub fn capacity(stats: &Stats, refresh_hz: f64) -> f64 {
    let vsync_locked =
        (stats.avg_fps - refresh_hz).abs() <= refresh_hz * 0.01 && stats.capacity_fps >= refresh_hz * 0.95;
    let self_limited = stats.low_fps >= stats.avg_fps * STEADY && stats.capacity_fps <= stats.avg_fps / STEADY;
    if vsync_locked {
        stats.capacity_fps.max(refresh_hz / HEADROOM)
    } else if self_limited {
        stats.capacity_fps.max(stats.avg_fps.round() / HEADROOM)
    } else {
        stats.capacity_fps
    }
}

/// The best cap for a game that sustains `capacity_fps` on `display`. `None` when the game is
/// too slow for any cap to help.
pub fn plan(capacity_fps: f64, display: &Display) -> Option<Cap> {
    plan_budget(capacity_fps * HEADROOM, display)
}

/// The cap for a game whose frames nothing measures: the one a game that can run faster than any
/// cap gets on `display`.
pub fn unmeasured(display: &Display) -> Option<Cap> {
    plan_budget(f64::INFINITY, display)
}

/// The best cap at or under `budget` fps.
fn plan_budget(budget: f64, display: &Display) -> Option<Cap> {
    let refresh = display.refresh_hz;
    if display.vrr_active() {
        let (vrr_min, vrr_max) = display.vrr_range.unwrap_or((VRR_FALLBACK_MIN, refresh));
        let ceiling = (refresh.min(vrr_max) - refresh * refresh / 3600.).floor();
        if budget >= ceiling {
            return Some(Cap { fps: ceiling, kind: CapKind::VrrCeiling });
        }
        let floor = vrr_min.ceil().max(MIN_FPS);
        if budget >= floor {
            // The small margin keeps a budget that is a multiple of 5 in float error on its step.
            let steady = (((budget + 1e-6) / 5.).floor() * 5.).max(floor);
            let snapped = fraction(refresh, steady).filter(|c| c.fps >= steady * SNAP_TOLERANCE && c.fps >= floor);
            return Some(snapped.unwrap_or(Cap { fps: steady, kind: CapKind::VrrSteady }));
        }
        return (budget / HEADROOM >= floor).then_some(Cap { fps: floor, kind: CapKind::VrrSteady });
    }
    fraction(refresh, budget)
}

/// The largest `refresh / n` at or under `budget`, no lower than `MIN_FPS`.
fn fraction(refresh: f64, budget: f64) -> Option<Cap> {
    (1..=8u32)
        .map(|n| Cap { fps: refresh / f64::from(n), kind: CapKind::Fraction(n) })
        .find(|c| c.fps <= budget + 1e-6 && c.fps >= MIN_FPS)
}

/// The next cap above `current` that [`plan`] could pick.
fn next_step(current: Cap, display: &Display) -> Option<Cap> {
    let top = display.refresh_hz.ceil() as u32 + 1;
    (current.fps.floor() as u32 + 1..=top)
        .filter_map(|budget| plan_budget(f64::from(budget), display))
        .find(|c| c.fps > current.fps + 0.01)
}

/// One game's cap over time, with the hysteresis described above.
#[derive(Debug, Default)]
pub struct Pacer {
    pub cap: Option<Cap>,
    higher_since: Option<f64>,
    short_ticks: u32,
    /// When the game first fell short of the cap, while it still is.
    short_since: Option<f64>,
    /// When the cap last went up, until that raise has held for `FAILED_WITHIN_S`.
    raised_at: Option<f64>,
    /// The cap before that raise.
    raised_from: f64,
    held: Option<Cap>,
    /// When the cap last changed.
    changed_at: f64,
    /// A raise failed: the game's work under a cap is not to be trusted.
    stepping: bool,
    /// How many steps the last raise went up while stepping, 0 after a failed one.
    stride: u32,
    /// No raise before this time, after a failed one.
    blocked_until: f64,
    backoff_s: f64,
    /// Under a blind cap, the cap held before the game dropped far under it, until the game
    /// holds that rate again.
    scene_from: Option<f64>,
    /// How long to wait before the next try back up to `scene_from`, after a failed one.
    scene_wait_s: f64,
}

impl Pacer {
    /// Feeds the newest stats at time `now_s`; returns the cap to hold. `blind` when the work
    /// measured under the cap says nothing: RTSS under PresentMon waits inside the game's frame,
    /// so the work looks exactly as long as the cap's interval, and the layer's own sleep is
    /// overlapped by an engine that works on other threads. Only the rate the game reaches counts. One that holds the cap
    /// may have more to give, which is found out by raising it; one that falls short has shown
    /// what it can do, and is capped under it with the usual headroom.
    pub fn update(&mut self, stats: &Stats, display: &Display, now_s: f64, blind: bool) -> Option<Cap> {
        // Too little data, or a loading screen: hold what we have.
        if stats.span_s < 1.0 || stats.avg_fps < 10. {
            return self.cap;
        }
        let before = self.cap;
        let vrr = display.vrr_active();
        let (short, wanted) = match self.cap {
            // Under a blind cap the rate reached is all there is, and until the window holds only
            // frames from after the last change it is the old cap's.
            Some(_) if blind && now_s - self.changed_at < SETTLE_S => return self.cap,
            Some(current) if blind => {
                // Under VRR a cap is worth its latency only while nearly every frame makes it.
                let even = stats.steady_fps >= stats.median_fps * BURST;
                let reached = if vrr && even { stats.steady_fps } else { stats.median_fps };
                let short = reached < current.fps * LOWER_AT;
                // A paced frame's work can read short but never long: a raise past it fails.
                let room = if stats.paced >= PACED { stats.capacity_fps / LOWER_AT } else { f64::INFINITY };
                let wanted = if !short {
                    match self.scene_from.filter(|from| *from > current.fps + 0.01) {
                        Some(from) => plan_budget(from.min(room), display),
                        // A quarter up at a time, until a raise fails and the raises go a step at
                        // a time.
                        None => plan_budget((current.fps * 1.25).min(room), display)
                            .filter(|c| c.fps > current.fps + 0.01)
                            .or_else(|| next_step(current, display).filter(|c| c.fps <= room))
                            .or(Some(current)),
                    }
                } else if vrr {
                    // The rate nine frames in ten keep is already the margin.
                    plan_budget(reached, display)
                } else {
                    plan(stats.median_fps, display)
                };
                (short, wanted)
            }
            current => {
                let capacity = capacity(stats, display.refresh_hz);
                (current.is_some_and(|c| capacity * LOWER_AT < c.fps), plan(capacity, display))
            }
        };
        let Some(current) = self.cap else {
            self.cap = wanted;
            self.changed_at = now_s;
            return self.cap;
        };
        let wanted_fps = wanted.map_or(0., |c| c.fps);
        if self.raised_at.is_some_and(|t| now_s - t > FAILED_WITHIN_S) {
            self.raised_at = None;
            self.backoff_s = BACKOFF_START_S;
            self.scene_from = self.scene_from.filter(|from| *from > current.fps + 0.01);
        }
        if !self.fits(current, display) {
            self.adopt(wanted);
        } else if short {
            self.short_ticks += 1;
            let since = *self.short_since.get_or_insert(now_s);
            let dwell = match (blind, vrr && self.raised_at.is_none()) {
                (false, _) => 0.,
                (true, true) => VRR_SHORT_S,
                (true, false) => BLIND_SHORT_S,
            };
            if self.short_ticks >= 2 && now_s - since >= dwell {
                let raised = self.raised_at.take().is_some();
                let mut wanted = wanted;
                if raised
                    && blind
                    && vrr
                    && stats.steady_fps >= self.raised_from * BLIND_SCENE
                    && wanted.is_none_or(|c| c.fps < self.raised_from - 0.01)
                {
                    // A raise the game could not hold goes back to the cap it held, not under it.
                    wanted = self.held;
                }
                if raised && self.scene_from.is_some_and(|from| from >= current.fps - 0.01) {
                    if vrr {
                        // The game did not go back to the old scene: it runs this slowly here.
                        // Raises go a step at a time from now on, with the usual waits.
                        self.scene_from = None;
                        self.stepping = true;
                        self.stride = 0;
                        let backoff = if self.backoff_s > 0. { self.backoff_s } else { BACKOFF_START_S };
                        self.blocked_until = now_s + backoff;
                        self.backoff_s = (backoff * 2.).min(BACKOFF_MAX_S);
                    } else {
                        // The way back up to the old cap: the scene has not ended yet.
                        self.scene_wait_s = (self.scene_wait_s * 2.).clamp(RAISE_AFTER_S, BACKOFF_MAX_S);
                        self.blocked_until = now_s + self.scene_wait_s;
                    }
                } else if raised && (!blind || stats.median_fps >= self.raised_from * BLIND_SCENE) {
                    self.stepping = true;
                    self.stride = 0;
                    // Under a blind cap a failed raise costs a few seconds without a cap, and
                    // what the game can do moves with the scene: the next try never waits
                    // minutes, and none at all when the raise got the game past the old cap.
                    let gained = blind && wanted.is_some_and(|c| c.fps > self.raised_from + 0.01);
                    if !gained {
                        let backoff = if self.backoff_s > 0. { self.backoff_s } else { BACKOFF_START_S };
                        self.blocked_until = now_s + backoff;
                        self.backoff_s = (backoff * 2.).min(BACKOFF_MAX_S);
                    }
                } else if blind && stats.median_fps < current.fps * BLIND_SCENE {
                    // Right after a raise, the cap the game last held is the one before it.
                    let held = if raised { self.raised_from } else { current.fps };
                    self.scene_from = Some(self.scene_from.map_or(held, |from| from.max(held)));
                    self.scene_wait_s = 0.;
                    self.stepping = false;
                    self.blocked_until = 0.;
                    self.backoff_s = 0.;
                }
                self.adopt(wanted);
            }
        } else if wanted_fps > current.fps + 0.01 && now_s >= self.blocked_until {
            self.short_ticks = 0;
            self.short_since = None;
            let since = *self.higher_since.get_or_insert(now_s);
            // Back to the cap from before a drop at once: the game has shown it holds that rate.
            let back = self.scene_from.is_some_and(|from| from > current.fps + 0.01);
            if back || now_s - since >= RAISE_AFTER_S {
                let raise = if self.stepping {
                    // Only where the rate reached is the measure: work that lied once is no
                    // ground for a longer step.
                    self.stride = if blind { (self.stride * 2).clamp(1, MAX_STRIDE) } else { 1 };
                    (0..self.stride).fold(Some(current), |cap, _| {
                        let next = cap.and_then(|c| next_step(c, display)).filter(|c| c.fps <= wanted_fps + 0.01);
                        next.or(cap)
                    })
                } else {
                    wanted
                };
                self.adopt(raise);
                self.raised_at = Some(now_s);
                self.raised_from = current.fps;
                self.held = Some(current);
            }
        } else {
            self.short_ticks = 0;
            self.short_since = None;
            self.higher_since = None;
        }
        if self.cap != before {
            self.changed_at = now_s;
        }
        self.cap
    }

    /// Whether `cap` still suits the display: a VRR cap needs VRR on, a fraction needs the
    /// refresh rate it was a fraction of.
    fn fits(&self, cap: Cap, display: &Display) -> bool {
        match cap.kind {
            CapKind::VrrCeiling | CapKind::VrrSteady => display.vrr_active(),
            CapKind::Fraction(_) => display.vrr_active() || is_fraction_of(cap.fps, display.refresh_hz),
        }
    }

    fn adopt(&mut self, cap: Option<Cap>) {
        self.cap = cap;
        self.higher_since = None;
        self.short_ticks = 0;
        self.short_since = None;
    }
}

fn is_fraction_of(fps: f64, refresh: f64) -> bool {
    (1..=8).any(|n| (refresh / f64::from(n) - fps).abs() < 0.01)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::Vrr;

    fn panel(refresh: f64, vrr: Vrr) -> Display {
        Display {
            connector: "DP-1".into(),
            model: None,
            width: 2560,
            height: 1440,
            refresh_hz: refresh,
            max_refresh_hz: refresh,
            vrr,
            vrr_range: Some((48., refresh)),
        }
    }

    fn fps(cap: Option<Cap>) -> f64 {
        cap.map_or(0., |c| (c.fps * 100.).round() / 100.)
    }

    #[test]
    fn fixed_refresh_uses_whole_fractions() {
        let p = panel(144., Vrr::Unsupported);
        assert_eq!(fps(plan(200., &p)), 144.);
        assert_eq!(fps(plan(60., &p)), 48.);
        assert_eq!(fps(plan(100., &p)), 72.);
        assert_eq!(fps(plan(45., &p)), 36.);
        assert_eq!(fps(plan(15., &p)), 0.);
        let p = panel(60., Vrr::Off);
        assert_eq!(fps(plan(58., &p)), 30.);
        assert_eq!(plan(58., &p).map(|c| c.kind), Some(CapKind::Fraction(2)));
    }

    #[test]
    fn vrr_stays_inside_the_window() {
        let p = panel(144., Vrr::Active);
        assert_eq!(plan(200., &p), Some(Cap { fps: 138., kind: CapKind::VrrCeiling }));
        assert_eq!(fps(plan(100., &p)), 90.);
        // 55 would be the steady rate; 48 is a third of 144 but costs more than 10%.
        assert_eq!(fps(plan(60., &p)), 55.);
        // 75 is the steady rate and 72 is half of 144 within 10%: the fraction wins.
        assert_eq!(plan(84., &p), Some(Cap { fps: 72., kind: CapKind::Fraction(2) }));
        // Never under the 48 Hz floor: a game that reaches 48 is held there with less headroom,
        // one that cannot is left alone.
        assert_eq!(fps(plan(50., &p)), 48.);
        assert_eq!(fps(plan(45., &p)), 0.);
        // On a 30-144 panel, 30 is inside the window; 28.8 (a fifth of 144) and 24 are not.
        let mut wide = panel(144., Vrr::Active);
        wide.vrr_range = Some((30., 144.));
        assert_eq!(fps(plan(35., &wide)), 30.);
        assert_eq!(fps(plan(31., &wide)), 30.);
        assert_eq!(fps(plan(28., &wide)), 0.);
        assert_eq!(fps(plan(300., &panel(240., Vrr::Active))), 224.);
    }

    #[test]
    fn an_unmeasured_game_is_held_inside_the_vrr_window() {
        assert_eq!(unmeasured(&panel(144., Vrr::Active)), Some(Cap { fps: 138., kind: CapKind::VrrCeiling }));
        assert_eq!(unmeasured(&panel(240., Vrr::Active)), Some(Cap { fps: 224., kind: CapKind::VrrCeiling }));
        assert_eq!(unmeasured(&panel(60., Vrr::Off)), Some(Cap { fps: 60., kind: CapKind::Fraction(1) }));
    }

    #[test]
    fn exact_refresh_fraction() {
        let p = panel(143.973, Vrr::Unsupported);
        assert_eq!(fps(plan(60., &p)), 47.99);
    }

    /// An uncapped game at `capacity`, with the spread of frame times an uncapped game has.
    fn steady(capacity: f64) -> Stats {
        Stats {
            avg_fps: capacity,
            median_fps: capacity,
            low_fps: capacity * 0.9,
            steady_fps: capacity,
            paced: 0.,
            capacity_fps: capacity,
            frames: 200,
            span_s: 2.,
        }
    }

    #[test]
    fn drops_fast_and_rises_slow() {
        let p = panel(144., Vrr::Unsupported);
        let mut pacer = Pacer::default();
        assert_eq!(fps(pacer.update(&steady(160.), &p, 0., false)), 144.);
        // One short tick is a blip, two are a trend.
        assert_eq!(fps(pacer.update(&steady(100.), &p, 0.25, false)), 144.);
        assert_eq!(fps(pacer.update(&steady(100.), &p, 0.5, false)), 72.);
        // A brief recovery is not enough to go back up.
        assert_eq!(fps(pacer.update(&steady(170.), &p, 1., false)), 72.);
        assert_eq!(fps(pacer.update(&steady(170.), &p, 5., false)), 72.);
        assert_eq!(fps(pacer.update(&steady(170.), &p, 6.1, false)), 144.);
        // Small wobble under the headroom does not move the cap.
        assert_eq!(fps(pacer.update(&steady(149.), &p, 7., false)), 144.);
        assert_eq!(fps(pacer.update(&steady(149.), &p, 7.5, false)), 144.);
    }

    #[test]
    fn a_cap_that_hides_the_work_is_probed_one_step_up() {
        let mut p = panel(144., Vrr::Active);
        p.vrr_range = Some((30., 144.));
        let mut pacer = Pacer::default();
        assert_eq!(fps(pacer.update(&steady(100.), &p, 0., true)), 90.);
        // Under the cap the limiter's wait counts as work: the game looks exactly as fast as the
        // cap, frame times as uneven as they come, and that never takes the cap down.
        let held = Stats {
            avg_fps: 89.6,
            median_fps: 89.6,
            low_fps: 70.,
            steady_fps: 89.6,
            paced: 0.,
            capacity_fps: 89.6,
            frames: 200,
            span_s: 2.,
        };
        for t in [0.25, 0.5, 1., 3.1] {
            assert_eq!(fps(pacer.update(&held, &p, t, true)), 90., "at {t}");
        }
        assert_eq!(fps(pacer.update(&held, &p, 8.2, true)), 110.);
        // For a while the window still holds frames from under 90.
        for t in [8.45, 8.7, 10.] {
            assert_eq!(fps(pacer.update(&held, &p, t, true)), 110., "at {t}");
        }
        // Read as work, the same numbers would take the cap down a step every few ticks.
        let mut seeing = Pacer::default();
        seeing.update(&steady(100.), &p, 0., false);
        seeing.update(&held, &p, 1., false);
        assert!(fps(seeing.update(&held, &p, 1.25, false)) < 90.);
        // A hitch takes it a few percent under the cap: that is not falling short.
        let hitch = Stats {
            avg_fps: 101.,
            median_fps: 109.6,
            low_fps: 40.,
            steady_fps: 109.6,
            paced: 0.,
            capacity_fps: 101.,
            frames: 200,
            span_s: 2.,
        };
        for t in [11.3, 11.55, 11.8] {
            assert_eq!(fps(pacer.update(&hitch, &p, t, true)), 110., "at {t}");
        }
        // 110 it stays under, though past 90: down to the rate nine frames in ten keep, and from
        // there a step at a time, with no wait since the raise got it further.
        let at = |fps: f64| Stats { avg_fps: fps, median_fps: fps, steady_fps: fps, capacity_fps: fps, ..held };
        let short = at(104.);
        assert_eq!(fps(pacer.update(&short, &p, 12.3, true)), 110.);
        assert_eq!(fps(pacer.update(&short, &p, 14.9, true)), 100.);
        let held = at(99.6);
        assert_eq!(fps(pacer.update(&held, &p, 18., true)), 100.);
        assert_eq!(fps(pacer.update(&held, &p, 23.1, true)), 105.);
        // 105 it does not reach: back to 100, never under it, and the next try waits 30 s, then
        // 60 s.
        pacer.update(&held, &p, 26.2, true);
        assert_eq!(fps(pacer.update(&held, &p, 28.8, true)), 100.);
        for t in [32., 51., 58.9, 63.8] {
            assert_eq!(fps(pacer.update(&held, &p, t, true)), 100., "at {t}");
        }
        assert_eq!(fps(pacer.update(&held, &p, 64., true)), 105.);
        pacer.update(&held, &p, 67.1, true);
        assert_eq!(fps(pacer.update(&held, &p, 69.7, true)), 100.);
        for t in [80., 120., 129.6] {
            assert_eq!(fps(pacer.update(&held, &p, t, true)), 100., "at {t}");
        }
    }

    #[test]
    fn a_lag_spike_under_a_blind_cap_keeps_the_cap() {
        let p = panel(144., Vrr::Unsupported);
        let mut pacer = Pacer::default();
        assert_eq!(fps(pacer.update(&steady(200.), &p, 0., true)), 144.);
        // A second of 50 ms frames: the average falls to 82, the median frame stays at the cap.
        let spike = Stats {
            avg_fps: 82.,
            median_fps: 143.5,
            low_fps: 20.,
            steady_fps: 143.5,
            paced: 0.,
            capacity_fps: 82.,
            frames: 164,
            span_s: 2.,
        };
        for t in [3.1, 3.35, 4., 5., 6., 7.] {
            assert_eq!(fps(pacer.update(&spike, &p, t, true)), 144., "at {t}");
        }
    }

    #[test]
    fn a_stutter_burst_under_a_vrr_cap_keeps_the_cap() {
        let p = panel(240., Vrr::Active);
        let mut pacer = Pacer::default();
        assert_eq!(fps(pacer.update(&steady(200.), &p, 0., true)), 180.);
        let at = |median: f64, steady_fps: f64| Stats {
            avg_fps: steady_fps.midpoint(median),
            median_fps: median,
            low_fps: steady_fps * 0.5,
            steady_fps,
            paced: 0.9,
            capacity_fps: 1000.,
            frames: 400,
            span_s: 2.,
        };
        // Half a second of 9 ms frames in the window: the median frame still makes the cap.
        for t in [3.1, 3.35, 5., 7.] {
            assert_eq!(fps(pacer.update(&at(179.6, 116.), &p, t, true)), 180., "at {t}");
        }
        // Evenly short of the cap is the game's pace: down to what nine frames in ten keep.
        pacer.update(&at(168., 162.), &p, 7.5, true);
        assert_eq!(fps(pacer.update(&at(168., 162.), &p, 13.6, true)), 160.);
    }

    #[test]
    fn steps_that_hold_go_twice_as_far() {
        let p = panel(240., Vrr::Active);
        let mut pacer = Pacer { cap: plan_budget(105., &p), stepping: true, ..Pacer::default() };
        let at = |fps: f64| Stats {
            avg_fps: fps - 0.2,
            median_fps: fps - 0.2,
            low_fps: fps * 0.9,
            steady_fps: fps - 0.2,
            paced: 0.,
            capacity_fps: 1000.,
            frames: 300,
            span_s: 2.,
        };
        let mut now = 0.;
        let raise = |pacer: &mut Pacer, now: &mut f64, held: f64| {
            *now += 3.1;
            pacer.update(&at(held), &p, *now, true);
            *now += 5.1;
            fps(pacer.update(&at(held), &p, *now, true))
        };
        // One step, two, four (125 and 130 snap back to 120, half the refresh rate), then eight,
        // which stops at a quarter up like any raise.
        assert_eq!(raise(&mut pacer, &mut now, 105.), 110.);
        assert_eq!(raise(&mut pacer, &mut now, 110.), 120.);
        assert_eq!(raise(&mut pacer, &mut now, 120.), 150.);
        assert_eq!(raise(&mut pacer, &mut now, 150.), 185.);
        // 185 is the game's limit: the next raise is taken back to it, and the one after that
        // waits and starts from a single step.
        assert_eq!(raise(&mut pacer, &mut now, 185.), 224.);
        now += 3.1;
        pacer.update(&at(187.), &p, now, true);
        now += 2.6;
        assert_eq!(fps(pacer.update(&at(187.), &p, now, true)), 185.);
        now += 31.;
        assert_eq!(raise(&mut pacer, &mut now, 185.), 190.);
    }

    #[test]
    fn a_loading_screen_under_a_blind_cap_is_not_a_failed_raise() {
        let mut p = panel(144., Vrr::Active);
        p.vrr_range = Some((30., 144.));
        let mut pacer = Pacer::default();
        assert_eq!(fps(pacer.update(&steady(100.), &p, 0., true)), 90.);
        let at = |fps: f64| Stats {
            avg_fps: fps - 0.4,
            median_fps: fps - 0.4,
            low_fps: fps * 0.8,
            steady_fps: fps - 0.4,
            paced: 0.,
            capacity_fps: fps,
            frames: 200,
            span_s: 2.,
        };
        pacer.update(&at(90.), &p, 3.1, true);
        assert_eq!(fps(pacer.update(&at(90.), &p, 8.2, true)), 110.);
        // Right after the raise, a loading screen at 40.
        pacer.update(&at(40.), &p, 11.3, true);
        assert_eq!(fps(pacer.update(&at(40.), &p, 13.9, true)), 35.);
        // Play again, held at 35: straight back to 90, the cap it held before the raise, and
        // from there a quarter up at a time.
        assert_eq!(fps(pacer.update(&at(35.), &p, 16.95, true)), 90.);
        pacer.update(&at(90.), &p, 20.05, true);
        assert_eq!(fps(pacer.update(&at(90.), &p, 25.1, true)), 110.);
    }

    #[test]
    fn a_lobby_after_a_loading_screen_gets_its_cap_back_at_once() {
        let p = panel(144., Vrr::Off);
        let mut pacer = Pacer::default();
        let at = |fps: f64| Stats {
            avg_fps: fps - 0.4,
            median_fps: fps - 0.4,
            low_fps: fps * 0.8,
            steady_fps: fps - 0.4,
            paced: 0.,
            capacity_fps: fps,
            frames: 200,
            span_s: 2.,
        };
        // A lobby at 120 on a fixed 144 Hz panel: 144 is tried and fails, 72 holds, and the raises
        // now wait 30 s and go a step at a time.
        assert_eq!(fps(pacer.update(&steady(130.), &p, 0., true)), 72.);
        pacer.update(&at(72.), &p, 3.1, true);
        assert_eq!(fps(pacer.update(&at(72.), &p, 8.2, true)), 144.);
        pacer.update(&at(120.), &p, 11.3, true);
        assert_eq!(fps(pacer.update(&at(120.), &p, 13.9, true)), 72.);
        // A loading screen at 28 takes the cap to 24.
        pacer.update(&at(28.), &p, 20., true);
        assert_eq!(fps(pacer.update(&at(28.), &p, 22.6, true)), 24.);
        // Still loading once 24 holds: 72 is tried, and taken back.
        assert_eq!(fps(pacer.update(&at(24.), &p, 25.7, true)), 72.);
        pacer.update(&at(28.), &p, 28.8, true);
        assert_eq!(fps(pacer.update(&at(28.), &p, 31.4, true)), 24.);
        // Five seconds on, the lobby is back at 120: so is the cap, without the 30 s wait or a
        // climb through 28.8, 36 and 48.
        assert_eq!(fps(pacer.update(&at(24.), &p, 34.5, true)), 24.);
        assert_eq!(fps(pacer.update(&at(24.), &p, 36.5, true)), 72.);
        // The drop started the raise history over: 144 gets a fresh try five seconds on.
        assert_eq!(fps(pacer.update(&at(72.), &p, 39.6, true)), 72.);
        assert_eq!(fps(pacer.update(&at(72.), &p, 44.7, true)), 144.);
    }

    #[test]
    fn a_game_whose_work_lies_under_a_cap_climbs_one_step_at_a_time() {
        let mut p = panel(144., Vrr::Active);
        p.vrr_range = Some((30., 144.));
        let mut pacer = Pacer::default();
        // Uncapped, the game really runs at 40.
        assert_eq!(fps(pacer.update(&steady(40.), &p, 0., false)), 35.);
        // Capped, its other threads work through the layer's sleep: it looks 50 times faster.
        let looks_fast = steady(2000.);
        assert_eq!(fps(pacer.update(&looks_fast, &p, 1., false)), 35.);
        assert_eq!(fps(pacer.update(&looks_fast, &p, 6.1, false)), 138.);
        // It cannot hold that: back down, and no new try for 30 s however fast it looks.
        assert_eq!(fps(pacer.update(&steady(40.), &p, 6.5, false)), 138.);
        assert_eq!(fps(pacer.update(&steady(40.), &p, 6.75, false)), 35.);
        for t in [7., 20., 35.7] {
            assert_eq!(fps(pacer.update(&looks_fast, &p, t, false)), 35., "at {t}");
        }
        // Then, after the usual five seconds, one step up rather than back to 138.
        assert_eq!(fps(pacer.update(&looks_fast, &p, 37., false)), 35.);
        assert_eq!(fps(pacer.update(&looks_fast, &p, 42.1, false)), 36.);
        // 36 holds; the next step, 45, does not: down again, and the next try waits 60 s.
        assert_eq!(fps(pacer.update(&looks_fast, &p, 43., false)), 36.);
        assert_eq!(fps(pacer.update(&looks_fast, &p, 48.1, false)), 45.);
        assert_eq!(fps(pacer.update(&steady(40.), &p, 48.3, false)), 45.);
        assert_eq!(fps(pacer.update(&steady(40.), &p, 48.55, false)), 35.);
        assert_eq!(fps(pacer.update(&looks_fast, &p, 100., false)), 35.);
        assert_eq!(fps(pacer.update(&looks_fast, &p, 109., false)), 35.);
        assert_eq!(fps(pacer.update(&looks_fast, &p, 114.1, false)), 36.);
    }

    #[test]
    fn vsync_locked_game_keeps_the_full_rate() {
        let p = panel(144., Vrr::Unsupported);
        let mut pacer = Pacer::default();
        // Blocked in present for vsync: work reads as 140 fps while the game holds 144.
        let locked = Stats {
            avg_fps: 143.8,
            median_fps: 143.8,
            low_fps: 140.,
            steady_fps: 143.8,
            paced: 0.,
            capacity_fps: 140.,
            frames: 288,
            span_s: 2.,
        };
        assert_eq!(fps(pacer.update(&locked, &p, 0., false)), 144.);
        assert_eq!(fps(pacer.update(&locked, &p, 0.25, false)), 144.);
        assert_eq!(fps(pacer.update(&locked, &p, 0.5, false)), 144.);
    }

    #[test]
    fn a_game_holding_its_own_rate_is_not_capped_under_it() {
        let mut p = panel(144., Vrr::Active);
        p.vrr_range = Some((30., 144.));
        // A menu held at 120 by the game's own limiter: every frame's wait is in its work.
        let own = Stats {
            avg_fps: 119.9,
            median_fps: 119.9,
            low_fps: 117.,
            steady_fps: 119.9,
            paced: 0.,
            capacity_fps: 118.5,
            frames: 240,
            span_s: 2.,
        };
        assert_eq!(fps(plan(capacity(&own, 144.), &p)), 120.);
        let own = Stats {
            avg_fps: 59.94,
            median_fps: 59.94,
            low_fps: 59.,
            steady_fps: 59.94,
            paced: 0.,
            capacity_fps: 59.5,
            frames: 120,
            span_s: 2.,
        };
        assert_eq!(fps(plan(capacity(&own, 144.), &p)), 60.);
        let mut pacer = Pacer::default();
        for t in [0., 0.25, 0.5, 10., 20.] {
            assert_eq!(fps(pacer.update(&own, &p, t, false)), 60., "at {t}");
        }
        // Uneven frames are not a limiter: the headroom stays.
        let rough = Stats {
            avg_fps: 120.,
            median_fps: 120.,
            low_fps: 80.,
            steady_fps: 120.,
            paced: 0.,
            capacity_fps: 110.,
            frames: 240,
            span_s: 2.,
        };
        assert_eq!(fps(plan(capacity(&rough, 144.), &p)), 100.);
        // Under FormalPacer's own cap the work shows the room to spare, which the plan uses as is.
        let capped = Stats {
            avg_fps: 90.,
            median_fps: 90.,
            low_fps: 89.,
            steady_fps: 90.,
            paced: 0.,
            capacity_fps: 140.,
            frames: 180,
            span_s: 2.,
        };
        assert_eq!(capacity(&capped, 144.), 140.);
    }

    #[test]
    fn follows_vrr_switching_off() {
        let mut pacer = Pacer::default();
        assert_eq!(fps(pacer.update(&steady(100.), &panel(144., Vrr::Active), 0., false)), 90.);
        assert_eq!(fps(pacer.update(&steady(100.), &panel(144., Vrr::Off), 0.25, false)), 72.);
    }

    #[test]
    fn stats_separate_work_from_sleep() {
        // Capped at 100 fps, the game needed 6 ms of each 10 ms.
        let samples = vec![Sample { interval_us: 10_000, slept_us: 4_000 }; 300];
        let s = stats(&samples);
        assert!((s.avg_fps - 100.).abs() < 0.5);
        assert!((s.capacity_fps - 166.7).abs() < 0.5);
        assert_eq!(s.frames, 200);
    }
}
