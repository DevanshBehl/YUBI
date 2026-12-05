//! Configuration: every tunable parameter lives in TOML (spec §0 "Defence").
//!
//! A run is described by two files:
//! * `configs/base.toml`: engine, ledger, risk, session, strategy and bench
//!   settings shared by every regime;
//! * `configs/regimes/<name>.toml`: the market regime (fundamental process and
//!   trader population).
//!
//! Every struct uses `deny_unknown_fields` and there are no serde defaults, so a
//! typo or a missing parameter is a load error rather than a silent default.
//! [`RunConfig::validate`] then checks the cross-field constraints; a
//! pathological config is rejected at load and never reaches the simulator.

use serde::Deserialize;
use std::fmt;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum ConfigError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    Parse {
        path: PathBuf,
        message: String,
    },
    /// All validation failures, not just the first one.
    Invalid {
        path: PathBuf,
        problems: Vec<String>,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Io { path, source } => {
                write!(f, "cannot read {}: {}", path.display(), source)
            }
            ConfigError::Parse { path, message } => {
                write!(f, "cannot parse {}: {}", path.display(), message)
            }
            ConfigError::Invalid { path, problems } => {
                writeln!(f, "invalid config {}:", path.display())?;
                for p in problems {
                    writeln!(f, "  - {p}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ConfigError {}

// ---------------------------------------------------------------------------
// Base config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BaseConfig {
    pub engine: EngineConfig,
    pub ledger: LedgerConfig,
    pub risk: RiskConfig,
    pub sim: SimConfig,
    pub mm: MmConfig,
    pub obligation: ObligationConfig,
    pub naive: NaiveConfig,
    pub avellaneda: AvellanedaConfig,
    pub estimators: EstimatorConfig,
    pub toxicity: ToxicityConfig,
    pub bench: BenchConfig,
}

/// Matching engine (§3). Prices are `u64` ticks, quantities `u64` lots.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EngineConfig {
    /// Reference price at start (ticks). Seeds the collar so it always exists (fixes B8).
    pub initial_reference: u64,
    /// Max distance (ticks) from the reference price for limit prices and for
    /// how deep a market order may sweep.
    pub collar_ticks: u64,
    /// Level compaction (fixes B11): compact when tombstones exceed
    /// `compaction_ratio_pct`% of the queue AND at least `compaction_min_tombstones`.
    pub compaction_min_tombstones: usize,
    pub compaction_ratio_pct: u8,
}

/// Ledger (§6). Fees are given in bps (negative = rebate) and must be a
/// multiple of 0.1 bp; the ledger works in whole tenth-bps so that, with cash
/// stored in units of `1/CASH_SCALE` tick·lot, every fee is an exact integer.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LedgerConfig {
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
}

/// Cash is stored in units of `1 / CASH_SCALE` tick·lot (spec §6). A fee of
/// `f` tenth-bps on a notional of `n` tick·lot is `n·f / 100_000` tick·lot,
/// i.e. exactly `n·f` cash units: no rounding anywhere.
pub const CASH_SCALE: i128 = 100_000;

/// Largest fee magnitude accepted (bps).
pub const MAX_FEE_BPS: f64 = 1_000.0;

/// `bps` as whole tenth-bps, or `None` if it is not finite, out of range, or
/// not a multiple of 0.1 bp.
pub fn fee_tenth_bps(bps: f64) -> Option<i32> {
    if !bps.is_finite() || bps.abs() > MAX_FEE_BPS {
        return None;
    }
    let tenths = (bps * 10.0).round();
    // Tolerance absorbs binary representation error of decimal literals (0.3·10).
    if (bps * 10.0 - tenths).abs() > 1e-6 {
        return None;
    }
    Some(tenths as i32)
}

impl LedgerConfig {
    /// Maker fee in tenth-bps. Valid after [`BaseConfig::problems`] is empty.
    pub fn maker_tenth_bps(&self) -> i32 {
        fee_tenth_bps(self.maker_fee_bps).expect("validated: maker_fee_bps")
    }
    /// Taker fee in tenth-bps. Valid after [`BaseConfig::problems`] is empty.
    pub fn taker_tenth_bps(&self) -> i32 {
        fee_tenth_bps(self.taker_fee_bps).expect("validated: taker_fee_bps")
    }
    /// Fee per lot in ticks at `price` ticks (for the report header).
    pub fn per_lot_ticks(bps: f64, price: u64) -> f64 {
        price as f64 * bps / 10_000.0
    }
}

/// Pre-trade risk gate and kill switch (§7).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RiskConfig {
    /// Worst-case inventory cap (lots), assuming every open order fills.
    pub max_inv: i64,
    pub max_order_qty: u64,
    /// Max distance of a quote from mid (ticks).
    pub max_quote_distance: u64,
    pub max_msgs_per_step: u32,
    /// MTM drawdown from peak that trips the kill switch (tick·lot units).
    pub max_drawdown: i64,
    /// Toxicity score above which the halt counter runs.
    pub tox_halt_threshold: f64,
    /// Consecutive steps above `tox_halt_threshold` that trip the kill switch.
    pub tox_halt_steps: u32,
}

/// Market-maker obligations (§7.1, M5 review), applied to every MM strategy.
/// A step counts as *present* when the MM has both sides resting, each with at
/// least `min_size_lots`, and its own spread (best own ask − best own bid) is
/// at most `max_spread_ticks`. Presence is measured over the Open steps after
/// warmup and before flatten mode.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ObligationConfig {
    /// Required fraction of measured steps present (0..=1).
    pub min_presence: f64,
    pub max_spread_ticks: u64,
    pub min_size_lots: u64,
    /// RTS 8 "comparable size" (M7 review): at each counted step,
    /// `min(bid_size, ask_size) >= min_size_ratio · max(bid_size, ask_size)`,
    /// sizes being the MM's total quantity at its best price on each side.
    pub min_size_ratio: f64,
    /// The summary marks a strategy FAILING in a regime where fewer than this
    /// fraction of runs met the obligation.
    pub min_met_rate: f64,
}

