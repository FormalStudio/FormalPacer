//! A game, the layer's limiter and the planner on one clock, for the planner's tests: frames whose
//! work varies frame to frame the way `tools/fakegame` makes it vary, paced by the limiter's own
//! deadline rule and capped by [`Pacer`] on the engine's tick.

use formalpacer_hook::pacer::{holds, next_deadline};
use formalpacer_shm::Sample;

use crate::display::{Display, Vrr};
use crate::pacing::{self, Pacer, SETTLE_S};

const TICK_NS: u64 = 250_000_000;
/// Measured from here on: the first plan and the raises after it are behind.
pub const WARMUP_S: f64 = 12.;

/// The game's load, as `fakegame --fps --jitter --spike-every --spike-ms` sets it.
#[derive(Clone, Copy)]
pub struct Load {
    pub fps: f64,
    pub jitter_pct: f64,
    pub spike_every: u64,
    pub spike_ms: f64,
    /// A stretch of the run, in seconds, where the game runs at `dip_fps` instead.
    pub dip: Option<(f64, f64, f64)>,
    /// The engine builds each frame on another thread while the present thread waits, so under a
    /// cap the present thread shows little of the frame's work (Cyberpunk, most big engines).
    pub pipelined: bool,
}

impl Load {
    pub fn new(fps: f64, jitter_pct: f64) -> Self {
        Self { fps, jitter_pct, spike_every: 0, spike_ms: 0., dip: None, pipelined: false }
    }
}

/// xorshift64, as fakegame jitters its work.
struct Rng(u64);

impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

pub struct Run {
    /// Intervals between presents after the warmup, in ms.
    pub intervals_ms: Vec<f64>,
    /// Each cap the planner set, with when, in seconds.
    pub caps: Vec<(f64, f64)>,
}

impl Run {
    /// The standard deviation of the frame times.
    pub fn spread_ms(&self) -> f64 {
        let n = self.intervals_ms.len() as f64;
        let mean = self.intervals_ms.iter().sum::<f64>() / n;
        (self.intervals_ms.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n).sqrt()
    }

    /// The mean change from one frame time to the next: what reads as stutter.
    pub fn churn_ms(&self) -> f64 {
        let d: f64 = self.intervals_ms.windows(2).map(|w| (w[1] - w[0]).abs()).sum();
        d / (self.intervals_ms.len() - 1) as f64
    }

    /// Caps set after the warmup.
    pub fn changes(&self) -> Vec<(f64, f64)> {
        self.caps.iter().copied().filter(|(t, _)| *t >= WARMUP_S).collect()
    }
}

pub fn vrr_240() -> Display {
    Display {
        connector: "DP-3".into(),
        model: None,
        width: 2560,
        height: 1440,
        refresh_hz: 240.,
        max_refresh_hz: 240.,
        vrr: Vrr::Active,
        vrr_range: Some((48., 240.)),
    }
}

/// What holds the game's frames.
#[derive(Clone, Copy, PartialEq)]
pub enum Limit {
    Off,
    /// The limiter at a fixed cap, in fps.
    Fixed(f64),
    /// The limiter at the planner's cap.
    Planned,
}

/// `seconds` of `load` on `display`.
pub fn run(load: Load, display: &Display, seconds: f64, limit: Limit) -> Run {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut pacer = Pacer::default();
    let mut samples: Vec<Sample> = Vec::new();
    let mut run = Run { intervals_ms: Vec::new(), caps: Vec::new() };
    let end = (seconds * 1e9) as u64;
    let mut target = match limit {
        Limit::Fixed(fps) => (1e9 / fps).round() as u64,
        _ => 0,
    };
    let (mut left, mut deadline, mut next_tick) = (0u64, 0u64, TICK_NS);
    // The pipelined engine: when the frame being built is done, and when the one before it left.
    let (mut built, mut left_before) = (0u64, 0u64);
    let mut frame = 0u64;
    while left < end {
        frame += 1;
        let t = left as f64 / 1e9;
        let fps = match load.dip {
            Some((from, to, fps)) if t >= from && t < to => fps,
            _ => load.fps,
        };
        let mut work = (1. / fps) * (1. + (rng.unit() * 2. - 1.) * load.jitter_pct / 100.);
        if load.spike_every > 0 && frame.is_multiple_of(load.spike_every) {
            work += load.spike_ms / 1000.;
        }
        let work = (work * 1e9) as u64;
        let arrived = if load.pipelined {
            // One frame in flight: the next starts once this one is built and the one before
            // it has left; the present thread itself needs a millisecond.
            built = built.max(left_before) + work;
            built.max(left + 1_000_000)
        } else {
            left + work
        };
        let leaves = if target > 0 && holds(deadline, arrived, target) { deadline } else { arrived };
        deadline = if target > 0 { next_deadline(deadline, arrived, leaves, target, display.vrr_active()) } else { 0 };
        let interval = leaves - left;
        samples.push(Sample { interval_us: (interval / 1000) as u32, slept_us: ((leaves - arrived) / 1000) as u32 });
        if t >= WARMUP_S {
            run.intervals_ms.push(interval as f64 / 1e6);
        }
        left_before = left;
        left = leaves;
        while next_tick <= left {
            let now_s = next_tick as f64 / 1e9;
            next_tick += TICK_NS;
            if limit != Limit::Planned || now_s < SETTLE_S {
                continue;
            }
            let stats = pacing::stats(&samples);
            let before = pacer.cap;
            let cap = pacer.update(&stats, display, now_s, true);
            if cap != before {
                run.caps.push((now_s, cap.map_or(0., |c| c.fps)));
            }
            target = cap.map_or(0, |c| c.interval_ns());
        }
        if samples.len() > 8192 {
            samples.drain(..4096);
        }
    }
    run
}

