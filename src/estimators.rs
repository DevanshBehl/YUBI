//! Online estimators (spec §5.3). Every estimator is a streaming state
//! machine: an estimate at step `t` is a function of observations up to `t`
//! only (causal by construction; `tests/strategy_props.rs` checks it by
//! perturbing the future).
//!
//! * [`SigmaEstimator`]: EWMA of `(Δmid)²/dt`, `σ̂ = max(√ewma, σ_min)`, the
//!   prior until `sigma_warmup_steps` increments have been seen. Units: ticks
//!   per √second. The mid is the §6 mark mid, so bid–ask bounce is included:
//!   σ̂ over-states the fundamental σ when the book flickers (reported).
//! * [`IntensityEstimator`]: `λ(δ) = A·e^(−kδ)` from two sources, blended:
//!   1. *public*: per step and taker side, the depth the takers reached,
//!      `δ = |worst price − mid_before|` (ticks, binned by floor), where
//!      `mid_before` is the previous step's mark mid. The decayed count of
//!      events reaching depth ≥ j, over decayed time, is `λ_pub(j)`. Trades of
//!      the same side in one step count as one event (the view does not group
//!      fills by taker order).
//!   2. *own*: per side, the MM's quote distance from mid (binned by floor),
//!      decayed time quoted in each bin and decayed fills per bin, giving
//!      `λ_own(j)`.
//!
//!   Each source fits `ln λ(j) = ln A − k·j` by weighted least squares (weights
//!   = event counts) over populated bins. A fit fails with fewer than two
//!   populated bins, a non-negative slope, or a non-finite result; that source
//!   then falls back to the priors. Blend `w = min(1, own_fills / min_fills)`:
//!   `k = (1 − w)·k_pub + w·k_own`, likewise for `ln A`; `k` clamped to
//!   `[k_min, k_max]`. The provenance of every estimate is recorded.

use crate::config::EstimatorConfig;

/// Decay factor for one step of `dt` seconds at half-life `h` seconds.
fn decay(dt: f64, halflife: f64) -> f64 {
    (0.5f64).powf(dt / halflife)
}

#[derive(Debug, Clone)]
pub struct SigmaEstimator {
    prior: f64,
    min: f64,
    warmup: u64,
    alpha: f64,
    dt: f64,
    ewma: f64,
    n: u64,
    last_mid: Option<f64>,
}

impl SigmaEstimator {
    pub fn new(c: &EstimatorConfig, dt: f64) -> Self {
        SigmaEstimator {
            prior: c.sigma_prior,
            min: c.sigma_min,
            warmup: c.sigma_warmup_steps,
            alpha: 1.0 - decay(dt, c.sigma_halflife_s),
            dt,
            ewma: 0.0,
            n: 0,
            last_mid: None,
        }
    }

    /// Observe this step's mid (ticks).
    pub fn observe(&mut self, mid: f64) {
        if let Some(m0) = self.last_mid {
            let x = (mid - m0).powi(2) / self.dt;
            self.ewma = if self.n == 0 {
                x
            } else {
                self.ewma + self.alpha * (x - self.ewma)
            };
            self.n += 1;
        }
        self.last_mid = Some(mid);
    }

    /// σ̂ in ticks/√s.
    pub fn sigma(&self) -> f64 {
        if self.n < self.warmup {
            self.prior
        } else {
            self.ewma.sqrt().max(self.min)
        }
    }

    pub fn warmed_up(&self) -> bool {
        self.n >= self.warmup
    }
}

/// Where an `(A, k)` estimate came from (§5.3 provenance).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Prior,
    Public,
    Blend,
    Own,
}

impl Source {
    pub const ALL: [Source; 4] = [Source::Prior, Source::Public, Source::Blend, Source::Own];
    pub fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Intensity {
    pub a: f64,
    pub k: f64,
    pub source: Source,
    /// Blend weight on the own-fill fit.
    pub w: f64,
}

/// Decayed per-bin event counts over decayed exposure time.
#[derive(Debug, Clone)]
struct Bins {
    events: Vec<f64>,
    time: Vec<f64>,
}

impl Bins {
    fn new(n: usize) -> Self {
        Bins {
            events: vec![0.0; n],
            time: vec![0.0; n],
        }
    }