/// Session timing and simulator switches (§4).
///
/// Phases: `PreOpen` for steps `0..post_only_step`, `PostOnly` (the book is
/// seeded; only non-crossing orders) for `post_only_step..open_step`, `Open`
/// for `open_step..close_step`, then `Closed`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SimConfig {
    /// Seconds per step.
    pub dt: f64,
    /// `PreOpen -> PostOnly` at this step.
    pub post_only_step: u64,
    /// `PostOnly -> Open` at this step.
    pub open_step: u64,
    /// `Open -> Closed` at this step; this is also the A–S horizon `T`.
    pub close_step: u64,
    /// MM warmup, counted from `open_step`: the MM only observes (estimators
    /// update, no quotes) until BOTH `warmup_steps` have passed AND
    /// `warmup_min_trades` public trades have been observed, or until
    /// `warmup_max_steps` have passed, whichever comes first: on that timeout
    /// the MM starts on its priors and the run records `warmup_timeout`.
    pub warmup_steps: u64,
    pub warmup_min_trades: u64,
    pub warmup_max_steps: u64,
    /// MM enters flatten mode at `close_step - flatten_window`.
    pub flatten_window: u64,
    /// Depth (levels per side) of the `MarketView` given to participants.
    pub book_depth: usize,
    /// `ledger.check_conservation()` runs every step regardless. The full
    /// book check and the full ledger reconciliation run every
    /// `invariant_every` steps and at session end (M5 review; 1 = every step,
    /// as in `tests/invariant_soak.rs`).
    pub invariant_every: u64,
    /// MM order latency in steps. MUST be >= sniper latency (adverse selection).
    pub mm_latency: u64,
    /// Markout horizons in steps (§8).
    pub markout_horizons: Vec<u64>,
}

/// Quoting parameters common to every MM strategy (§5.4).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MmConfig {
    /// Base quote size per side (lots), before toxicity scaling.
    pub quote_size: u64,
    /// Minimum `ask_ticks - bid_ticks`.
    pub min_spread_ticks: u64,
    /// Requote when size changes by more than this many lots.
    pub requote_size_threshold: u64,
    /// MM quotes post-only.
    pub post_only: bool,
}

/// Naive symmetric baseline (§5.1).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NaiveConfig {
    /// Quotes at `mid ± half_spread` ticks (the untuned `naive`).
    pub half_spread: f64,
    /// Grid searched by `tune-naive` on tuning seeds (ticks).
    pub tune_grid: Vec<f64>,
    /// `naive_tuned`'s half-spread: the grid point `tune-naive` picked,
    /// frozen here by hand (M5 review).
    pub tuned_half_spread: f64,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AsVariant {
    /// Finite-horizon Avellaneda–Stoikov (2008).
    As,
    /// Guéant–Lehalle–Fernandez-Tapia infinite-horizon closed form.
    Glft,
}

/// Avellaneda–Stoikov (§5.2).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AvellanedaConfig {
    pub variant: AsVariant,
    /// Risk aversion γ (1/(tick·lot)): ONE global value, frozen from
    /// `tune-as` on tuning seeds (M6 review: no per-regime γ).
    pub gamma: f64,
    /// Grid searched by `tune-as`.
    pub gamma_grid: Vec<f64>,
    /// Clamp the total quoted spread to `obligation.max_spread_ticks`,
    /// centred on the reservation price (§7.1 compliance; M6 review).
    pub obligation_clamp: bool,
    /// `as_widen` control (M9 review): fixed extra ticks per side.
    pub widen_ticks: f64,
}

/// Online estimators (§5.3).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EstimatorConfig {
    /// σ prior (ticks/√s), used until the EWMA warms up.
    pub sigma_prior: f64,
    pub sigma_halflife_s: f64,
    pub sigma_min: f64,
    /// Steps of mid history needed before σ̂ replaces the prior.
    pub sigma_warmup_steps: u64,
    /// Fill intensity λ(δ) = A·e^(−kδ) priors.
    pub a_prior: f64,
    pub k_prior: f64,
    pub k_min: f64,
    pub k_max: f64,
    /// Fills needed before the fitted (A, k) replace the priors.
    pub min_fills: u64,
    pub intensity_halflife_s: f64,
    /// Number of 1-tick δ bins tracked.
    pub max_delta_bins: usize,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ToxModel {
    Linear,
    Logreg,
}

/// Toxicity layer (§5.5). Enabled per strategy (`as_tox`, `as_tox_logreg`).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToxicityConfig {
    pub feature_halflife_s: f64,
    pub markout_horizon_steps: u64,
    pub vol_short_halflife_s: f64,
    pub vol_long_halflife_s: f64,
    /// Half-life of the online z-score's mean and variance (M9).
    pub z_halflife_s: f64,
    /// z = 0 until this many steps have been seen.
    pub z_warmup_steps: u64,
    /// Per-fill EWMA weight of the own-markout feature.
    pub markout_fill_weight: f64,
    /// The own-markout feature is z-scored per matured fill (half-life in
    /// fills), with z = 0 for the first `z_warmup_fills` fills per side.
    pub z_halflife_fills: f64,
    pub z_warmup_fills: u64,
    /// Every z is clipped to ±z_clip.
    pub z_clip: f64,
    /// Half-life of the slow score EWMA the kill switch reads.
    pub kill_score_halflife_s: f64,
    /// Spread multiplier `1 + alpha·score`.
    pub alpha: f64,
    /// Size multiplier `1 - beta·score`.
    pub beta: f64,
    /// Reservation shift `kappa·imbalance·σ`.
    pub kappa: f64,
    pub pull_threshold: f64,
    pub cooldown_steps: u64,
    pub logreg_lr: f64,
    pub logreg_l2: f64,
    /// `tune-tox` grids (pre-declared in spec §5.5 before any run).
    pub alpha_grid: Vec<f64>,
    pub kappa_grid: Vec<f64>,
    pub pull_grid: Vec<f64>,
    /// v2 absolute gate: act only while the own-markout EWMA < −gate_c × own
    /// half-spread (fixed, not tuned).
    pub gate_c: f64,
    /// v2 governor: pulls only while running presence ≥ min_presence +
    /// governor_margin (fixed, not tuned).
    pub governor_margin: f64,
}

