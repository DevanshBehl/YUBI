//! Session schedule (spec §4.1 steps 4–5): market status by step, flatten
//! mode, and the market maker's warmup.

use crate::config::SimConfig;
use crate::engine::MarketStatus;

/// Market status in force during `step`.
pub fn status_at(s: &SimConfig, step: u64) -> MarketStatus {
    if step < s.post_only_step {
        MarketStatus::PreOpen
    } else if step < s.open_step {
        MarketStatus::PostOnly
    } else if step < s.close_step {
        MarketStatus::Open
    } else {
        MarketStatus::Closed
    }
}

pub fn flatten_at(s: &SimConfig, step: u64) -> bool {
    step >= s.close_step - s.flatten_window
}

/// Warmup, counted from Open: it ends at the first step where BOTH
/// `warmup_steps` have passed and `warmup_min_trades` public trades have been
/// seen since Open (whichever comes later), or at `warmup_max_steps` if the
/// trades never come (a timeout: the MM starts on priors). Once over, it
/// stays over.
#[derive(Debug, Clone)]
pub struct Warmup {
    ready_step: u64,
    timeout_step: u64,
    min_trades: u64,
    trades: u64,
    ended_at: Option<u64>,
    timed_out: bool,
}

impl Warmup {
    pub fn new(s: &SimConfig) -> Self {
        Warmup {
            ready_step: s.open_step + s.warmup_steps,
            timeout_step: s.open_step + s.warmup_max_steps,
            min_trades: s.warmup_min_trades,
            trades: 0,
            ended_at: None,
            timed_out: false,
        }
    }

    /// Record this step's public trades (only those during Open count) and
    /// return whether the MM may quote at `step`.
    pub fn observe(&mut self, step: u64, status: MarketStatus, public_trades: usize) -> bool {
        if status == MarketStatus::Open {
            self.trades += public_trades as u64;
        }
        if self.ended_at.is_none() && status == MarketStatus::Open && step >= self.ready_step {
            if self.trades >= self.min_trades {
                self.ended_at = Some(step);
            } else if step >= self.timeout_step {
                self.ended_at = Some(step);
                self.timed_out = true;
            }
        }
        self.ended_at.is_some() && status == MarketStatus::Open
    }

    pub fn ended_at(&self) -> Option<u64> {
        self.ended_at
    }

    /// Warmup ended on `warmup_max_steps` without enough public trades.
    pub fn timed_out(&self) -> bool {
        self.timed_out
    }

    pub fn trades_seen(&self) -> u64 {
        self.trades
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sim() -> SimConfig {
        SimConfig {
            dt: 0.1,
            post_only_step: 10,
            open_step: 310,
            close_step: 3310,
            warmup_steps: 300,
            warmup_min_trades: 30,
            warmup_max_steps: 600,
            flatten_window: 100,
            book_depth: 5,
            check_invariants: true,
            mm_latency: 2,
            markout_horizons: vec![1],
        }
    }

    #[test]
    fn phases() {
        let s = sim();
        assert_eq!(status_at(&s, 9), MarketStatus::PreOpen);
        assert_eq!(status_at(&s, 10), MarketStatus::PostOnly);
        assert_eq!(status_at(&s, 309), MarketStatus::PostOnly);
        assert_eq!(status_at(&s, 310), MarketStatus::Open);
        assert_eq!(status_at(&s, 3309), MarketStatus::Open);
        assert_eq!(status_at(&s, 3310), MarketStatus::Closed);
        assert!(!flatten_at(&s, 3209) && flatten_at(&s, 3210));
    }

    #[test]
    fn warmup_ends_at_the_later_of_steps_and_trades() {
        let s = sim();
        // Trades arrive early: the step count binds.
        let mut w = Warmup::new(&s);
        assert!(!w.observe(310, MarketStatus::Open, 100));
        assert!(!w.observe(609, MarketStatus::Open, 0));
        assert!(w.observe(610, MarketStatus::Open, 0));
        assert_eq!(w.ended_at(), Some(610));
        // Trades arrive late: the trade count binds.
        let mut w = Warmup::new(&s);
        for t in 310..700 {
            w.observe(t, MarketStatus::Open, 0);
        }
        assert!(!w.observe(700, MarketStatus::Open, 29));
        assert!(w.observe(701, MarketStatus::Open, 1));
        assert!(!w.timed_out());
        // Trades never come: timeout at open + warmup_max_steps.
        let mut w = Warmup::new(&s);
        for t in 310..909 {
            assert!(!w.observe(t, MarketStatus::Open, 0));
        }
        assert!(w.observe(910, MarketStatus::Open, 0));
        assert!(w.timed_out());
        // PostOnly trades (impossible anyway) never count.
        let mut w = Warmup::new(&s);
        w.observe(100, MarketStatus::PostOnly, 1000);
        assert_eq!(w.trades_seen(), 0);
    }
}
