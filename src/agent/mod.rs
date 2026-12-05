//! Public agent interface (spec §4.4) and market-making strategies (§5).
//!
//! An [`Agent`] sees the market only through a [`MarketView`] plus its own
//! events. The view is built from public data (book, tape, reference price,
//! fee schedule) and the agent's own state (orders, inventory). **It has no
//! field for the hidden fundamental `V`**, and the builder in `sim` takes no
//! fundamental argument. `tests/market_view.rs` pins both facts.

pub mod avellaneda;
pub mod naive;
pub mod quoting;

use crate::engine::{
    MarketStatus, OrderId, OrderRequest, Price, Qty, RequestId, RestingOrder, Side,
};

/// Reader-facing name of a strategy ID, used by every human-readable output
/// (`summary.md`, `report.html`, `latency.md`, competition and fee reports).
/// IDs stay unchanged in configs, CLI flags and `results.csv`.
pub fn display_name(id: &str) -> String {
    let s = match id {
        "naive" => "Naive MM",
        "naive_tuned" => "Naive MM (tuned baseline)",
        "as" => "A–S (Avellaneda–Stoikov)",
        "as_gamma0" => "A–S, no inventory skew",
        "as_widen" => "A–S + 1-tick widening (control)",
        "as_tox" => "A–S + toxicity v1",
        "as_tox_gov" => "A–S + toxicity + governor (submitted)",
        "as_tox_logreg" => "A–S + logreg toxicity v1",
        "as_tox_v2" => "A–S + toxicity v2 (absolute gate)",
        "as_tox_logreg_v2" => "A–S + logreg toxicity v2 (absolute gate)",
        other => other,
    };
    s.to_string()
}

/// Display name followed by the ID, for the first mention in a document.
pub fn display_with_id(id: &str) -> String {
    format!("{} (`{id}`)", display_name(id))
}

/// What an agent may ask the exchange to do. Delivered after the agent's
/// latency (§4.1). For a market maker every action passes the risk gate (§7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// `account` is overwritten by the simulator with the sender's account.
    Place(OrderRequest),
    Cancel(OrderId),
    ReduceQty(OrderId, Qty),
    Replace(OrderId, Price, Qty, RequestId),
}

/// A pluggable market-making agent. Stable and public so external agents can
/// be benchmarked against the built-in ones.
pub trait Agent {
    fn name(&self) -> &str;
    /// Called once per step (§4.1 step 3) with the agent's own events from
    /// this step's deliveries (counterparty accounts redacted).
    fn on_step(&mut self, view: &MarketView, own_events: &[crate::engine::Event]) -> Vec<Action>;
    /// The strategy's current toxicity score in `[0, 1]`, if it has one. The
    /// risk gate's kill switch halts on it (§7); `None` never halts.
    fn toxicity(&self) -> Option<f64> {
        None
    }
    /// End-of-run diagnostics for `results.csv` (NaN where not applicable).
    fn report(&self) -> AgentReport {
        AgentReport::default()
    }
}

/// Strategy diagnostics per run, over the steps the strategy quoted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgentReport {
    /// % of quoting steps where the §7.1 compliance clamp bound.
    pub clamp_pct: f64,
    /// % of quoting steps whose (A, k) came from prior, public, blend, own.
    pub source_pct: [f64; 4],
    pub sigma_mean: f64,
    pub k_mean: f64,
    pub a_mean: f64,
    /// Toxicity layer: % of quoting steps with a side pulled, and the mean
    /// of the larger side score.
    pub pulled_pct: f64,
    pub tox_score_mean: f64,
    /// v2: % of quoting steps with the absolute toxicity gate open.
    pub gate_pct: f64,
    /// v2: % of quoting steps with the gate open but pulls blocked by the
    /// compliance governor.
    pub governor_pct: f64,
}