/// Benchmark harness (§8).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BenchConfig {
    /// Tuning seeds are `0..n_tune`.
    pub n_tune: u64,
    /// Evaluation seeds are `eval_seed_start..eval_seed_start + n_eval`.
    pub eval_seed_start: u64,
    pub n_eval: u64,
    pub strategies: Vec<String>,
    /// Added to `strategies` by `bench --full` (`make bench-full`), M8 review.
    pub full_strategies: Vec<String>,
    /// Strategy every other one is compared against, paired by seed.
    pub baseline: String,
    /// Further paired comparisons, each against this strategy (M8 review:
    /// "does toxicity add value over A–S?").
    pub also_paired_vs: Vec<String>,
    /// The submitted agent (docs/DISCLOSURES.md selection rule, `yubi-mm select`):
    /// the `run` default, and always in `make run`'s strategies.
    pub default_agent: String,
    /// Candidates for `yubi-mm select`.
    pub select_candidates: Vec<String>,
    /// Amended rule (docs/DISCLOSURES.md, post-eval): share of tuning runs per
    /// regime that must meet the obligation (or, for `governed`, the
    /// spread/size test).
    pub select_min_met: f64,
    /// Spread/size test: a run passes if two-sided-but-failing steps are at
    /// most this % of its measured steps.
    pub select_rule_fail_pct: f64,
    /// Strategies with the compliance governor.
    pub governed: Vec<String>,
    /// The agent if the winner is not a governed strategy.
    pub select_fallback: String,
    /// `bench --full` robustness check: `default_agent` in the same market
    /// as these competing MMs (eval seeds, base fees, no tuning).
    pub competitors: Vec<String>,
    /// Regime names, resolved to `configs/regimes/<name>.toml`.
    pub regimes: Vec<String>,
    /// Worker threads; 0 = `available_parallelism`.
    pub threads: usize,
    /// Extra fee schedules, each re-run against the `[ledger]` base case so the
    /// report shows PnL with and without e.g. a maker rebate.
    pub fee_cases: Vec<FeeCase>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FeeCase {
    pub name: String,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
}

pub const STRATEGIES: &[&str] = &[
    "naive_tuned",
    "naive",
    "as",
    "as_gamma0",
    "as_tox",
    "as_tox_logreg",
    "as_widen",
    "as_tox_v2",
    "as_tox_logreg_v2",
    "as_tox_gov",
];

// ---------------------------------------------------------------------------
// Regime config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RegimeConfig {
    pub name: String,
    /// Held-out regimes are never used with tuning seeds (§4.3).
    pub heldout: bool,
    pub fundamental: FundamentalConfig,
    pub traders: TradersConfig,
}

/// Hidden fundamental `V_t` (ticks, f64): ABM + compound-Poisson jumps (§4.1).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FundamentalConfig {
    /// Drift μ (ticks/s).
    pub mu: f64,
    /// Draw the drift's sign per seed, ±|μ| 50/50, from the fundamental
    /// stream (M7 review): a market-neutral evaluation must not depend on the
    /// drift's direction. Default false (μ used as given).
    #[serde(default)]
    pub random_drift_sign: bool,
    /// Volatility σ (ticks/√s).
    pub sigma: f64,
    /// Jump intensity λ_j (jumps/s).
    pub jump_rate: f64,
    /// Jump size ~ N(0, jump_sigma) ticks.
    pub jump_sigma: f64,
    /// Seeded jump cluster with a one-sided noise burst (held-out flash regime).
    pub jump_cluster: Option<JumpClusterConfig>,
}

/// A flash event whose timing, direction and sizes are all drawn from the
/// seed's fundamental stream; nothing is pinned to a step number.
///
/// * direction `d = −1` with probability `down_prob`, else `+1`;
/// * the first jump lands at a step drawn uniformly from
///   `[open + window_start_frac·L, open + window_end_frac·L]`, where
///   `L = close − flatten_window − open` is the tradable session;
/// * the remaining `count − 1` jumps follow at gaps drawn uniformly from
///   `[gap_min_s, gap_max_s]`;
/// * each jump is `d · |N(size_sigmas, size_sd_sigmas)| · σ·√dt` ticks, i.e. its
///   size is measured in multiples of the regime's per-step σ;
/// * from the first jump, for `burst_duration_s`, a noise order goes in the
///   crash direction with probability `burst_one_sided_prob`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct JumpClusterConfig {
    pub count: u32,
    pub size_sigmas: f64,
    pub size_sd_sigmas: f64,
    pub gap_min_s: f64,
    pub gap_max_s: f64,
    pub window_start_frac: f64,
    pub window_end_frac: f64,
    pub down_prob: f64,
    pub burst_one_sided_prob: f64,
    pub burst_duration_s: f64,
}

