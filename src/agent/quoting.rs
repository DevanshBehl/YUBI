//! Quote construction and order management shared by every MM strategy
//! (spec §5.4).
//!
//! * [`round_quotes`]: `bid = floor(model_bid)`, `ask = ceil(model_ask)`, so
//!   rounding never quotes tighter than the model; `ask − bid ≥ min_spread`;
//!   a quote that would cross the touch is moved one tick away from it.
//! * [`clamp_to_obligation`]: the optional §7.1 compliance clamp. If the
//!   rounded spread exceeds `max_spread`, the quote becomes the
//!   `max_spread`-tick integer window whose centre is nearest the model's
//!   centre (`r` for A–S), and after any touch shift the other side is pulled
//!   in so the width never exceeds `max_spread`.
//! * [`Quoter`]: keeps at most one live order per side, and requotes only when
//!   the price changes or the size is off by more than the threshold, using
//!   `ReduceQty` when only the size dropped (queue priority). It tracks
//!   in-flight requests across latency.

use super::{Action, MarketView};
use crate::engine::{AccountId, Event, OrderId, OrderRequest, Price, Qty, RequestId, Side};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quote {
    pub bid: Price,
    pub ask: Price,
}

impl Quote {
    pub fn spread(&self) -> u64 {
        self.ask - self.bid
    }
}

/// §5.4 rounding and sanity: floor/ceil away from the model, minimum spread,
/// and no crossing (shift away from the touch).
pub fn round_quotes(
    bid: f64,
    ask: f64,
    min_spread: u64,
    best_bid: Option<Price>,
    best_ask: Option<Price>,
) -> Quote {
    let b = bid.floor().max(1.0) as Price;
    let a = ask.ceil().max(2.0) as Price;
    let a = a.max(b + min_spread);
    shift_from_touch(Quote { bid: b, ask: a }, min_spread, best_bid, best_ask).0
}

/// Move a crossing side one tick away from the touch. Returns the quote and
/// which side moved (bid, ask).
fn shift_from_touch(
    mut q: Quote,
    min_spread: u64,
    best_bid: Option<Price>,
    best_ask: Option<Price>,
) -> (Quote, bool, bool) {
    let (mut moved_b, mut moved_a) = (false, false);
    if let Some(ba) = best_ask {
        if q.bid >= ba {
            q.bid = ba.saturating_sub(1).max(1);
            moved_b = true;
        }
    }
    if let Some(bb) = best_bid {
        if q.ask <= bb {
            q.ask = bb + 1;
            moved_a = true;
        }
    }
    if q.ask < q.bid + min_spread {
        // Shifting for the touch narrowed it: widen away from the touch side.
        q.ask = q.bid + min_spread;
    }
    (q, moved_b, moved_a)
}

/// The §7.1 compliance clamp (M6 review): a quote no wider than
/// `max_spread` ticks, centred as near as possible on `centre`. Returns the
/// quote and whether the clamp bound. `model` is the unclamped model quote
/// `(bid, ask)` in fractional ticks.
pub fn clamp_to_obligation(
    model: (f64, f64),
    centre: f64,
    min_spread: u64,
    max_spread: u64,
    best_bid: Option<Price>,
    best_ask: Option<Price>,
) -> (Quote, bool) {
    debug_assert!(max_spread >= min_spread);
    let unclamped = round_quotes(model.0, model.1, min_spread, None, None);
    let (q, bound) = if unclamped.spread() <= max_spread {
        (unclamped, false)
    } else {
        // Integer window of width max_spread whose centre is nearest `centre`.
        let lo = (centre - max_spread as f64 / 2.0).round().max(1.0) as Price;
        (
            Quote {
                bid: lo,
                ask: lo + max_spread,
            },
            true,
        )
    };
    let (mut q, moved_b, moved_a) = shift_from_touch(q, min_spread, best_bid, best_ask);
    // A touch shift can widen the quote: pull the other side in.
    if q.spread() > max_spread {
        if moved_a && !moved_b {
            q.bid = q.ask - max_spread;
        } else {
            q.ask = q.bid + max_spread;
        }
    }
    (q, bound)
}

fn idx(side: Side) -> usize {
    match side {
        Side::Buy => 0,
        Side::Sell => 1,
    }
}

/// One live order per side, requoted only when needed (§5.4).
#[derive(Debug, Default)]
pub struct Quoter {
    requote_threshold: Qty,
    next_request: RequestId,
    /// In-flight Place/Replace per side (bid = 0, ask = 1).
    pending: [Option<RequestId>; 2],
    /// Orders with a Cancel in flight.
    cancelling: Vec<OrderId>,
}

impl Quoter {
    pub fn new(requote_threshold: Qty) -> Self {
        Quoter {
            requote_threshold,
            ..Default::default()
        }
    }

    /// Update in-flight state from this step's own events.
    pub fn track(&mut self, events: &[Event]) {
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

    /// Desired `(price, size)` per side for a quote, honouring flatten mode
    /// (only the reducing side, sized to the inventory).
    pub fn want(view: &MarketView, q: Quote, size: Qty) -> [Option<(Price, Qty)>; 2] {
        Self::want_sized(view, q, [size, size])
    }

    /// [`Quoter::want`] with a size per side `[bid, ask]` (toxicity layer).
    pub fn want_sized(view: &MarketView, q: Quote, size: [Qty; 2]) -> [Option<(Price, Qty)>; 2] {
        let inv = view.inventory;
        if view.flatten {
            [
                (inv < 0).then(|| (q.bid, size[0].min(inv.unsigned_abs()))),
                (inv > 0).then(|| (q.ask, size[1].min(inv.unsigned_abs()))),
            ]
        } else {
            [Some((q.bid, size[0])), Some((q.ask, size[1]))]
        }
    }

    /// Actions that bring the MM's live orders to `want`.
    pub fn sync(&mut self, view: &MarketView, want: [Option<(Price, Qty)>; 2]) -> Vec<Action> {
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
        assert_eq!(
            round_quotes(99.7, 100.2, 1, None, None),
            Quote { bid: 99, ask: 101 }
        );
        assert_eq!(
            round_quotes(100.0, 100.0, 2, None, None),
            Quote { bid: 100, ask: 102 }
        );
        assert_eq!(
            round_quotes(101.0, 104.0, 1, Some(98), Some(101)),
            Quote { bid: 100, ask: 104 }
        );
        assert_eq!(
            round_quotes(96.0, 99.0, 1, Some(99), Some(105)),
            Quote { bid: 96, ask: 100 }
        );
    }

    #[test]
    fn clamp_centres_on_the_model_and_survives_touch_shifts() {
        // Model 90..110 around r = 100.3: clamped to a 6-tick window at 97..103.
        let (q, bound) = clamp_to_obligation((90.3, 110.3), 100.3, 1, 6, None, None);
        assert!(bound);
        assert_eq!(q, Quote { bid: 97, ask: 103 });
        // Unclamped when narrow enough.
        let (q, bound) = clamp_to_obligation((98.2, 101.9), 100.0, 1, 6, None, None);
        assert!(!bound);
        assert_eq!(q, Quote { bid: 98, ask: 102 });
        // r far below the market: the ask would cross the bid at 99, moves to
        // 100, and the bid is pulled in so the width stays 6.
        let (q, _) = clamp_to_obligation((80.0, 100.0), 90.0, 1, 6, Some(99), Some(101));
        assert_eq!(q, Quote { bid: 94, ask: 100 });
    }
}