    fn decay(&mut self, f: f64) {
        for x in self.events.iter_mut().chain(self.time.iter_mut()) {
            *x *= f;
        }
    }

    /// Weighted least squares of `ln(events/time)` on the bin index.
    /// `Some((A, k))`, or `None` when the fit fails (§5.3).
    fn fit(&self) -> Option<(f64, f64)> {
        let pts: Vec<(f64, f64, f64)> = (0..self.events.len())
            .filter(|&j| self.events[j] > 1e-9 && self.time[j] > 1e-9)
            .map(|j| {
                (
                    j as f64,
                    (self.events[j] / self.time[j]).ln(),
                    self.events[j],
                )
            })
            .collect();
        if pts.len() < 2 {
            return None;
        }
        let sw: f64 = pts.iter().map(|p| p.2).sum();
        let mx = pts.iter().map(|p| p.2 * p.0).sum::<f64>() / sw;
        let my = pts.iter().map(|p| p.2 * p.1).sum::<f64>() / sw;
        let sxx: f64 = pts.iter().map(|p| p.2 * (p.0 - mx).powi(2)).sum();
        let sxy: f64 = pts.iter().map(|p| p.2 * (p.0 - mx) * (p.1 - my)).sum();
        if sxx <= 0.0 {
            return None;
        }
        let slope = sxy / sxx;
        let ln_a = my - slope * mx;
        let (a, k) = (ln_a.exp(), -slope);
        (slope < 0.0 && a.is_finite() && k.is_finite()).then_some((a, k))
    }
}

#[derive(Debug, Clone)]
pub struct IntensityEstimator {
    a_prior: f64,
    k_prior: f64,
    k_min: f64,
    k_max: f64,
    min_fills: u64,
    decay: f64,
    dt: f64,
    public: Bins,
    own: Bins,
    own_fills: u64,
    last_mid: Option<f64>,
}

impl IntensityEstimator {
    pub fn new(c: &EstimatorConfig, dt: f64) -> Self {
        IntensityEstimator {
            a_prior: c.a_prior,
            k_prior: c.k_prior,
            k_min: c.k_min,
            k_max: c.k_max,
            min_fills: c.min_fills,
            decay: decay(dt, c.intensity_halflife_s),
            dt,
            public: Bins::new(c.max_delta_bins),
            own: Bins::new(c.max_delta_bins),
            own_fills: 0,
            last_mid: None,
        }
    }

    fn bin(&self, delta: f64) -> usize {
        (delta.max(0.0).floor() as usize).min(self.public.events.len() - 1)
    }

    /// One step. `trades`: this step's public trades `(price, taker_buys)`;
    /// `own_quotes`: the MM's live quote prices `(bid, ask)` during this step;
    /// `own_fill_prices`: prices of the MM's fills this step; `mid`: this
    /// step's mark mid (becomes `mid_before` for the next step).
    pub fn observe(
        &mut self,
        trades: &[(u64, bool)],
        own_quotes: (Option<u64>, Option<u64>),
        own_fill_prices: &[u64],
        mid: f64,
    ) {
        self.public.decay(self.decay);
        self.own.decay(self.decay);
        if let Some(m0) = self.last_mid {
            // Public: exposure is calendar time, the same for every depth.
            for t in &mut self.public.time {
                *t += self.dt;
            }
            for buy in [true, false] {
                let worst = trades
                    .iter()
                    .filter(|t| t.1 == buy)
                    .map(|t| t.0 as f64)
                    .reduce(|a, b| if buy { a.max(b) } else { a.min(b) });
                if let Some(p) = worst {
                    let j = self.bin((p - m0).abs());
                    for e in &mut self.public.events[..=j] {
                        *e += 1.0;
                    }
                }
            }
            // Own: time quoted per distance bin, fills per bin.
            for q in [own_quotes.0, own_quotes.1].into_iter().flatten() {
                let j = self.bin((q as f64 - m0).abs());
                self.own.time[j] += self.dt;
            }
            for &p in own_fill_prices {
                let j = self.bin((p as f64 - m0).abs());
                self.own.events[j] += 1.0;
                self.own_fills += 1;
            }
        }
        self.last_mid = Some(mid);
    }