impl JumpClusterConfig {
    /// Latest step offset of the last jump after the first (all gaps maximal).
    pub fn max_span_steps(&self, dt: f64) -> u64 {
        let gap = (self.gap_max_s / dt).ceil() as u64;
        gap * (self.count.saturating_sub(1) as u64)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TradersConfig {
    pub liquidity_provider: LiquidityProviderConfig,
    pub noise: NoiseConfig,
    pub informed: InformedConfig,
    pub momentum: MomentumConfig,
    pub sniper: SniperConfig,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LiquidityProviderConfig {
    pub count: u32,
    pub latency: u64,
    /// Rest at `V̂ ± Exp(offset_mean)` ticks, where `V̂ = V + N(0, v_noise)`
    /// is drawn independently per order: LPs do not track `V` perfectly.
    pub offset_mean: f64,
    /// Standard deviation of the LP's view of `V` (ticks), per order.
    pub v_noise: f64,
    /// Per-order, per-step cancel probability.
    pub p_cancel: f64,
    /// New orders per step per LP is Poisson(orders_per_step).
    pub orders_per_step: f64,
    /// Size = 1 + Geometric(size_p).
    pub size_p: f64,
    /// Max resting orders per LP.
    pub max_resting: u32,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NoiseConfig {
    pub count: u32,
    pub latency: u64,
    /// Orders per second per trader (Poisson).
    pub rate: f64,
    pub size_p: f64,
    pub buy_prob: f64,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InformedConfig {
    pub count: u32,
    pub latency: u64,
    /// Signal noise: sees `V + N(0, sigma_signal)`.
    pub sigma_signal: f64,
    /// Edge threshold θ (ticks).
    pub theta: f64,
    pub size: u64,
    /// Probability of acting on a signal in a given step (participation).
    pub participation: f64,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MomentumConfig {
    pub count: u32,
    pub latency: u64,
    pub halflife_s: f64,
    /// Trade when |EWMA of mid returns| (ticks/step) exceeds this.
    pub threshold: f64,
    pub size: u64,
    /// Min steps between trades per trader.
    pub cooldown_steps: u64,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SniperConfig {
    pub count: u32,
    pub latency: u64,
    /// Reacts when |ΔV| in one step exceeds this (ticks).
    pub jump_threshold: f64,
    /// Only hits quotes at least this far on the wrong side of the new V (ticks).
    pub min_edge: f64,
    pub max_size: u64,
}

// ---------------------------------------------------------------------------
// Combined run config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct RunConfig {
    pub base: BaseConfig,
    pub regime: RegimeConfig,
}

fn read(path: &Path) -> Result<String, ConfigError> {
    std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn parse<T: for<'de> Deserialize<'de>>(path: &Path, text: &str) -> Result<T, ConfigError> {
    toml::from_str(text).map_err(|e| ConfigError::Parse {
        path: path.to_path_buf(),
        message: e.to_string(),
    })
}

impl BaseConfig {
    pub fn from_toml_str(text: &str) -> Result<Self, ConfigError> {
        let path = Path::new("<string>");
        let cfg: Self = parse(path, text)?;
        cfg.check(path)?;
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let cfg: Self = parse(path, &read(path)?)?;
        cfg.check(path)?;
        Ok(cfg)
    }

    fn check(&self, path: &Path) -> Result<(), ConfigError> {
        let problems = self.problems();
        if problems.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Invalid {
                path: path.to_path_buf(),
                problems,
            })
        }
    }

    /// All violated constraints of the base config on its own.
    pub fn problems(&self) -> Vec<String> {
        let mut p = Problems::default();
        let e = &self.engine;
        p.req(
            e.initial_reference > 0,
            "engine.initial_reference must be > 0",
        );
        p.req(e.collar_ticks > 0, "engine.collar_ticks must be > 0");
        p.req(
            e.collar_ticks < e.initial_reference,
            "engine.collar_ticks must be < engine.initial_reference (prices must stay positive)",
        );
        p.req(
            e.compaction_ratio_pct > 0 && e.compaction_ratio_pct <= 100,
            "engine.compaction_ratio_pct must be in 1..=100",
        );

        let l = &self.ledger;
        p.fees("ledger", l.maker_fee_bps, l.taker_fee_bps);

        let r = &self.risk;
        p.req(r.max_inv > 0, "risk.max_inv must be > 0");
        p.req(r.max_order_qty > 0, "risk.max_order_qty must be > 0");
        p.req(
            r.max_order_qty as i128 <= r.max_inv as i128,
            "risk.max_order_qty must be <= risk.max_inv",
        );
        p.req(
            r.max_quote_distance > 0,
            "risk.max_quote_distance must be > 0",
        );
        p.req(
            r.max_quote_distance <= e.collar_ticks,
            "risk.max_quote_distance must be <= engine.collar_ticks",
        );
        p.req(
            r.max_msgs_per_step >= 2,
            "risk.max_msgs_per_step must be >= 2 (one per side)",
        );
        p.req(r.max_drawdown > 0, "risk.max_drawdown must be > 0");
        let o = &self.obligation;
        p.unit("obligation.min_presence", o.min_presence);
        p.unit("obligation.min_met_rate", o.min_met_rate);
        p.unit("obligation.min_size_ratio", o.min_size_ratio);
        p.req(
            o.max_spread_ticks >= 1,
            "obligation.max_spread_ticks must be >= 1",
        );
        p.req(
            o.min_size_lots >= 1 && o.min_size_lots <= r.max_order_qty,
            "obligation.min_size_lots must be in 1..=risk.max_order_qty",
        );
        p.unit("risk.tox_halt_threshold", r.tox_halt_threshold);
        p.req(r.tox_halt_steps > 0, "risk.tox_halt_steps must be > 0");

        let s = &self.sim;
        p.pos("sim.dt", s.dt);
        p.req(
            s.post_only_step < s.open_step,
            "sim.post_only_step must be < sim.open_step (the book is seeded before Open)",
        );
        p.req(
            s.open_step < s.close_step,
            "sim.open_step must be < sim.close_step",
        );
        p.req(s.flatten_window > 0, "sim.flatten_window must be > 0");
        p.req(
            s.warmup_max_steps >= s.warmup_steps,
            "sim.warmup_max_steps must be >= sim.warmup_steps",
        );
        p.req(
            s.warmup_max_steps + s.flatten_window < s.close_step.saturating_sub(s.open_step),
            "sim.warmup_max_steps + sim.flatten_window must be shorter than the open session \
             (the MM must get to quote)",
        );
        p.req(s.book_depth > 0, "sim.book_depth must be > 0");
        p.req(s.mm_latency >= 1, "sim.mm_latency must be >= 1 step");
        p.req(
            s.invariant_every >= 1,
            "sim.invariant_every must be >= 1 step",
        );
        p.req(
            !s.markout_horizons.is_empty(),
            "sim.markout_horizons must not be empty",
        );
        for &h in &s.markout_horizons {
            p.req(
                h >= 1 && h < s.close_step.saturating_sub(s.open_step),
                format!("sim.markout_horizons entry {h} must be in 1..session length"),
            );
        }

        let m = &self.mm;
        p.req(m.quote_size > 0, "mm.quote_size must be > 0");
        p.req(
            m.quote_size <= r.max_order_qty,
            "mm.quote_size must be <= risk.max_order_qty",
        );
        p.req(m.min_spread_ticks >= 1, "mm.min_spread_ticks must be >= 1");

        p.req(
            self.naive.half_spread.is_finite() && self.naive.half_spread >= 0.5,
            "naive.half_spread must be finite and >= 0.5",
        );
        p.pos("avellaneda.gamma", self.avellaneda.gamma);
        p.req(
            !self.avellaneda.gamma_grid.is_empty(),
            "avellaneda.gamma_grid must not be empty",
        );
        for &g in &self.avellaneda.gamma_grid {
            p.pos("avellaneda.gamma_grid[]", g);
        }
        p.req(
            self.obligation.max_spread_ticks >= m.min_spread_ticks,
            "obligation.max_spread_ticks must be >= mm.min_spread_ticks",
        );

        let est = &self.estimators;
        p.pos("estimators.sigma_prior", est.sigma_prior);
        p.pos("estimators.sigma_halflife_s", est.sigma_halflife_s);
        p.pos("estimators.sigma_min", est.sigma_min);
        p.pos("estimators.a_prior", est.a_prior);
        p.pos("estimators.k_prior", est.k_prior);
        p.pos("estimators.k_min", est.k_min);
        p.pos("estimators.k_max", est.k_max);
        p.pos("estimators.intensity_halflife_s", est.intensity_halflife_s);
        p.req(est.k_min <= est.k_max, "estimators.k_min must be <= k_max");
        p.req(
            est.k_prior >= est.k_min && est.k_prior <= est.k_max,
            "estimators.k_prior must lie in [k_min, k_max]",
        );
        p.req(
            est.sigma_prior >= est.sigma_min,
            "estimators.sigma_prior must be >= sigma_min",
        );
        p.req(est.min_fills > 0, "estimators.min_fills must be > 0");
        p.req(
            est.max_delta_bins >= 2,
            "estimators.max_delta_bins must be >= 2 (a fit needs two points)",
        );

        let t = &self.toxicity;
        p.pos("toxicity.feature_halflife_s", t.feature_halflife_s);
        p.pos("toxicity.vol_short_halflife_s", t.vol_short_halflife_s);
        p.pos("toxicity.vol_long_halflife_s", t.vol_long_halflife_s);
        p.req(
            t.vol_short_halflife_s < t.vol_long_halflife_s,
            "toxicity.vol_short_halflife_s must be < vol_long_halflife_s",
        );
        p.req(
            t.markout_horizon_steps >= 1,
            "toxicity.markout_horizon_steps must be >= 1",
        );
        p.pos("toxicity.z_halflife_s", t.z_halflife_s);
        p.pos("toxicity.z_halflife_fills", t.z_halflife_fills);
        p.pos("toxicity.z_clip", t.z_clip);
        p.pos("toxicity.kill_score_halflife_s", t.kill_score_halflife_s);
        p.req(
            t.markout_fill_weight > 0.0 && t.markout_fill_weight <= 1.0,
            "toxicity.markout_fill_weight must be in (0, 1]",
        );
        for (name, g) in [
            ("alpha_grid", &t.alpha_grid),
            ("kappa_grid", &t.kappa_grid),
            ("pull_grid", &t.pull_grid),
        ] {
            p.req(!g.is_empty(), format!("toxicity.{name} must not be empty"));
            for &x in g.iter() {
                p.req(
                    x.is_finite() && x >= 0.0,
                    format!("toxicity.{name} entries must be finite and >= 0"),
                );
            }
        }
        p.nonneg("toxicity.alpha", t.alpha);
        p.nonneg("toxicity.gate_c", t.gate_c);
        p.unit("toxicity.governor_margin", t.governor_margin);
        p.req(
            self.obligation.min_presence + t.governor_margin <= 1.0,
            "obligation.min_presence + toxicity.governor_margin must be <= 1",
        );
        p.nonneg("avellaneda.widen_ticks", self.avellaneda.widen_ticks);
        p.req(
            self.bench.strategies.contains(&self.bench.default_agent),
            "bench.default_agent must be in bench.strategies (it goes into make run)",
        );
        p.req(
            self.bench.select_candidates.contains(&self.bench.baseline),
            "bench.select_candidates must include bench.baseline",
        );
        p.unit("toxicity.beta", t.beta);
        p.nonneg("toxicity.kappa", t.kappa);
        p.unit("toxicity.pull_threshold", t.pull_threshold);
        p.pos("toxicity.logreg_lr", t.logreg_lr);
        p.nonneg("toxicity.logreg_l2", t.logreg_l2);

        let b = &self.bench;
        p.req(b.n_eval > 0, "bench.n_eval must be > 0");
        p.req(
            b.eval_seed_start >= b.n_tune,
            "bench eval seeds must be disjoint from tuning seeds (eval_seed_start >= n_tune)",
        );
        p.req(
            !b.strategies.is_empty(),
            "bench.strategies must not be empty",
        );
        for s in b
            .strategies
            .iter()
            .chain(&b.full_strategies)
            .chain(&b.also_paired_vs)
            .chain(&b.select_candidates)
            .chain(&b.governed)
            .chain(std::iter::once(&b.select_fallback))
            .chain(&b.competitors)
            .chain(std::iter::once(&b.default_agent))
        {
            p.req(
                STRATEGIES.contains(&s.as_str()),
                format!("bench.strategies: unknown strategy {s:?} (known: {STRATEGIES:?})"),
            );
        }
        p.req(
            b.strategies.contains(&b.baseline),
            format!(
                "bench.baseline {:?} must be one of bench.strategies (paired baseline)",
                b.baseline
            ),
        );
        let n = &self.naive;
        p.pos("naive.half_spread", n.half_spread);
        p.pos("naive.tuned_half_spread", n.tuned_half_spread);
        p.req(!n.tune_grid.is_empty(), "naive.tune_grid must not be empty");
        for &h in &n.tune_grid {
            p.pos("naive.tune_grid[]", h);
        }
        let mut names: Vec<&str> = Vec::new();
        for fc in &b.fee_cases {
            p.req(
                !fc.name.is_empty() && fc.name != "base" && !names.contains(&fc.name.as_str()),
                format!(
                    "bench.fee_cases: name {:?} must be non-empty, unique and not \"base\"",
                    fc.name
                ),
            );
            names.push(&fc.name);
            p.fees(
                &format!("bench.fee_cases[{}]", fc.name),
                fc.maker_fee_bps,
                fc.taker_fee_bps,
            );
        }
        p.req(!b.regimes.is_empty(), "bench.regimes must not be empty");
        for r in &b.regimes {
            p.req(
                !r.is_empty() && r.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                format!("bench.regimes: {r:?} is not a valid regime name"),
            );
        }
        p.0
    }
}

impl BaseConfig {
    /// One line per fee schedule with the per-lot fee in ticks at the reference
    /// price, so the fee scale is visible next to spreads (summary header).
    pub fn fee_header(&self) -> Vec<String> {
        let px = self.engine.initial_reference;
        let line = |name: &str, maker: f64, taker: f64| {
            format!(
                "fees[{name}]: maker {maker:+.1} bp = {:+.2} ticks/lot, taker {taker:+.1} bp = \
                 {:+.2} ticks/lot (at {px} ticks)",
                LedgerConfig::per_lot_ticks(maker, px),
                LedgerConfig::per_lot_ticks(taker, px),
            )
        };
        let mut out = vec![line(
            "base",
            self.ledger.maker_fee_bps,
            self.ledger.taker_fee_bps,
        )];
        for fc in &self.bench.fee_cases {
            out.push(line(&fc.name, fc.maker_fee_bps, fc.taker_fee_bps));
        }
        out
    }

    /// Session phase boundaries, for the summary header.
    /// Session phases as inclusive step ranges (`a–b`).
    pub fn session_header(&self) -> String {
        let s = &self.sim;
        format!(
            "session (steps, inclusive): pre-open 0–{} | post-only {}–{} | open {}–{} (warmup ≥ {} \
             steps and ≥ {} public trades, at most {} steps; flatten from step {}) | closed at {}",
            s.post_only_step - 1,
            s.post_only_step,
            s.open_step - 1,
            s.open_step,
            s.close_step - 1,
            s.warmup_steps,
            s.warmup_min_trades,
            s.warmup_max_steps,
            s.close_step - s.flatten_window,
            s.close_step
        )
    }
}

impl RegimeConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let cfg: Self = parse(path, &read(path)?)?;
        let problems = cfg.problems();
        if problems.is_empty() {
            Ok(cfg)
        } else {
            Err(ConfigError::Invalid {
                path: path.to_path_buf(),
                problems,
            })
        }
    }

    pub fn from_toml_str(text: &str) -> Result<Self, ConfigError> {
        let path = Path::new("<string>");
        let cfg: Self = parse(path, text)?;
        let problems = cfg.problems();
        if problems.is_empty() {
            Ok(cfg)
        } else {
            Err(ConfigError::Invalid {
                path: path.to_path_buf(),
                problems,
            })
        }
    }

    /// All violated constraints of the regime config on its own.
    pub fn problems(&self) -> Vec<String> {
        let mut p = Problems::default();
        p.req(!self.name.is_empty(), "name must not be empty");

        let f = &self.fundamental;
        p.finite("fundamental.mu", f.mu);
        p.nonneg("fundamental.sigma", f.sigma);
        p.nonneg("fundamental.jump_rate", f.jump_rate);
        p.nonneg("fundamental.jump_sigma", f.jump_sigma);
        if let Some(c) = &f.jump_cluster {
            let n = "fundamental.jump_cluster";
            p.req(c.count > 0, format!("{n}.count must be > 0"));
            p.pos(&format!("{n}.size_sigmas"), c.size_sigmas);
            p.nonneg(&format!("{n}.size_sd_sigmas"), c.size_sd_sigmas);
            p.pos(&format!("{n}.gap_min_s"), c.gap_min_s);
            p.req(
                c.gap_max_s.is_finite() && c.gap_max_s >= c.gap_min_s,
                format!("{n}.gap_max_s must be finite and >= gap_min_s"),
            );
            p.unit(&format!("{n}.window_start_frac"), c.window_start_frac);
            p.unit(&format!("{n}.window_end_frac"), c.window_end_frac);
            p.req(
                c.window_start_frac <= c.window_end_frac,
                format!("{n}.window_start_frac must be <= window_end_frac"),
            );
            p.unit(&format!("{n}.down_prob"), c.down_prob);
            p.unit(&format!("{n}.burst_one_sided_prob"), c.burst_one_sided_prob);
            p.nonneg(&format!("{n}.burst_duration_s"), c.burst_duration_s);
            p.req(
                f.sigma > 0.0,
                format!("{n} needs fundamental.sigma > 0 (jump sizes are in units of σ)"),
            );
        }

        let t = &self.traders;
        let lp = &t.liquidity_provider;
        p.latency("traders.liquidity_provider.latency", lp.latency);
        p.pos("traders.liquidity_provider.offset_mean", lp.offset_mean);
        p.nonneg("traders.liquidity_provider.v_noise", lp.v_noise);
        p.unit("traders.liquidity_provider.p_cancel", lp.p_cancel);
        p.nonneg(
            "traders.liquidity_provider.orders_per_step",
            lp.orders_per_step,
        );
        p.open_unit("traders.liquidity_provider.size_p", lp.size_p);
        p.req(
            lp.count == 0 || lp.max_resting > 0,
            "traders.liquidity_provider.max_resting must be > 0",
        );

        let n = &t.noise;
        p.latency("traders.noise.latency", n.latency);
        p.nonneg("traders.noise.rate", n.rate);
        p.open_unit("traders.noise.size_p", n.size_p);
        p.unit("traders.noise.buy_prob", n.buy_prob);

        let i = &t.informed;
        p.latency("traders.informed.latency", i.latency);
        p.nonneg("traders.informed.sigma_signal", i.sigma_signal);
        p.nonneg("traders.informed.theta", i.theta);
        p.req(
            i.count == 0 || i.size > 0,
            "traders.informed.size must be > 0",
        );
        p.unit("traders.informed.participation", i.participation);

        let m = &t.momentum;
        p.latency("traders.momentum.latency", m.latency);
        p.pos("traders.momentum.halflife_s", m.halflife_s);
        p.pos("traders.momentum.threshold", m.threshold);
        p.req(
            m.count == 0 || m.size > 0,
            "traders.momentum.size must be > 0",
        );

        let s = &t.sniper;
        p.latency("traders.sniper.latency", s.latency);
        p.pos("traders.sniper.jump_threshold", s.jump_threshold);
        p.nonneg("traders.sniper.min_edge", s.min_edge);
        p.req(
            s.count == 0 || s.max_size > 0,
            "traders.sniper.max_size must be > 0",
        );

        p.req(
            t.liquidity_provider.count > 0,
            "traders.liquidity_provider.count must be > 0 (the book needs background depth)",
        );
        p.0
    }
}

impl RunConfig {
    /// Load and validate a base + regime pair, including cross-file constraints.
    pub fn load(base_path: &Path, regime_path: &Path) -> Result<Self, ConfigError> {
        let base = BaseConfig::load(base_path)?;
        let regime = RegimeConfig::load(regime_path)?;
        let cfg = RunConfig { base, regime };
        let problems = cfg.cross_problems();
        if problems.is_empty() {
            Ok(cfg)
        } else {
            Err(ConfigError::Invalid {
                path: regime_path.to_path_buf(),
                problems,
            })
        }
    }

    /// Validate an already-built pair (used by tests and in-process callers).
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut all = self.base.problems();
        all.extend(self.regime.problems());
        all.extend(self.cross_problems());
        if all.is_empty() {
            Ok(())
        } else {
            Err(all)
        }
    }

    fn cross_problems(&self) -> Vec<String> {
        let mut p = Problems::default();
        let s = &self.base.sim;
        let t = &self.regime.traders;
        // §4.1 MUST: the adverse-selection mechanism.
        p.req(
            s.mm_latency >= t.sniper.latency,
            format!(
                "sim.mm_latency ({}) must be >= traders.sniper.latency ({}) (§4.1)",
                s.mm_latency, t.sniper.latency
            ),
        );
        // Calibration: LPs are no faster than the MM, so their quotes can go
        // stale relative to V while the MM's need not (docs/CALIBRATION.md).
        p.req(
            t.liquidity_provider.latency >= s.mm_latency,
            format!(
                "traders.liquidity_provider.latency ({}) must be >= sim.mm_latency ({})",
                t.liquidity_provider.latency, s.mm_latency
            ),
        );
        if let Some(c) = &self.regime.fundamental.jump_cluster {
            // The whole cluster must land while the MM can be quoting: after the
            // minimum warmup and before flatten mode, whatever the seed draws.
            let (first, last) = self.cluster_start_bounds(c);
            let tradable_end = s.close_step - s.flatten_window;
            p.req(
                first >= s.open_step + s.warmup_max_steps,
                format!(
                    "fundamental.jump_cluster can start at step {first}, before the MM warmup \
                     is guaranteed over (step {}); raise window_start_frac",
                    s.open_step + s.warmup_max_steps
                ),
            );
            p.req(
                last + c.max_span_steps(s.dt) < tradable_end,
                format!(
                    "fundamental.jump_cluster can run past flatten mode (step {tradable_end}); \
                     lower window_end_frac, count or gap_max_s"
                ),
            );
        }
        p.0
    }

    /// Steps the session lasts (`close_step`).
    pub fn horizon_steps(&self) -> u64 {
        self.base.sim.close_step
    }

    /// Earliest and latest step the first jump of `c` can be drawn at.
    pub fn cluster_start_bounds(&self, c: &JumpClusterConfig) -> (u64, u64) {
        let s = &self.base.sim;
        let len = (s.close_step - s.flatten_window).saturating_sub(s.open_step) as f64;
        let at = |frac: f64| s.open_step + (frac * len).floor() as u64;
        (at(c.window_start_frac), at(c.window_end_frac))
    }
}

/// Path of a named regime under a config directory.
pub fn regime_path(config_dir: &Path, name: &str) -> PathBuf {
    config_dir.join("regimes").join(format!("{name}.toml"))
}

// ---------------------------------------------------------------------------
// Validation helper
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Problems(Vec<String>);

impl Problems {
    fn req(&mut self, ok: bool, msg: impl Into<String>) {
        if !ok {
            self.0.push(msg.into());
        }
    }
    fn finite(&mut self, name: &str, v: f64) {
        self.req(v.is_finite(), format!("{name} must be finite (got {v})"));
    }
    fn pos(&mut self, name: &str, v: f64) {
        self.req(
            v.is_finite() && v > 0.0,
            format!("{name} must be finite and > 0 (got {v})"),
        );
    }
    fn nonneg(&mut self, name: &str, v: f64) {
        self.req(
            v.is_finite() && v >= 0.0,
            format!("{name} must be finite and >= 0 (got {v})"),
        );
    }
    fn unit(&mut self, name: &str, v: f64) {
        self.req(
            (0.0..=1.0).contains(&v),
            format!("{name} must be in [0, 1] (got {v})"),
        );
    }
    fn open_unit(&mut self, name: &str, v: f64) {
        self.req(
            v > 0.0 && v <= 1.0,
            format!("{name} must be in (0, 1] (got {v})"),
        );
    }
    fn fees(&mut self, name: &str, maker: f64, taker: f64) {
        let (m, t) = (fee_tenth_bps(maker), fee_tenth_bps(taker));
        self.req(
            m.is_some() && t.is_some(),
            format!(
                "{name} fees must be finite multiples of 0.1 bp within ±{MAX_FEE_BPS} bps \
                 (got maker {maker}, taker {taker})"
            ),
        );
        if let (Some(m), Some(t)) = (m, t) {
            self.req(
                t >= 0,
                format!("{name} taker fee must be >= 0 (takers never receive a rebate)"),
            );
            self.req(
                m + t >= 0,
                format!("{name} maker + taker fee must be >= 0 (the exchange cannot pay out net)"),
            );
        }
    }
    fn latency(&mut self, name: &str, v: u64) {
        self.req(
            v >= 1,
            format!("{name} must be >= 1 step (orders are delivered in a later step)"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs")
    }

    fn base() -> BaseConfig {
        BaseConfig::load(&cfg_dir().join("base.toml")).expect("base.toml loads")
    }

    fn run(name: &str) -> RunConfig {
        RunConfig::load(&cfg_dir().join("base.toml"), &regime_path(&cfg_dir(), name))
            .unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    #[test]
    fn shipped_configs_load_and_validate() {
        for name in ["calm", "trending", "volatile", "toxic", "heldout_flash"] {
            let rc = run(name);
            assert_eq!(rc.regime.name, name);
            assert!(rc.validate().is_ok());
        }
    }

    #[test]
    fn only_flash_is_heldout_and_bench_regimes_exist() {
        let b = base();
        for name in &b.bench.regimes {
            let rc = run(name);
            assert_eq!(rc.regime.heldout, name == "heldout_flash");
        }
        assert!(b.bench.regimes.iter().any(|r| r == "heldout_flash"));
    }

    #[test]
    fn unknown_field_is_rejected() {
        let text = std::fs::read_to_string(cfg_dir().join("base.toml")).unwrap();
        let bad = text.replace("[engine]", "[engine]\ntypo_field = 1");
        assert!(matches!(
            BaseConfig::from_toml_str(&bad),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn missing_field_is_rejected() {
        let text = std::fs::read_to_string(cfg_dir().join("base.toml")).unwrap();
        let bad: String = text
            .lines()
            .filter(|l| !l.trim_start().starts_with("gamma"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(matches!(
            BaseConfig::from_toml_str(&bad),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn lp_no_faster_than_mm_is_required() {
        let mut rc = run("calm");
        rc.regime.traders.liquidity_provider.latency = rc.base.sim.mm_latency - 1;
        let errs = rc.validate().unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("liquidity_provider.latency")),
            "{errs:?}"
        );
    }

    #[test]
    fn mm_slower_than_sniper_is_required() {
        let mut rc = run("calm");
        rc.base.sim.mm_latency = rc.regime.traders.sniper.latency - 1;
        let errs = rc.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("mm_latency")), "{errs:?}");
    }

    #[test]
    fn pathological_base_values_are_rejected() {
        type Mutation = Box<dyn Fn(&mut BaseConfig)>;
        let cases: Vec<(&str, Mutation)> = vec![
            ("dt", Box::new(|c| c.sim.dt = 0.0)),
            ("dt", Box::new(|c| c.sim.dt = f64::NAN)),
            (
                "open_step",
                Box::new(|c| c.sim.close_step = c.sim.open_step),
            ),
            (
                "flatten_window",
                Box::new(|c| c.sim.flatten_window = c.sim.close_step),
            ),
            ("min_spread_ticks", Box::new(|c| c.mm.min_spread_ticks = 0)),
            (
                "k_min",
                Box::new(|c| c.estimators.k_min = c.estimators.k_max + 1.0),
            ),
            ("gamma", Box::new(|c| c.avellaneda.gamma = -1.0)),
            ("taker fee", Box::new(|c| c.ledger.taker_fee_bps = -1.0)),
            ("0.1 bp", Box::new(|c| c.ledger.maker_fee_bps = 0.25)),
            ("0.1 bp", Box::new(|c| c.ledger.taker_fee_bps = f64::NAN)),
            (
                "post_only_step",
                Box::new(|c| c.sim.post_only_step = c.sim.open_step),
            ),
            (
                "warmup_max_steps",
                Box::new(|c| c.sim.warmup_max_steps = c.sim.close_step - c.sim.open_step),
            ),
            (
                "warmup_max_steps must be >=",
                Box::new(|c| c.sim.warmup_max_steps = c.sim.warmup_steps - 1),
            ),
            (
                "fee_cases",
                Box::new(|c| {
                    let dup = c.bench.fee_cases[0].clone();
                    c.bench.fee_cases.push(dup)
                }),
            ),
            ("max_inv", Box::new(|c| c.risk.max_inv = 0)),
            (
                "max_order_qty",
                Box::new(|c| c.risk.max_order_qty = c.risk.max_inv as u64 + 1),
            ),
            (
                "quote_size",
                Box::new(|c| c.mm.quote_size = c.risk.max_order_qty + 1),
            ),
            ("disjoint", Box::new(|c| c.bench.eval_seed_start = 0)),
            (
                "unknown strategy",
                Box::new(|c| c.bench.strategies.push("yolo".into())),
            ),
            (
                "bench.baseline",
                Box::new(|c| {
                    let b = c.bench.baseline.clone();
                    c.bench.strategies.retain(|s| *s != b)
                }),
            ),
            ("tune_grid", Box::new(|c| c.naive.tune_grid.clear())),
            (
                "collar_ticks",
                Box::new(|c| c.engine.collar_ticks = c.engine.initial_reference),
            ),
            (
                "markout_horizons",
                Box::new(|c| c.sim.markout_horizons = vec![0]),
            ),
            (
                "tox_halt_threshold",
                Box::new(|c| c.risk.tox_halt_threshold = 1.5),
            ),
        ];
        for (needle, mutate) in cases {
            let mut b = base();
            mutate(&mut b);
            let problems = b.problems();
            assert!(
                problems.iter().any(|p| p.contains(needle)),
                "mutation for {needle:?} not caught: {problems:?}"
            );
        }
    }

    #[test]
    fn pathological_regime_values_are_rejected() {
        let mut rc = run("calm");
        rc.regime.traders.noise.buy_prob = 1.2;
        rc.regime.traders.liquidity_provider.latency = 0;
        rc.regime.fundamental.sigma = f64::INFINITY;
        rc.regime.traders.liquidity_provider.count = 0;
        let errs = rc.validate().unwrap_err();
        for needle in [
            "buy_prob",
            "liquidity_provider.latency",
            "fundamental.sigma",
            "background depth",
        ] {
            assert!(
                errs.iter().any(|e| e.contains(needle)),
                "{needle} not caught: {errs:?}"
            );
        }
    }

    #[test]
    fn fee_tenth_bps_is_exact_on_decimal_inputs() {
        assert_eq!(fee_tenth_bps(0.0), Some(0));
        assert_eq!(fee_tenth_bps(2.0), Some(20));
        assert_eq!(fee_tenth_bps(-0.5), Some(-5));
        assert_eq!(fee_tenth_bps(0.3), Some(3));
        assert_eq!(fee_tenth_bps(-0.7), Some(-7));
        assert_eq!(fee_tenth_bps(0.05), None);
        assert_eq!(fee_tenth_bps(f64::INFINITY), None);
        assert_eq!(fee_tenth_bps(MAX_FEE_BPS + 0.1), None);
    }

    #[test]
    fn shipped_fees_are_the_approved_cases() {
        let b = base();
        assert_eq!(b.ledger.maker_tenth_bps(), 0);
        assert_eq!(b.ledger.taker_tenth_bps(), 20);
        let fc = &b.bench.fee_cases;
        assert_eq!(fc.len(), 1);
        assert_eq!(fee_tenth_bps(fc[0].maker_fee_bps), Some(-5));
        assert_eq!(fee_tenth_bps(fc[0].taker_fee_bps), Some(20));
    }

    #[test]
    fn flash_cluster_window_is_checked_against_warmup_and_flatten() {
        let mut rc = run("heldout_flash");
        rc.regime
            .fundamental
            .jump_cluster
            .as_mut()
            .unwrap()
            .window_start_frac = 0.0;
        let errs = rc.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("warmup")), "{errs:?}");

        let mut rc = run("heldout_flash");
        let c = rc.regime.fundamental.jump_cluster.as_mut().unwrap();
        c.window_end_frac = 1.0;
        let errs = rc.validate().unwrap_err();
        assert!(errs.iter().any(|e| e.contains("flatten")), "{errs:?}");
    }

    #[test]
    fn all_problems_reported_not_just_first() {
        let mut b = base();
        b.sim.dt = -1.0;
        b.mm.min_spread_ticks = 0;
        assert!(b.problems().len() >= 2);
    }
}
