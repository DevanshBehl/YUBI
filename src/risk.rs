//! Pre-trade risk gate (spec §7), applied by the simulator to every market
//! maker action at delivery, before the engine. It is the MM's own risk
//! system, so it sees only what the MM may see: its orders and inventory, the
//! mark mid and MTM@mark, never the fundamental.
//!
//! Checks on `Place` / `Replace`, in this order (the first failure is the
//! reject reason):
//! 1. **message rate**: at most `max_msgs_per_step` messages delivered per
//!    step, in every state (also for unknown order ids and after a kill).
//!    Every message counts, but a `Cancel` or `ReduceQty` is never rejected:
//!    refusing to pull a quote would add risk, not remove it;
//! 2. **kill switch**: once tripped, only an IOC (or market) order that
//!    reduces `|inventory|` without flipping it passes; a `Replace` never does;
//! 3. `1 ≤ qty ≤ max_order_qty`;
//! 4. a limit price within `max_quote_distance` ticks of the mark mid;
//! 5. **flatten mode**: only orders that reduce worst-case `|inventory|`
//!    (open orders on that side included) without flipping its sign;
//! 6. **worst-case inventory**: a buy needs `inventory + open_buy + qty ≤
//!    max_inv`, a sell needs `inventory − open_sell − qty ≥ −max_inv`, so the
//!    cap holds even if every open order fills. A `Replace` excludes the order
//!    it replaces;
//! 7. **no self-cross**: an order that can rest (GTC limit) must not cross the
//!    MM's own resting orders on the other side (`own_bid < own_ask`).
//!
//! The kill switch ([`RiskGate::observe`]) trips when MTM@mark drawdown from
//! its peak exceeds `max_drawdown`, or the strategy's toxicity score stays
//! above `tox_halt_threshold` for `tox_halt_steps` consecutive steps. On trip
//! the simulator cancels every MM order at once. It stays latched until
//! session end.

use crate::agent::Action;
use crate::config::RiskConfig;
use crate::engine::{OrderId, OrderKind, Price, RejectReason, RestingOrder, Side, TimeInForce};

/// What the gate knows when an MM action is delivered.
#[derive(Debug, Clone, Copy)]
pub struct GateCtx<'a> {
    pub step: u64,
    pub inventory: i64,
    /// The MM's resting orders at delivery time. Everything it sent earlier
    /// has been delivered by then, so this is the true exposure.
    pub own: &'a [RestingOrder],
    /// Mark mid ×2 (§6 mark policy).
    pub mark_mid_x2: u64,
    pub flatten: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillReason {
    Drawdown,
    Toxicity,
}

