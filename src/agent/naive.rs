//! `NaiveMM` (spec §5.1): symmetric post-only quotes at `floor(mid − h)`,
//! `ceil(mid + h)`, fixed size, no skew. The only inventory control is the
//! risk gate's hard cap. `h` may be fractional (M6 review: grid 1.0, 1.5, …).
//! No obligation clamp: the baseline quotes exactly its model.
//!
//! Order handling (one order per side, requote thresholds, `ReduceQty`,
//! flatten mode) is the shared [`Quoter`].

use super::quoting::{round_quotes, Quoter};
use super::{Action, Agent, MarketView};
use crate::config::BaseConfig;
use crate::engine::{Event, Qty};

pub use super::quoting::Quote;

pub struct NaiveMM {
    name: &'static str,
    half_spread: f64,
    quote_size: Qty,
    min_spread: u64,
    quoter: Quoter,
}

impl NaiveMM {
    pub fn new(cfg: &BaseConfig) -> Self {
        Self::with_half_spread(cfg, "naive", cfg.naive.half_spread)
    }

    /// `naive_tuned` is the same quoter with the frozen tuned half-spread.
    pub fn with_half_spread(cfg: &BaseConfig, name: &'static str, half_spread: f64) -> Self {
        NaiveMM {
            name,
            half_spread,
            quote_size: cfg.mm.quote_size,
            min_spread: cfg.mm.min_spread_ticks,
            quoter: Quoter::new(cfg.mm.requote_size_threshold),
        }
    }
}

impl Agent for NaiveMM {
    fn name(&self) -> &str {
        self.name
    }

    fn on_step(&mut self, view: &MarketView, own_events: &[Event]) -> Vec<Action> {
        self.quoter.track(own_events);
        // After a kill switch trip the gate has cancelled everything; naive
        // has no reducing logic, so it simply stops (leftover inventory is
        // marked at close).
        if !view.can_quote || view.kill_switch {
            return Vec::new();
        }
        let mid = view.mark_mid();
        let q = round_quotes(
            mid - self.half_spread,
            mid + self.half_spread,
            self.min_spread,
            view.best_bid(),
            view.best_ask(),
        );
        let want = Quoter::want(view, q, self.quote_size);
        self.quoter.sync(view, want)
    }
}
