//! Pre-trade risk gate (spec §7), applied by the simulator to every market
//! maker action at delivery, before the engine.
//!
//! M4 implements only what `NaiveMM` relies on (§5.1: "it respects only the
//! hard inventory cap, which comes from the risk gate"):
//! * **worst-case inventory**: a buy needs `inventory + open_buy + qty ≤
//!   max_inv`, a sell needs `inventory − open_sell − qty ≥ −max_inv`, so the cap
//!   holds even if every open order fills. A `Replace` excludes the order it
//!   replaces;
//! * `1 ≤ qty ≤ max_order_qty`.
//!
//! Distance from mid, message rate, the kill switch and `risk_props.rs` come
//! in M6.

use crate::agent::Action;
use crate::config::RiskConfig;
use crate::engine::{RejectReason, RestingOrder, Side};

#[derive(Debug, Clone)]
pub struct RiskGate {
    max_inv: i64,
    max_order_qty: u64,
}

impl RiskGate {
    pub fn new(c: &RiskConfig) -> Self {
        RiskGate {
            max_inv: c.max_inv,
            max_order_qty: c.max_order_qty,
        }
    }

    /// `Ok` to forward the action to the engine, or the reject reason.
    /// `own` are the agent's resting orders at delivery time: everything it
    /// sent earlier has been delivered by then, so this is the true exposure.
    pub fn check(
        &self,
        action: &Action,
        inventory: i64,
        own: &[RestingOrder],
    ) -> Result<(), RejectReason> {
        let (side, qty, replaced) = match action {
            Action::Place(r) => (r.side, r.qty, None),
            Action::Replace(id, _, qty, _) => match own.iter().find(|o| o.id == *id) {
                Some(o) => (o.side, *qty, Some(*id)),
                // Unknown order: let the engine reject it.
                None => return Ok(()),
            },
            Action::Cancel(_) | Action::ReduceQty(..) => return Ok(()),
        };
        if qty == 0 || qty > self.max_order_qty {
            return Err(RejectReason::RiskOrderQty);
        }
        let open = |s: Side| -> i64 {
            own.iter()
                .filter(|o| o.side == s && Some(o.id) != replaced)
                .map(|o| o.qty as i64)
                .sum()
        };
        let ok = match side {
            Side::Buy => inventory + open(Side::Buy) + qty as i64 <= self.max_inv,
            Side::Sell => inventory - open(Side::Sell) - qty as i64 >= -self.max_inv,
        };
        if ok {
            Ok(())
        } else {
            Err(RejectReason::RiskInventoryCap)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{AccountId, OrderId, OrderRequest};

    fn gate() -> RiskGate {
        RiskGate {
            max_inv: 10,
            max_order_qty: 5,
        }
    }
    fn resting(id: u64, side: Side, qty: u64) -> RestingOrder {
        RestingOrder {
            id: OrderId(id),
            account: AccountId(1),
            side,
            price: 100,
            qty,
            post_only: true,
            rested_at_seq: id,
        }
    }

    #[test]
    fn worst_case_inventory_counts_open_orders() {
        let g = gate();
        let buy = |q| Action::Place(OrderRequest::limit(AccountId(1), Side::Buy, 100, q));
        let own = [resting(1, Side::Buy, 4)];
        assert_eq!(g.check(&buy(4), 2, &own), Ok(())); // 2 + 4 + 4 = 10
        assert_eq!(
            g.check(&buy(5), 2, &own),
            Err(RejectReason::RiskInventoryCap)
        );
        // A replace frees the replaced order's quantity.
        assert_eq!(
            g.check(&Action::Replace(OrderId(1), 99, 5, 7), 5, &own),
            Ok(())
        );
        assert_eq!(
            g.check(&Action::Replace(OrderId(1), 99, 5, 7), 6, &own),
            Err(RejectReason::RiskInventoryCap)
        );
        // Sells are bounded below, independently of open buys.
        let sell = Action::Place(OrderRequest::limit(AccountId(1), Side::Sell, 101, 5));
        assert_eq!(g.check(&sell, -5, &own), Ok(()));
        assert_eq!(
            g.check(&sell, -6, &own),
            Err(RejectReason::RiskInventoryCap)
        );
        // Quantity bounds; cancels always pass.
        assert_eq!(g.check(&buy(6), 0, &[]), Err(RejectReason::RiskOrderQty));
        assert_eq!(g.check(&Action::Cancel(OrderId(1)), 50, &own), Ok(()));
    }
}