    pub fn own_fills(&self) -> u64 {
        self.own_fills
    }

    pub fn estimate(&self) -> Intensity {
        let prior = (self.a_prior, self.k_prior);
        let w = (self.own_fills as f64 / self.min_fills.max(1) as f64).min(1.0);
        let public = self.public.fit();
        let own = self.own.fit();
        let (pa, pk) = public.unwrap_or(prior);
        let (oa, ok) = own.unwrap_or(prior);
        let k = (1.0 - w) * pk + w * ok;
        let ln_a = (1.0 - w) * pa.ln() + w * oa.ln();
        let source = if w == 0.0 {
            if public.is_some() {
                Source::Public
            } else {
                Source::Prior
            }
        } else if w >= 1.0 {
            if own.is_some() {
                Source::Own
            } else {
                Source::Prior
            }
        } else if public.is_none() && own.is_none() {
            Source::Prior
        } else {
            Source::Blend
        };
        Intensity {
            a: ln_a.exp(),
            k: k.clamp(self.k_min, self.k_max),
            source,
            w,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> EstimatorConfig {
        EstimatorConfig {
            sigma_prior: 1.5,
            sigma_halflife_s: 30.0,
            sigma_min: 0.1,
            sigma_warmup_steps: 5,
            a_prior: 1.0,
            k_prior: 0.5,
            k_min: 0.05,
            k_max: 5.0,
            min_fills: 4,
            intensity_halflife_s: 60.0,
            max_delta_bins: 10,
        }
    }

    #[test]
    fn sigma_uses_prior_then_tracks_known_variance() {
        let mut s = SigmaEstimator::new(&cfg(), 0.1);
        assert_eq!(s.sigma(), 1.5);
        // Alternating ±0.2 tick moves: (0.2²)/0.1 = 0.4 → σ̂ = √0.4.
        let mut m = 100.0;
        for i in 0..2000 {
            m += if i % 2 == 0 { 0.2 } else { -0.2 };
            s.observe(m);
        }
        assert!((s.sigma() - 0.4f64.sqrt()).abs() < 1e-9);
        // Floor.
        let mut s = SigmaEstimator::new(&cfg(), 0.1);
        for _ in 0..100 {
            s.observe(100.0);
        }
        assert_eq!(s.sigma(), 0.1);
    }

    #[test]
    fn public_fit_recovers_an_exponential_profile() {
        // Exactly e^{−0.7 j} events per second reaching depth ≥ j: feed the
        // counts directly into the bins and fit.
        let mut b = Bins::new(6);
        for j in 0..6 {
            b.time[j] = 10.0;
            b.events[j] = 10.0 * 2.0 * (-0.7 * j as f64).exp();
        }
        let (a, k) = b.fit().unwrap();
        assert!((a - 2.0).abs() < 1e-9 && (k - 0.7).abs() < 1e-9, "{a} {k}");
        // Flat or rising profile: the fit fails.
        let mut b = Bins::new(3);
        b.time = vec![1.0; 3];
        b.events = vec![1.0, 1.0, 2.0];
        assert!(b.fit().is_none());
    }

    #[test]
    fn provenance_moves_from_prior_to_own() {
        let mut e = IntensityEstimator::new(&cfg(), 0.1);
        assert_eq!(e.estimate().source, Source::Prior);
        // Public trades at depths 0..3 around mid 100.
        e.observe(&[], (None, None), &[], 100.0);
        for d in [0u64, 1, 2, 0, 1, 0, 3, 0, 0, 1] {
            e.observe(&[(100 + d, true)], (None, None), &[], 100.0);
        }
        let est = e.estimate();
        assert_eq!((est.source, est.w), (Source::Public, 0.0));
        // Own fills at distances 1 and 2 while quoting at 99/102.
        for i in 0..8 {
            let fills: Vec<u64> = if i % 2 == 0 { vec![99] } else { vec![102] };
            e.observe(&[], (Some(99), Some(102)), &fills, 100.0);
        }
        let est = e.estimate();
        assert_eq!(est.w, 1.0);
        assert!(est.k >= 0.05 && est.k <= 5.0);
    }
}
