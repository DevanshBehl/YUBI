//! `AvellanedaStoikov` (spec §5.2), finite horizon.
//!
//! Avellaneda & Stoikov (2008), "High-frequency trading in a limit order
//! book", Quantitative Finance 8(3):217–224: the closed-form approximation
//! for exponential utility with exponential fill intensity `A·e^(−kδ)`
//! (formulas as stated in spec §5.2; not re-checked against the paper's PDF
//! in this repository, see README):
//!
//! ```text
//! r = s − q·γ·σ²·τ                         reservation price
//! δ = γ·σ²·τ + (2/γ)·ln(1 + γ/k)           total spread (bid + ask distance)
//! bid = r − δ/2,  ask = r + δ/2
//! ```
//!
//! Units: `s` mark mid (ticks), `q` inventory (lots), `σ` ticks/√s, `τ`
//! seconds, `k` 1/tick, `γ` 1/(tick·lot). `τ` runs to the **start of the
//! flatten window** (M6 review), not the session end: after that the MM only
//! reduces (§4.1), and `τ = 0`.
//!
//! σ and k come from the causal online estimators (§5.3); `A` is estimated
//! and reported but does not enter the finite-horizon formulas.
//!
//! **Compliance clamp (deliberate, M6 review).** With `avellaneda.
//! obligation_clamp`, a total spread wider than `obligation.max_spread_ticks`
//! is clamped to that width, centred on `r` (see
//! [`super::quoting::clamp_to_obligation`]). This trades model optimality for
//! the §7.1 obligation; how often it binds is reported per run.

use super::quoting::{clamp_to_obligation, Quoter};
use super::{Action, Agent, AgentReport, MarketView};
use crate::config::BaseConfig;
use crate::engine::{Event, MarketStatus, Qty, Side};
use crate::estimators::{IntensityEstimator, SigmaEstimator, Source};

/// `(r, δ)` from the A–S formulas. `γ = 0` is the limit `γ → 0`: `r = s`
/// (no skew) and `δ = 2/k`, since `(2/γ)·ln(1 + γ/k) → 2/k`.
pub fn as_model(s: f64, q: i64, gamma: f64, sigma: f64, k: f64, tau: f64) -> (f64, f64) {
    if gamma == 0.0 {
        return (s, 2.0 / k);
    }
    let var_tau = sigma * sigma * tau.max(0.0);
    let r = s - q as f64 * gamma * var_tau;
    // ln_1p: `ln(1 + x)` loses precision for the small `γ/k` the tuner picks.
    let delta = gamma * var_tau + (2.0 / gamma) * (gamma / k).ln_1p();
    (r, delta)
}

/// Inventory skew `∂r/∂q` in ticks per lot: `γ·σ²·τ`.
pub fn skew_per_lot(gamma: f64, sigma: f64, tau: f64) -> f64 {
    gamma * sigma * sigma * tau.max(0.0)
}

pub struct AvellanedaStoikov {
    name: &'static str,
    gamma: f64,
    quote_size: Qty,
    min_spread: u64,
    max_spread: Option<u64>,
    dt: f64,
    flatten_start: u64,
    sigma: SigmaEstimator,
    intensity: IntensityEstimator,
    quoter: Quoter,
    /// Own best quote prices resting into the next step's deliveries.
    prev_quotes: (Option<u64>, Option<u64>),
    // Report.
    quoting_steps: u64,
    clamp_steps: u64,
    sources: [u64; 4],
    sigma_sum: f64,
    k_sum: f64,
    a_sum: f64,
}

impl AvellanedaStoikov {
    pub fn new(cfg: &BaseConfig) -> Self {
        Self::with_gamma(cfg, "as", cfg.avellaneda.gamma)
    }

    /// `as_gamma0` (M7 review): the `γ → 0` limit, spread `2/k`, no skew.
    pub fn gamma0(cfg: &BaseConfig) -> Self {
        Self::with_gamma(cfg, "as_gamma0", 0.0)
    }