impl Default for AgentReport {
    fn default() -> Self {
        AgentReport {
            clamp_pct: f64::NAN,
            source_pct: [f64::NAN; 4],
            sigma_mean: f64::NAN,
            k_mean: f64::NAN,
            a_mean: f64::NAN,
            pulled_pct: f64::NAN,
            tox_score_mean: f64::NAN,
            gate_pct: f64::NAN,
            governor_pct: f64::NAN,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BookLevel {
    pub price: Price,
    pub qty: u128,
}

/// A trade on the public tape: no accounts, no order ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicTrade {
    pub price: Price,
    pub qty: Qty,
    pub taker_side: Side,
}

/// Everything an agent can observe at a step. Deliberately excludes the
/// fundamental `V`, other participants' identities and their orders.
#[derive(Debug, Clone, PartialEq)]
pub struct MarketView {
    pub step: u64,
    /// Seconds per step.
    pub dt: f64,
    /// Session end (`close_step`), the A–S horizon.
    pub close_step: u64,
    pub status: MarketStatus,
    /// Top `sim.book_depth` levels, best first.
    pub bids: Vec<BookLevel>,
    pub asks: Vec<BookLevel>,
    /// Trades executed in this step's deliveries.
    pub trades: Vec<PublicTrade>,
    /// Last trade price this session, if any.
    pub last_trade: Option<Price>,
    /// Mark price ×2 under the §6 mark policy: `best_bid + best_ask` if both
    /// sides exist, else `2·last_trade`, else `2·initial_reference`.
    pub mark_mid_x2: u64,
    /// Public fee schedule (tenth-bps).
    pub maker_fee_tenth_bps: i32,
    pub taker_fee_tenth_bps: i32,
    /// The agent's own resting orders, by id.
    pub own_orders: Vec<RestingOrder>,
    /// The agent's own inventory (lots).
    pub inventory: i64,
    /// Market maker only: false during warmup (§4.1 step 5). Actions sent
    /// while false are dropped and counted.
    pub can_quote: bool,
    /// Market maker only: flatten mode (`step >= close − flatten_window`).
    pub flatten: bool,
    /// Market maker only: the risk gate's kill switch has tripped (latched;
    /// all orders were cancelled, only reducing IOC orders pass).
    pub kill_switch: bool,
}

impl MarketView {
    pub fn best_bid(&self) -> Option<Price> {
        self.bids.first().map(|l| l.price)
    }
    pub fn best_ask(&self) -> Option<Price> {
        self.asks.first().map(|l| l.price)
    }
    /// Mark mid in ticks (may be a half tick).
    pub fn mark_mid(&self) -> f64 {
        self.mark_mid_x2 as f64 / 2.0
    }
    /// Taker fee per lot at `price`, in ticks.
    pub fn taker_fee_ticks(&self, price: Price) -> f64 {
        price as f64 * self.taker_fee_tenth_bps as f64 / 100_000.0
    }
}

/// Strategies the bench knows how to build (spec §8). `as`, `as_tox` and
/// `as_tox_logreg` arrive in M7/M9.
pub fn build_strategy(
    name: &str,
    cfg: &crate::config::BaseConfig,
) -> Result<Box<dyn Agent>, String> {
    match name {
        "naive" => Ok(Box::new(naive::NaiveMM::new(cfg))),
        "as_tox" => Ok(Box::new(avellaneda::AvellanedaStoikov::with_toxicity(
            cfg,
            crate::toxicity::ToxModel::Score,
        ))),
        "as_tox_logreg" => Ok(Box::new(avellaneda::AvellanedaStoikov::with_toxicity(
            cfg,
            crate::toxicity::ToxModel::Logreg,
        ))),
        "as_tox_v2" => Ok(Box::new(avellaneda::AvellanedaStoikov::with_toxicity_v2(
            cfg,
            crate::toxicity::ToxModel::Score,
        ))),
        "as_tox_logreg_v2" => Ok(Box::new(avellaneda::AvellanedaStoikov::with_toxicity_v2(
            cfg,
            crate::toxicity::ToxModel::Logreg,
        ))),
        "as_tox_gov" => Ok(Box::new(avellaneda::AvellanedaStoikov::with_governor(cfg))),
        "as_widen" => Ok(Box::new(avellaneda::AvellanedaStoikov::widened(cfg))),
        "as" | "as_gamma0" => match cfg.avellaneda.variant {
            crate::config::AsVariant::As if name == "as" => {
                Ok(Box::new(avellaneda::AvellanedaStoikov::new(cfg)))
            }
            crate::config::AsVariant::As => {
                Ok(Box::new(avellaneda::AvellanedaStoikov::gamma0(cfg)))
            }
            other => Err(format!("avellaneda.variant {other:?} is not implemented")),
        },
        "naive_tuned" => Ok(Box::new(naive::NaiveMM::with_half_spread(
            cfg,
            "naive_tuned",
            cfg.naive.tuned_half_spread,
        ))),
        other => Err(format!("strategy {other:?} is not implemented yet")),
    }
}
