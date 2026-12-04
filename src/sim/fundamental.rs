//! Hidden fundamental `V_t` in ticks (spec §4.1 step 1): arithmetic Brownian
//! motion with drift `μ` and volatility `σ`, plus compound-Poisson jumps
//! (rate `λ_j`, size ~ N(0, `σ_j`)), plus an optional seeded jump cluster
//! (held-out flash regime, §4.3). Only exogenous traders ever read it.

use crate::config::{FundamentalConfig, RunConfig};
use rand::Rng;
use rand_chacha::ChaCha8Rng;
use rand_distr::{Distribution, Normal, Poisson, StandardNormal};

/// The flash event drawn for one seed: when, which way, how big.
#[derive(Debug, Clone, PartialEq)]
pub struct FlashSchedule {
    /// +1 up, −1 down.
    pub direction: f64,
    /// `(step, jump in ticks)`, steps strictly increasing.
    pub jumps: Vec<(u64, f64)>,
    /// One-sided noise burst: `[start, end)` steps, buy probability inside.
    pub burst_start: u64,
    pub burst_end: u64,
    pub burst_buy_prob: f64,
}

pub struct Fundamental {
    v: f64,
    drift: f64,
    vol_step: f64,
    jump_poisson: Option<Poisson<f64>>,
    jump_size: Option<Normal<f64>>,
    flash: Option<FlashSchedule>,
    next_flash: usize,
}

impl Fundamental {
    /// Draws the flash schedule (if any) up front from `rng`, the
    /// fundamental's own stream, so it depends only on the seed.
    pub fn new(cfg: &RunConfig, rng: &mut ChaCha8Rng) -> Self {
        let f: &FundamentalConfig = &cfg.regime.fundamental;
        let dt = cfg.base.sim.dt;
        // Drawn first, and only when enabled, so regimes without it keep
        // their exact streams.
        let drift_sign = if f.random_drift_sign && rng.gen_bool(0.5) {
            -1.0
        } else {
            1.0
        };
        let mu = if f.random_drift_sign {
            drift_sign * f.mu.abs()
        } else {
            f.mu
        };
        let flash = f.jump_cluster.as_ref().map(|c| {
            let sigma_step = f.sigma * dt.sqrt();
            let direction = if rng.gen_bool(c.down_prob) { -1.0 } else { 1.0 };
            let (lo, hi) = cfg.cluster_start_bounds(c);
            let mut step = rng.gen_range(lo..=hi);
            let (gmin, gmax) = (
                (c.gap_min_s / dt).round().max(1.0) as u64,
                (c.gap_max_s / dt).ceil().max(1.0) as u64,
            );
            let size = Normal::new(c.size_sigmas, c.size_sd_sigmas).expect("validated");
            let mut jumps = Vec::new();
            for k in 0..c.count {
                if k > 0 {
                    step += rng.gen_range(gmin..=gmax.max(gmin));
                }
                let mag: f64 = size.sample(rng);
                jumps.push((step, direction * mag.abs() * sigma_step));
            }
            let burst_start = jumps[0].0;
            let burst_len = (c.burst_duration_s / dt).round() as u64;
            let p = c.burst_one_sided_prob;
            FlashSchedule {
                direction,
                jumps,
                burst_start,
                burst_end: burst_start + burst_len,
                burst_buy_prob: if direction > 0.0 { p } else { 1.0 - p },
            }
        });
        Fundamental {
            v: cfg.base.engine.initial_reference as f64,
            drift: mu * dt,
            vol_step: f.sigma * dt.sqrt(),
            jump_poisson: (f.jump_rate > 0.0)
                .then(|| Poisson::new(f.jump_rate * dt).expect("validated")),
            jump_size: (f.jump_sigma > 0.0)
                .then(|| Normal::new(0.0, f.jump_sigma).expect("validated")),
            flash,
            next_flash: 0,
        }
    }

    /// Drift this session, ticks per step (sign drawn per seed if enabled).
    pub fn drift_per_step(&self) -> f64 {
        self.drift
    }

    pub fn value(&self) -> f64 {
        self.v
    }

    pub fn flash(&self) -> Option<&FlashSchedule> {
        self.flash.as_ref()
    }

    /// Advance to `step`. What is drawn (one normal, a Poisson jump count when
    /// jumps are on, one normal per jump) depends only on this stream, never
    /// on the market, so `V` is identical across strategies for a seed.
    pub fn step(&mut self, step: u64, rng: &mut ChaCha8Rng) -> f64 {
        let z: f64 = StandardNormal.sample(rng);
        let mut dv = self.drift + self.vol_step * z;
        if let (Some(pois), Some(size)) = (&self.jump_poisson, &self.jump_size) {
            let n = pois.sample(rng) as u64;
            for _ in 0..n {
                dv += size.sample(rng);
            }
        }
        if let Some(fl) = &self.flash {
            while let Some(&(s, j)) = fl.jumps.get(self.next_flash) {
                if s > step {
                    break;
                }
                if s == step {
                    dv += j;
                }
                self.next_flash += 1;
            }
        }
        // V stays a valid price: floored at 1 tick (documented; unreachable at
        // the shipped parameters, where V moves O(100) ticks from 10_000).
        self.v = (self.v + dv).max(1.0);
        self.v
    }

    /// Noise-trader buy probability at `step` (the flash burst overrides it).
    pub fn noise_buy_prob(&self, step: u64, base: f64) -> f64 {
        match &self.flash {
            Some(f) if step >= f.burst_start && step < f.burst_end => f.burst_buy_prob,
            _ => base,
        }
    }
}