    pub fn with_gamma(cfg: &BaseConfig, name: &'static str, gamma: f64) -> Self {
        let s = &cfg.sim;
        AvellanedaStoikov {
            name,
            gamma,
            quote_size: cfg.mm.quote_size,
            min_spread: cfg.mm.min_spread_ticks,
            max_spread: cfg
                .avellaneda
                .obligation_clamp
                .then_some(cfg.obligation.max_spread_ticks),
            dt: s.dt,
            flatten_start: s.close_step - s.flatten_window,
            sigma: SigmaEstimator::new(&cfg.estimators, s.dt),
            intensity: IntensityEstimator::new(&cfg.estimators, s.dt),
            quoter: Quoter::new(cfg.mm.requote_size_threshold),
            prev_quotes: (None, None),
            quoting_steps: 0,
            clamp_steps: 0,
            sources: [0; 4],
            sigma_sum: 0.0,
            k_sum: 0.0,
            a_sum: 0.0,
        }
    }

    /// Feed the estimators (from Open, warmup included).
    fn observe(&mut self, view: &MarketView, own_events: &[Event]) {
        if view.status != MarketStatus::Open {
            return;
        }
        let mid = view.mark_mid();
        self.sigma.observe(mid);
        let trades: Vec<(u64, bool)> = view
            .trades
            .iter()
            .map(|t| (t.price, t.taker_side == Side::Buy))
            .collect();
        let fills: Vec<u64> = own_events
            .iter()
            .filter_map(|e| match e {
                Event::Fill { price, .. } => Some(*price),
                _ => None,
            })
            .collect();
        self.intensity
            .observe(&trades, self.prev_quotes, &fills, mid);
    }

    /// Current `(σ̂, k̂)`.
    pub fn estimates(&self) -> (f64, f64) {
        (self.sigma.sigma(), self.intensity.estimate().k)
    }
}

impl Agent for AvellanedaStoikov {
    fn name(&self) -> &str {
        self.name
    }

    fn on_step(&mut self, view: &MarketView, own_events: &[Event]) -> Vec<Action> {
        self.quoter.track(own_events);
        self.observe(view, own_events);
        let own = |side: Side| {
            view.own_orders
                .iter()
                .filter(move |o| o.side == side)
                .map(|o| o.price)
        };
        self.prev_quotes = (own(Side::Buy).max(), own(Side::Sell).min());
        if !view.can_quote || view.kill_switch {
            return Vec::new();
        }
        let sigma = self.sigma.sigma();
        let est = self.intensity.estimate();
        let tau = self.flatten_start.saturating_sub(view.step) as f64 * self.dt;
        let s = view.mark_mid();
        let (r, delta) = as_model(s, view.inventory, self.gamma, sigma, est.k, tau);
        let model = (r - delta / 2.0, r + delta / 2.0);
        let (q, bound) = match self.max_spread {
            Some(max) => clamp_to_obligation(
                model,
                r,
                self.min_spread,
                max,
                view.best_bid(),
                view.best_ask(),
            ),
            None => (
                super::quoting::round_quotes(
                    model.0,
                    model.1,
                    self.min_spread,
                    view.best_bid(),
                    view.best_ask(),
                ),
                false,
            ),
        };
        self.quoting_steps += 1;
        self.clamp_steps += u64::from(bound);
        self.sources[est.source.index()] += 1;
        self.sigma_sum += sigma;
        self.k_sum += est.k;
        self.a_sum += est.a;
        let want = Quoter::want(view, q, self.quote_size);
        self.quoter.sync(view, want)
    }

    fn report(&self) -> AgentReport {
        let n = self.quoting_steps.max(1) as f64;
        let pct = |x: u64| 100.0 * x as f64 / n;
        if self.quoting_steps == 0 {
            return AgentReport::default();
        }
        AgentReport {
            clamp_pct: pct(self.clamp_steps),
            source_pct: Source::ALL.map(|s| pct(self.sources[s.index()])),
            sigma_mean: self.sigma_sum / n,
            k_mean: self.k_sum / n,
            a_mean: self.a_sum / n,
        }
    }
}
