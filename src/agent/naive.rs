//! `NaiveMM` (spec §5.1): symmetric post-only quotes at `mid ± h`, fixed size,
//! no skew. The only inventory control is the risk gate's hard cap.
//!
//! Quote rules shared with every strategy (§5.4): `bid = floor(mid − h)`,
//! `ask = ceil(mid + h)` (rounding never tightens), `ask − bid ≥
//! min_spread_ticks`, and a quote that would cross is moved one tick away from
//! the touch instead of being sent. Requote only when the price changes or the
//! size is off by more than `requote_size_threshold`; when only the size
//! dropped, use `ReduceQty` to keep queue priority.
//!
//! In flatten mode it quotes only the side that reduces inventory, sized to
//! the inventory, and cancels the other side.

use super::{Action, Agent, MarketView};
use crate::config::BaseConfig;
use crate::engine::{AccountId, Event, OrderRequest, Price, Qty, RequestId, Side};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quote {
    pub bid: Price,
    pub ask: Price,
}

/// §5.4 rounding and sanity, shared by all strategies: floor/ceil away from
/// the model, minimum spread, and no crossing (shift away from the touch).
pub fn round_quotes(
    bid: f64,
    ask: f64,
    min_spread: u64,
    best_bid: Option<Price>,
    best_ask: Option<Price>,
) -> Quote {
    let mut b = bid.floor().max(1.0) as Price;
    let mut a = ask.ceil().max(2.0) as Price;
    if a < b + min_spread {
        a = b + min_spread;
    }
    if let Some(ba) = best_ask {
        if b >= ba {
            b = ba.saturating_sub(1).max(1);
        }
    }
    if let Some(bb) = best_bid {
        if a <= bb {
            a = bb + 1;
        }
    }
    if a < b + min_spread {
        // Shifting for the touch narrowed it: widen away from the touch side.
        a = b + min_spread;
    }
    Quote { bid: b, ask: a }
}

pub struct NaiveMM {
    name: &'static str,
    half_spread: f64,
    quote_size: Qty,
    min_spread: u64,
    requote_threshold: Qty,
    next_request: RequestId,
    /// In-flight Place/Replace per side (bid = 0, ask = 1).
    pending: [Option<RequestId>; 2],
    /// Orders with a Cancel in flight.
    cancelling: Vec<crate::engine::OrderId>,
}

fn idx(side: Side) -> usize {
    match side {
        Side::Buy => 0,
        Side::Sell => 1,
    }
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
            requote_threshold: cfg.mm.requote_size_threshold,
            next_request: 0,
            pending: [None, None],
            cancelling: Vec::new(),
        }
    }

    fn track(&mut self, events: &[Event]) {
        for e in events {
            match e {
                Event::Accepted { request_id, .. } | Event::Expired { request_id, .. } => {
                    self.clear(*request_id)
                }
                Event::Rejected {
                    request_id: Some(r),
                    ..
                } => self.clear(*r),
                Event::Rejected {
                    request_id: None,
                    order_id: Some(id),
                    ..
                }
                | Event::Cancelled { order_id: id, .. } => self.cancelling.retain(|c| c != id),
                _ => {}
            }
        }
    }

    fn clear(&mut self, r: RequestId) {
        for p in &mut self.pending {
            if *p == Some(r) {
                *p = None;
            }
        }
    }

    fn request(&mut self) -> RequestId {
        self.next_request += 1;
        self.next_request
    }
}

impl Agent for NaiveMM {
    fn name(&self) -> &str {
        self.name
    }

    fn on_step(&mut self, view: &MarketView, own_events: &[Event]) -> Vec<Action> {
        self.track(own_events);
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
        // Desired (price, size) per side.
        let inv = view.inventory;
        let want: [Option<(Price, Qty)>; 2] = if view.flatten {
            [
                (inv < 0).then(|| (q.bid, self.quote_size.min(inv.unsigned_abs()))),
                (inv > 0).then(|| (q.ask, self.quote_size.min(inv.unsigned_abs()))),
            ]
        } else {
            [
                Some((q.bid, self.quote_size)),
                Some((q.ask, self.quote_size)),
            ]
        };

        let mut out = Vec::new();
        for side in [Side::Buy, Side::Sell] {
            let i = idx(side);
            let mine: Vec<_> = view
                .own_orders
                .iter()
                .filter(|o| o.side == side && !self.cancelling.contains(&o.id))
                .collect();
            // Keep at most one live order per side.
            let (keep, extra) = match want[i] {
                Some(_) => (
                    mine.first().copied(),
                    mine.iter().skip(1).copied().collect::<Vec<_>>(),
                ),
                None => (None, mine.clone()),
            };
            for o in extra {
                self.cancelling.push(o.id);
                out.push(Action::Cancel(o.id));
            }
            let Some((price, size)) = want[i] else {
                continue;
            };
            if self.pending[i].is_some() || size == 0 {
                continue;
            }
            match keep {
                None => {
                    let r = self.request();
                    self.pending[i] = Some(r);
                    out.push(Action::Place(
                        OrderRequest::limit(AccountId(0), side, price, size)
                            .post_only()
                            .req(r),
                    ));
                }
                Some(o) if o.price != price || o.qty + self.requote_threshold < size => {
                    let r = self.request();
                    self.pending[i] = Some(r);
                    out.push(Action::Replace(o.id, price, size, r));
                }
                Some(o) if o.qty > size + self.requote_threshold => {
                    out.push(Action::ReduceQty(o.id, size));
                }
                Some(_) => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_never_tightens_and_never_crosses() {
        // floor/ceil away from the model.
        assert_eq!(
            round_quotes(99.7, 100.2, 1, None, None),
            Quote { bid: 99, ask: 101 }
        );
        // Minimum spread.
        assert_eq!(
            round_quotes(100.0, 100.0, 2, None, None),
            Quote { bid: 100, ask: 102 }
        );
        // Would cross the ask: bid moves one tick below it.
        assert_eq!(
            round_quotes(101.0, 104.0, 1, Some(98), Some(101)),
            Quote { bid: 100, ask: 104 }
        );
        // Would cross the bid: ask moves one tick above it.
        assert_eq!(
            round_quotes(96.0, 99.0, 1, Some(99), Some(105)),
            Quote { bid: 96, ask: 100 }
        );
    }
}