#[cfg(test)]
mod tests {
    use super::*;

    /// About 78 fps, each frame 12% either side of its mean, and a 25 ms hitch every 90 frames.
    fn uneven() -> Load {
        Load { spike_every: 90, spike_ms: 25., ..Load::new(78., 12.) }
    }

    #[test]
    fn a_vrr_cap_holds_still_under_uneven_frames() {
        let p = vrr_240();
        for load in [uneven(), Load { jitter_pct: 15., ..uneven() }, Load { jitter_pct: 10., ..uneven() }] {
            let free = run(load, &p, 60., Limit::Off);
            let paced = run(load, &p, 60., Limit::Planned);
            assert_eq!(paced.changes(), [], "caps {:?}", paced.caps);
            assert!(paced.spread_ms() <= free.spread_ms(), "{} > {}", paced.spread_ms(), free.spread_ms());
            assert!(paced.churn_ms() <= free.churn_ms() / 2., "{} vs {}", paced.churn_ms(), free.churn_ms());
        }
    }

    #[test]
    fn a_dip_or_a_slow_frame_leaves_a_vrr_cap_alone() {
        let p = vrr_240();
        // A 40 ms frame every 30, and two seconds at 50 fps (traffic, a streaming hitch).
        let load = Load { spike_every: 30, spike_ms: 40., dip: Some((30., 32., 50.)), ..Load::new(78., 12.) };
        let paced = run(load, &p, 60., Limit::Planned);
        assert_eq!(paced.changes(), [], "caps {:?}", paced.caps);
    }

    #[test]
    fn a_game_that_hides_its_work_is_probed_less_and_less() {
        let p = vrr_240();
        let paced = run(Load { pipelined: true, ..uneven() }, &p, 180., Limit::Planned);
        let changes = paced.changes();
        let held = paced.caps.iter().rev().find(|(t, _)| *t < WARMUP_S).map_or(0., |c| c.1);
        // Each failed probe goes back to the cap it held, and the next waits twice as long.
        assert!(changes.iter().all(|(_, fps)| *fps >= held), "caps {:?}", paced.caps);
        let probes: Vec<f64> = changes.iter().filter(|(_, fps)| *fps > held).map(|c| c.0).collect();
        assert!(probes.len() <= 3, "caps {:?}", paced.caps);
        assert!(probes.windows(3).all(|w| w[2] - w[1] > w[1] - w[0]), "caps {:?}", paced.caps);
    }

    #[test]
    fn a_fixed_refresh_cap_is_not_probed_past_the_work() {
        let mut p = vrr_240();
        (p.refresh_hz, p.max_refresh_hz, p.vrr, p.vrr_range) = (144., 144., Vrr::Unsupported, None);
        // 100 fps on a fixed 144 Hz panel holds half of it; 144 is out of its reach.
        let paced = run(Load::new(100., 5.), &p, 60., Limit::Planned);
        assert_eq!(paced.caps, [(SETTLE_S, 72.)]);
    }

    #[test]
    fn a_late_frame_does_not_cut_the_next_short_under_vrr() {
        // Capped at 80, a game at 78 is late by up to 2 ms on half its frames.
        let paced = run(Load::new(78., 12.), &vrr_240(), 30., Limit::Fixed(80.));
        let shortest = paced.intervals_ms.iter().copied().fold(f64::INFINITY, f64::min);
        assert!(shortest >= 12.5 - 0.001, "{shortest} ms");
    }
}
