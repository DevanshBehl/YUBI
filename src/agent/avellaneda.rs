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
use crate::metrics::two_sided_quote;
use crate::toxicity::{gate_open, tox_sizes, Governor, ToxModel, Toxicity};

/// The §5.5 toxicity layer's state and parameters inside an A–S agent.
struct ToxLayer {
    tox: Toxicity,
    alpha: f64,
    beta: f64,
    kappa: f64,
    pull_threshold: f64,
    cooldown: u64,
    size_ratio: f64,
    min_lots: Qty,
    /// A pulled side stays out while `step < pulled_until`.
    pulled_until: [u64; 2],
    pulled_steps: u64,
    score_sum: f64,
    /// Slow EWMA of each side's score: the kill switch's toxicity input.
    slow: [f64; 2],
    a_slow: f64,
    /// v2 (§5.5, M9 review): absolute gate `c` and compliance governor;
    /// `None` for v1.
    v2: Option<V2>,
}

struct V2 {
    /// `false` for `as_tox_gov` (governor only, no gate).
    gated: bool,
    gate_c: f64,
    governor: Governor,
    max_spread: u64,
    gate_steps: u64,
    blocked_steps: u64,
}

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
    tox: Option<ToxLayer>,
    // Report.
    quoting_steps: u64,
    clamp_steps: u64,
    sources: [u64; 4],
    sigma_sum: f64,
    k_sum: f64,
    a_sum: f64,
    /// `as_widen` (M9 review control): fixed extra ticks on each model quote.
    widen: f64,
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
            tox: None,
            quoting_steps: 0,
            clamp_steps: 0,
            sources: [0; 4],
            sigma_sum: 0.0,
            k_sum: 0.0,
            a_sum: 0.0,
            widen: 0.0,
        }
    }

    /// `as_widen` (M9 review): A–S with each model quote widened by a fixed
    /// `avellaneda.widen_ticks`, then rounded and clamped like A–S. The
    /// control that separates `as_tox_logreg`'s prediction from widening.
    pub fn widened(cfg: &BaseConfig) -> Self {
        let mut a = Self::with_gamma(cfg, "as_widen", cfg.avellaneda.gamma);
        a.widen = cfg.avellaneda.widen_ticks;
        a
    }

    /// `as_tox_v2` / `as_tox_logreg_v2` (§5.5 v2): the v1 layer, frozen
    /// parameters, behind the absolute toxicity gate and the compliance
    /// governor.
    pub fn with_toxicity_v2(cfg: &BaseConfig, model: ToxModel) -> Self {
        let mut a = Self::with_toxicity(cfg, model);
        a.name = match model {
            ToxModel::Score => "as_tox_v2",
            ToxModel::Logreg => "as_tox_logreg_v2",
        };
        let t = &cfg.toxicity;
        let l = a.tox.as_mut().expect("with_toxicity sets the layer");
        l.v2 = Some(V2 {
            gated: true,
            gate_c: t.gate_c,
            governor: Governor::new(
                cfg.sim.mm_latency,
                cfg.obligation.min_presence + t.governor_margin,
            ),
            max_spread: cfg.obligation.max_spread_ticks,
            gate_steps: 0,
            blocked_steps: 0,
        });
        a
    }

    /// `as_tox` / `as_tox_logreg` (§5.5): A–S at the frozen γ plus the
    /// toxicity layer.
    pub fn with_toxicity(cfg: &BaseConfig, model: ToxModel) -> Self {
        let name = match model {
            ToxModel::Score => "as_tox",
            ToxModel::Logreg => "as_tox_logreg",
        };
        let mut a = Self::with_gamma(cfg, name, cfg.avellaneda.gamma);
        let t = &cfg.toxicity;
        a.tox = Some(ToxLayer {
            tox: Toxicity::new(t, cfg.sim.dt, model),
            alpha: t.alpha,
            beta: t.beta,
            kappa: t.kappa,
            pull_threshold: t.pull_threshold,
            cooldown: t.cooldown_steps,
            size_ratio: cfg.obligation.min_size_ratio,
            min_lots: cfg.obligation.min_size_lots,
            pulled_until: [0; 2],
            pulled_steps: 0,
            score_sum: 0.0,
            slow: [0.0; 2],
            a_slow: 1.0 - 0.5f64.powf(cfg.sim.dt / t.kill_score_halflife_s),
            v2: None,
        });
        a
    }

    /// The toxicity layer's current features and scores `[bid, ask]`.
    pub fn toxicity_state(&self) -> Option<(crate::toxicity::Features, [f64; 2])> {
        self.tox.as_ref().map(|l| {
            (
                l.tox.features(),
                [l.tox.score(Side::Buy), l.tox.score(Side::Sell)],
            )
        })
    }

    /// `as_tox_gov` (post-eval ablation of v2, docs/DISCLOSURES.md): `as_tox` v1
    /// with the v2 compliance governor and no gate.
    pub fn with_governor(cfg: &BaseConfig) -> Self {
        let mut a = Self::with_toxicity_v2(cfg, ToxModel::Score);
        a.name = "as_tox_gov";
        if let Some(v) = a.tox.as_mut().and_then(|l| l.v2.as_mut()) {
            v.gated = false;
        }
        a
    }

    /// v2: `(gate open now, governor allows pulls now)`; `None` otherwise.
    /// The gate uses the half-spread of the last plain A–S quote.
    pub fn v2_state(&self) -> Option<(u64, u64, bool)> {
        self.tox.as_ref().and_then(|l| l.v2.as_ref()).map(|v| {
            (
                v.governor.present,
                v.governor.measured,
                v.governor.allows_pulls(),
            )
        })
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
        if let Some(l) = &mut self.tox {
            l.tox.observe(view, own_events);
            for (i, side) in [Side::Buy, Side::Sell].into_iter().enumerate() {
                l.slow[i] += l.a_slow * (l.tox.score(side) - l.slow[i]);
            }
        }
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
        // v2 governor: the agent's own running §7.1 presence, measured on the
        // same steps and by the same test as `metrics` (before any return).
        if let Some(l) = self.tox.as_mut() {
            if let Some(v) = l.v2.as_mut() {
                if view.can_quote && !view.flatten {
                    let present = two_sided_quote(&view.own_orders, l.min_lots)
                        .is_some_and(|q| q.spread <= v.max_spread && q.comparable(l.size_ratio));
                    v.governor.observe(present);
                }
            }
        }
        if !view.can_quote || view.kill_switch {
            return Vec::new();
        }
        let sigma = self.sigma.sigma();
        let est = self.intensity.estimate();
        let tau = self.flatten_start.saturating_sub(view.step) as f64 * self.dt;
        let s = view.mark_mid();
        let (r, delta) = as_model(s, view.inventory, self.gamma, sigma, est.k, tau);
        let (min_spread, max_spread) = (self.min_spread, self.max_spread);
        let quote = |model: (f64, f64)| {
            let centre = (model.0 + model.1) / 2.0;
            match max_spread {
                Some(max) => clamp_to_obligation(
                    model,
                    centre,
                    min_spread,
                    max,
                    view.best_bid(),
                    view.best_ask(),
                ),
                None => (
                    super::quoting::round_quotes(
                        model.0,
                        model.1,
                        min_spread,
                        view.best_bid(),
                        view.best_ask(),
                    ),
                    false,
                ),
            }
        };
        let w = self.widen;
        let plain = quote((r - delta / 2.0 - w, r + delta / 2.0 + w));
        let (mut q, mut bound) = plain;
        // Toxicity layer (§5.5): lean, widen the threatened side, size, pull.
        // Not in flatten mode, where only reducing matters. v2: only while
        // the absolute gate is open, and pulls only while the governor allows.
        let mut sizes = [self.quote_size; 2];
        let mut pulled = [false; 2];
        if let Some(l) = self.tox.as_mut().filter(|_| !view.flatten) {
            let sc = [l.tox.score(Side::Buy), l.tox.score(Side::Sell)];
            l.score_sum += sc[0].max(sc[1]);
            let (act, may_pull) = match l.v2.as_mut() {
                None => (true, true),
                Some(v) => {
                    let h_own = plain.0.spread() as f64 / 2.0;
                    let open = !v.gated || gate_open(l.tox.gate_markout(), v.gate_c, h_own);
                    let allows = v.governor.allows_pulls();
                    v.gate_steps += u64::from(open);
                    v.blocked_steps += u64::from(open && !allows);
                    (open, allows)
                }
            };
            if !act || !may_pull {
                // Gate shut or governor active: any pull ends now.
                l.pulled_until = [view.step; 2];
            }
            if act {
                let rl = r + l.kappa * l.tox.features().flow_imbalance * sigma;
                (q, bound) = quote((
                    rl - delta / 2.0 - l.alpha * sc[0],
                    rl + delta / 2.0 + l.alpha * sc[1],
                ));
                sizes = tox_sizes(self.quote_size, l.beta, sc, l.size_ratio, l.min_lots);
                for i in 0..2 {
                    if may_pull && view.step >= l.pulled_until[i] && sc[i] > l.pull_threshold {
                        l.pulled_until[i] = view.step + l.cooldown.max(1);
                    }
                    pulled[i] = view.step < l.pulled_until[i];
                }
            }
            l.pulled_steps += u64::from(pulled[0] || pulled[1]);
        }
        self.quoting_steps += 1;
        self.clamp_steps += u64::from(bound);
        self.sources[est.source.index()] += 1;
        self.sigma_sum += sigma;
        self.k_sum += est.k;
        self.a_sum += est.a;
        let mut want = Quoter::want_sized(view, q, sizes);
        for i in 0..2 {
            if pulled[i] {
                want[i] = None;
            }
        }
        self.quoter.sync(view, want)
    }

    /// The kill switch reads a slow EWMA of the side scores (half-life
    /// `toxicity.kill_score_halflife_s`): the per-step score is a fast quoting
    /// signal and saturates in ordinary flow bursts (M9 finding).
    fn toxicity(&self) -> Option<f64> {
        self.tox.as_ref().map(|l| l.slow[0].max(l.slow[1]))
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
            pulled_pct: self.tox.as_ref().map_or(f64::NAN, |l| pct(l.pulled_steps)),
            tox_score_mean: self.tox.as_ref().map_or(f64::NAN, |l| l.score_sum / n),
            gate_pct: self
                .tox
                .as_ref()
                .and_then(|l| l.v2.as_ref())
                .filter(|v| v.gated)
                .map_or(f64::NAN, |v| pct(v.gate_steps)),
            governor_pct: self
                .tox
                .as_ref()
                .and_then(|l| l.v2.as_ref())
                .map_or(f64::NAN, |v| pct(v.blocked_steps)),
        }
    }
}