impl KillReason {
    pub fn as_str(self) -> &'static str {
        match self {
            KillReason::Drawdown => "drawdown",
            KillReason::Toxicity => "toxicity",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RiskGate {
    max_inv: i64,
    max_order_qty: u64,
    max_quote_distance: u64,
    max_msgs_per_step: u32,
    max_drawdown: f64,
    tox_halt_threshold: f64,
    tox_halt_steps: u32,
    msg_step: u64,
    msgs: u32,
    peak: f64,
    tox_run: u32,
    killed: Option<(u64, KillReason)>,
}

/// Normalised view of a risk-adding action.
struct Order {
    side: Side,
    qty: u64,
    price: Option<Price>,
    can_rest: bool,
    replaced: Option<OrderId>,
}

impl RiskGate {
    pub fn new(c: &RiskConfig) -> Self {
        RiskGate {
            max_inv: c.max_inv,
            max_order_qty: c.max_order_qty,
            max_quote_distance: c.max_quote_distance,
            max_msgs_per_step: c.max_msgs_per_step,
            max_drawdown: c.max_drawdown as f64,
            tox_halt_threshold: c.tox_halt_threshold,
            tox_halt_steps: c.tox_halt_steps,
            msg_step: u64::MAX,
            msgs: 0,
            peak: f64::NEG_INFINITY,
            tox_run: 0,
            killed: None,
        }
    }

    pub fn max_inv(&self) -> i64 {
        self.max_inv
    }

    /// `(step, reason)` once the kill switch has tripped.
    pub fn killed(&self) -> Option<(u64, KillReason)> {
        self.killed
    }

    /// Update the kill switch once per step, after deliveries. Returns the
    /// reason if it trips now (the caller then cancels every MM order).
    pub fn observe(
        &mut self,
        step: u64,
        mtm_mark: f64,
        toxicity: Option<f64>,
    ) -> Option<KillReason> {
        if self.killed.is_some() {
            return None;
        }
        self.peak = self.peak.max(mtm_mark);
        self.tox_run = match toxicity {
            Some(x) if x > self.tox_halt_threshold => self.tox_run + 1,
            _ => 0,
        };
        let reason = if self.peak - mtm_mark > self.max_drawdown {
            Some(KillReason::Drawdown)
        } else if self.tox_halt_steps > 0 && self.tox_run >= self.tox_halt_steps {
            Some(KillReason::Toxicity)
        } else {
            None
        };
        if let Some(r) = reason {
            self.killed = Some((step, r));
        }
        reason
    }

    /// `Ok` to forward `action` to the engine, or the reject reason.
    pub fn check(&mut self, action: &Action, ctx: &GateCtx) -> Result<(), RejectReason> {
        if self.msg_step != ctx.step {
            self.msg_step = ctx.step;
            self.msgs = 0;
        }
        self.msgs += 1;
        if matches!(action, Action::Cancel(_) | Action::ReduceQty(..)) {
            return Ok(());
        }
        // Every Place/Replace, even one naming an unknown order, is subject
        // to the kill switch and the message rate (also after a kill).
        if self.killed.is_some() && matches!(action, Action::Replace(..)) {
            return Err(RejectReason::RiskKillSwitch);
        }
        if self.msgs > self.max_msgs_per_step {
            return Err(RejectReason::RiskMsgRate);
        }
        let o = match action {
            Action::Cancel(_) | Action::ReduceQty(..) => unreachable!("handled above"),
            Action::Place(r) => Order {
                side: r.side,
                qty: r.qty,
                price: r.price,
                can_rest: r.kind == OrderKind::Limit && r.tif == TimeInForce::Gtc,
                replaced: None,
            },
            Action::Replace(id, price, qty, _) => match ctx.own.iter().find(|o| o.id == *id) {
                Some(o) => Order {
                    side: o.side,
                    qty: *qty,
                    price: Some(*price),
                    can_rest: true,
                    replaced: Some(*id),
                },
                // Unknown order: nothing to add risk to; the engine rejects it.
                None => return Ok(()),
            },
        };
        let inv = ctx.inventory;

        // 1. Kill switch: reducing IOC/market only.
        if self.killed.is_some() {
            let reduces = match o.side {
                Side::Buy => inv < 0 && o.qty as i64 <= -inv,
                Side::Sell => inv > 0 && o.qty as i64 <= inv,
            };
            // A reducing IOC still goes through every check below (size,
            // distance, ...); it cannot breach the cap or rest.
            if o.can_rest || o.replaced.is_some() || !reduces {
                return Err(RejectReason::RiskKillSwitch);
            }
        }
        // 2. Message rate: checked above, before the unknown-order exit.
        // 3. Quantity.
        if o.qty == 0 || o.qty > self.max_order_qty {
            return Err(RejectReason::RiskOrderQty);
        }
        // 4. Distance from the mark mid (|2p − 2mid| ≤ 2·distance, exact).
        if let Some(p) = o.price {
            if (2 * p).abs_diff(ctx.mark_mid_x2) > 2 * self.max_quote_distance {
                return Err(RejectReason::RiskQuoteDistance);
            }
        }
        let open = |s: Side| -> i64 {
            ctx.own
                .iter()
                .filter(|r| r.side == s && Some(r.id) != o.replaced)
                .map(|r| r.qty as i64)
                .sum()
        };
        let q = o.qty as i64;
        // 5. Flatten: worst case must stay on the same side of zero.
        if ctx.flatten {
            let ok = match o.side {
                Side::Buy => inv < 0 && inv + open(Side::Buy) + q <= 0,
                Side::Sell => inv > 0 && inv - open(Side::Sell) - q >= 0,
            };
            if !ok {
                return Err(RejectReason::RiskFlattenOnly);
            }
        }
        // 6. Worst-case inventory.
        let ok = match o.side {
            Side::Buy => inv + open(Side::Buy) + q <= self.max_inv,
            Side::Sell => inv - open(Side::Sell) - q >= -self.max_inv,
        };
        if !ok {
            return Err(RejectReason::RiskInventoryCap);
        }
        // 7. Own book never crossed.
        if let (true, Some(p)) = (o.can_rest, o.price) {
            let crosses = match o.side {
                Side::Buy => ctx
                    .own
                    .iter()
                    .any(|r| r.side == Side::Sell && Some(r.id) != o.replaced && r.price <= p),
                Side::Sell => ctx
                    .own
                    .iter()
                    .any(|r| r.side == Side::Buy && Some(r.id) != o.replaced && r.price >= p),
            };
            if crosses {
                return Err(RejectReason::RiskSelfCross);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{AccountId, OrderRequest};

    fn cfg() -> RiskConfig {
        RiskConfig {
            max_inv: 10,
            max_order_qty: 5,
            max_quote_distance: 20,
            max_msgs_per_step: 3,
            max_drawdown: 100,
            tox_halt_threshold: 0.9,
            tox_halt_steps: 3,
        }
    }
    fn resting(id: u64, side: Side, price: Price, qty: u64) -> RestingOrder {
        RestingOrder {
            id: OrderId(id),
            account: AccountId(1),
            side,
            price,
            qty,
            post_only: true,
            rested_at_seq: id,
        }
    }
    fn ctx(step: u64, inventory: i64, own: &[RestingOrder]) -> GateCtx<'_> {
        GateCtx {
            step,
            inventory,
            own,
            mark_mid_x2: 200,
            flatten: false,
        }
    }
    fn limit(side: Side, price: Price, q: u64) -> Action {
        Action::Place(OrderRequest::limit(AccountId(1), side, price, q))
    }

    #[test]
    fn worst_case_inventory_counts_open_orders() {
        let mut g = RiskGate::new(&cfg());
        let own = [resting(1, Side::Buy, 99, 4)];
        let buy = |q| limit(Side::Buy, 99, q);
        assert_eq!(g.check(&buy(4), &ctx(0, 2, &own)), Ok(())); // 2 + 4 + 4 = 10
        assert_eq!(
            g.check(&buy(5), &ctx(1, 2, &own)),
            Err(RejectReason::RiskInventoryCap)
        );
        // A replace frees the replaced order's quantity.
        let rep = Action::Replace(OrderId(1), 98, 5, 7);
        assert_eq!(g.check(&rep, &ctx(2, 5, &own)), Ok(()));
        assert_eq!(
            g.check(&rep, &ctx(3, 6, &own)),
            Err(RejectReason::RiskInventoryCap)
        );
        let sell = limit(Side::Sell, 101, 5);
        assert_eq!(g.check(&sell, &ctx(4, -5, &own)), Ok(()));
        assert_eq!(
            g.check(&sell, &ctx(5, -6, &own)),
            Err(RejectReason::RiskInventoryCap)
        );
        assert_eq!(
            g.check(&buy(6), &ctx(6, 0, &[])),
            Err(RejectReason::RiskOrderQty)
        );
        assert_eq!(
            g.check(&buy(0), &ctx(7, 0, &[])),
            Err(RejectReason::RiskOrderQty)
        );
    }

    #[test]
    fn unknown_replace_still_counts_against_the_rate() {
        let mut g = RiskGate::new(&cfg());
        let rep = Action::Replace(OrderId(77), 100, 1, 0);
        for _ in 0..3 {
            assert_eq!(g.check(&rep, &ctx(0, 0, &[])), Ok(()));
        }
        assert_eq!(
            g.check(&rep, &ctx(0, 0, &[])),
            Err(RejectReason::RiskMsgRate)
        );
    }

    #[test]
    fn distance_rate_cross_and_flatten() {
        let mut g = RiskGate::new(&cfg());
        // Mid 100, distance 20.
        assert_eq!(g.check(&limit(Side::Buy, 80, 1), &ctx(0, 0, &[])), Ok(()));
        assert_eq!(
            g.check(&limit(Side::Buy, 79, 1), &ctx(1, 0, &[])),
            Err(RejectReason::RiskQuoteDistance)
        );
        // Rate: 3 per step; cancels count but always pass.
        for _ in 0..3 {
            assert_eq!(
                g.check(&Action::Cancel(OrderId(9)), &ctx(2, 0, &[])),
                Ok(())
            );
        }
        assert_eq!(
            g.check(&limit(Side::Buy, 99, 1), &ctx(2, 0, &[])),
            Err(RejectReason::RiskMsgRate)
        );
        assert_eq!(
            g.check(&Action::Cancel(OrderId(9)), &ctx(2, 0, &[])),
            Ok(())
        );
        assert_eq!(g.check(&limit(Side::Buy, 99, 1), &ctx(3, 0, &[])), Ok(()));
        // Self-cross: a resting buy at or above an own ask.
        let own = [resting(1, Side::Sell, 101, 1)];
        assert_eq!(
            g.check(&limit(Side::Buy, 101, 1), &ctx(4, 0, &own)),
            Err(RejectReason::RiskSelfCross)
        );
        assert_eq!(g.check(&limit(Side::Buy, 100, 1), &ctx(5, 0, &own)), Ok(()));
        // ... but an IOC may (it cannot rest; the engine's STP handles it).
        let ioc = Action::Place(
            OrderRequest::limit(AccountId(1), Side::Buy, 101, 1).tif(TimeInForce::Ioc),
        );
        assert_eq!(g.check(&ioc, &ctx(6, 0, &own)), Ok(()));
        // Flatten: long 3 with a resting sell of 2 -> may sell 1 more, never buy.
        let own = [resting(2, Side::Sell, 101, 2)];
        let mut c = ctx(7, 3, &own);
        c.flatten = true;
        assert_eq!(g.check(&limit(Side::Sell, 101, 1), &c), Ok(()));
        c.step = 8;
        assert_eq!(
            g.check(&limit(Side::Sell, 101, 2), &c),
            Err(RejectReason::RiskFlattenOnly)
        );
        c.step = 9;
        assert_eq!(
            g.check(&limit(Side::Buy, 99, 1), &c),
            Err(RejectReason::RiskFlattenOnly)
        );
    }

    #[test]
    fn kill_switch_trips_latches_and_allows_only_reducing_ioc() {
        let mut g = RiskGate::new(&cfg());
        assert_eq!(g.observe(0, 50.0, None), None);
        assert_eq!(g.observe(1, 0.0, None), None); // drawdown 50
        assert_eq!(g.observe(2, -51.0, None), Some(KillReason::Drawdown)); // 101 > 100
        assert_eq!(g.observe(3, 1000.0, None), None, "latched: reported once");
        assert_eq!(g.killed(), Some((2, KillReason::Drawdown)));
        let ioc = |side, q| {
            Action::Place(OrderRequest::limit(AccountId(1), side, 100, q).tif(TimeInForce::Ioc))
        };
        let c = ctx(4, 3, &[]);
        assert_eq!(g.clone().check(&ioc(Side::Sell, 3), &c), Ok(()));
        assert_eq!(
            g.clone().check(&ioc(Side::Sell, 4), &c),
            Err(RejectReason::RiskKillSwitch)
        );
        assert_eq!(
            g.clone().check(&ioc(Side::Buy, 1), &c),
            Err(RejectReason::RiskKillSwitch)
        );
        assert_eq!(
            g.clone().check(&limit(Side::Sell, 100, 1), &c),
            Err(RejectReason::RiskKillSwitch)
        );
        // A reducing IOC still faces the other checks (found by risk_props).
        assert_eq!(
            g.clone().check(&ioc(Side::Sell, 0), &c),
            Err(RejectReason::RiskOrderQty)
        );
        // Toxicity: 3 consecutive steps above 0.9.
        let mut g = RiskGate::new(&cfg());
        assert_eq!(g.observe(0, 0.0, Some(0.95)), None);
        assert_eq!(g.observe(1, 0.0, Some(0.95)), None);
        assert_eq!(g.observe(2, 0.0, Some(0.5)), None, "run resets");
        assert_eq!(g.observe(3, 0.0, Some(0.95)), None);
        assert_eq!(g.observe(4, 0.0, Some(0.95)), None);
        assert_eq!(g.observe(5, 0.0, Some(0.95)), Some(KillReason::Toxicity));
    }
}
