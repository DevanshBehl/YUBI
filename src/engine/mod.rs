//! Central limit order book (spec §3): the Atlas matching design, ported
//! without its infrastructure, with its bugs B1–B12 fixed.
//!
//! [`Engine::apply`] is a pure function of the engine state and the command:
//! no clock, no randomness, and no `HashMap` iteration on any event path.
//! Price-time FIFO; trades execute at the maker's price; a partial fill keeps
//! its queue position.

pub mod book;
pub mod types;

pub use book::{Book, Compaction, RestingOrder};
pub use types::*;

use crate::config::EngineConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineParams {
    /// Reference price before the first trade (fixes B8: there is always one).
    pub initial_reference: Price,
    /// Limit prices must be within `reference ± collar_ticks`; market orders
    /// sweep no further than that.
    pub collar_ticks: u64,
    pub compaction: Compaction,
}

impl EngineParams {
    pub fn from_config(c: &EngineConfig) -> Self {
        EngineParams {
            initial_reference: c.initial_reference,
            collar_ticks: c.collar_ticks,
            compaction: Compaction {
                min_tombstones: c.compaction_min_tombstones,
                ratio_pct: c.compaction_ratio_pct,
            },
        }
    }
}

/// How far an incoming order may take liquidity.
#[derive(Debug, Clone, Copy)]
struct Bound {
    side: Side,
    /// Worst acceptable maker price (inclusive).
    worst: Price,
}

impl Bound {
    fn accepts(&self, maker_price: Price) -> bool {
        match self.side {
            Side::Buy => maker_price <= self.worst,
            Side::Sell => maker_price >= self.worst,
        }
    }
}

/// A validated order ready to enter the book.
#[derive(Debug, Clone, Copy)]
struct Taker {
    request_id: RequestId,
    account: AccountId,
    side: Side,
    kind: OrderKind,
    price: Option<Price>,
    qty: Qty,
    tif: TimeInForce,
    post_only: bool,
    stp: StpMode,
}

#[derive(Debug, Clone)]
pub struct Engine {
    params: EngineParams,
    book: Book,
    status: MarketStatus,
    /// Last trade price, seeded from `initial_reference`.
    reference: Price,
    next_id: u64,
    last_seq: Option<Seq>,
}

impl Engine {
    pub fn new(params: EngineParams) -> Self {
        assert!(
            params.collar_ticks < params.initial_reference,
            "collar must keep prices positive (validated in config)"
        );
        Engine {
            params,
            book: Book::new(params.compaction),
            status: MarketStatus::PreOpen,
            reference: params.initial_reference,
            next_id: 1,
            last_seq: None,
        }
    }

    pub fn book(&self) -> &Book {
        &self.book
    }

    pub fn status(&self) -> MarketStatus {
        self.status
    }

    pub fn reference_price(&self) -> Price {
        self.reference
    }

    pub fn params(&self) -> &EngineParams {
        &self.params
    }

    pub fn check_invariants(&self) -> Result<(), InvariantViolation> {
        self.book.check_invariants()
    }

    /// Apply one command. `seq` must be strictly increasing across calls.
    pub fn apply(&mut self, sc: &SequencedCommand) -> Vec<Event> {
        assert!(
            self.last_seq.is_none_or(|l| sc.seq > l),
            "invariant: command seq {} not after {:?}",
            sc.seq,
            self.last_seq
        );
        self.last_seq = Some(sc.seq);
        let mut ev = Vec::new();
        match &sc.cmd {
            Command::Place(req) => self.place(sc.seq, req, &mut ev),
            Command::Cancel { account, order_id } => self.cancel(*account, *order_id, &mut ev),
            Command::ReduceQty {
                account,
                order_id,
                new_qty,
            } => self.reduce(*account, *order_id, *new_qty, &mut ev),
            Command::Replace {
                request_id,
                account,
                order_id,
                price,
                qty,
            } => self.replace(
                sc.seq,
                *request_id,
                *account,
                *order_id,
                *price,
                *qty,
                &mut ev,
            ),
            Command::SetStatus(s) => self.set_status(*s, &mut ev),
        }
        debug_assert!(!ev.is_empty(), "every command emits an event");
        ev
    }

    // ----- validation --------------------------------------------------------

    fn collar_ok(&self, price: Price) -> bool {
        price >= 1 && price.abs_diff(self.reference) <= self.params.collar_ticks
    }

    /// Validate a placement; returns the normalised order or the reason.
    fn validate(&self, req: &OrderRequest) -> Result<Taker, RejectReason> {
        use RejectReason::*;
        let mut post_only = req.post_only;
        match self.status {
            MarketStatus::PreOpen | MarketStatus::Closed => return Err(MarketNotOpen),
            MarketStatus::PostOnly => {
                // Book seeding: only resting GTC limits, all post-only.
                if req.kind == OrderKind::Market || req.tif != TimeInForce::Gtc {
                    return Err(MarketNotOpen);
                }
                post_only = true;
            }
            MarketStatus::Open => {}
        }
        if req.qty == 0 {
            return Err(QuantityNotPositive);
        }
        match (req.kind, req.price) {
            (OrderKind::Limit, None) => return Err(PriceRequired),
            (OrderKind::Market, Some(_)) => return Err(PriceNotAllowed),
            _ => {}
        }
        if post_only && (req.kind != OrderKind::Limit || req.tif != TimeInForce::Gtc) {
            return Err(PostOnlyRequiresLimit);
        }
        if let Some(p) = req.price {
            if !self.collar_ok(p) {
                return Err(OutsideCollar);
            }
            if post_only && self.book.would_cross(req.side, p) {
                return Err(PostOnlyWouldCross);
            }
        }
        Ok(Taker {
            request_id: req.request_id,
            account: req.account,
            side: req.side,
            kind: req.kind,
            price: req.price,
            qty: req.qty,
            tif: req.tif,
            post_only,
            stp: req.stp,
        })
    }

    fn bound(&self, t: &Taker) -> Bound {
        let worst = match (t.kind, t.side) {
            (OrderKind::Limit, _) => t.price.expect("validated: limit has a price"),
            (OrderKind::Market, Side::Buy) => self.reference + self.params.collar_ticks,
            (OrderKind::Market, Side::Sell) => self
                .reference
                .saturating_sub(self.params.collar_ticks)
                .max(1),
        };
        Bound {
            side: t.side,
            worst,
        }
    }

    /// Does `CancelTaker` stop `t` at its own order before any fill? Read-only.
    fn stp_blocks_first_contact(&self, t: &Taker, bound: Bound) -> bool {
        t.stp == StpMode::CancelTaker
            && self
                .book
                .iter_priority(t.side.opposite())
                .next()
                .is_some_and(|m| bound.accepts(m.price) && m.account == t.account)
    }

    /// Quantity a taker could fill, simulating STP, without mutating (FOK).
    fn dry_run_fillable(&self, t: &Taker, bound: Bound) -> Qty {
        let mut fillable: Qty = 0;
        for m in self.book.iter_priority(t.side.opposite()) {
            if fillable >= t.qty || !bound.accepts(m.price) {
                break;
            }
            if m.account == t.account {
                match t.stp {
                    StpMode::CancelMaker => continue,
                    StpMode::CancelTaker | StpMode::CancelBoth => break,
                }
            }
            fillable += m.qty.min(t.qty - fillable);
        }
        fillable
    }

    // ----- commands ----------------------------------------------------------

    fn place(&mut self, seq: Seq, req: &OrderRequest, ev: &mut Vec<Event>) {
        match self.validate(req) {
            Ok(t) => self.execute(seq, t, ev),
            Err(reason) => ev.push(Event::Rejected {
                request_id: Some(req.request_id),
                account: req.account,
                order_id: None,
                reason,
            }),
        }
    }

    /// Enter a validated order: match, then rest / expire. The id is only
    /// consumed if the order is not rejected, so ids stay dense and increasing.
    fn execute(&mut self, seq: Seq, t: Taker, ev: &mut Vec<Event>) {
        let id = OrderId(self.next_id);
        let expired = |qty, reason| Event::Expired {
            request_id: t.request_id,
            order_id: id,
            account: t.account,
            qty,
            reason,
        };

        if t.post_only {
            // validate() already rejected a crossing post-only order.
            self.next_id += 1;
            self.rest(seq, id, &t, t.qty);
            ev.push(self.accepted(id, &t, t.qty));
            return;
        }

        let bound = self.bound(&t);
        if self.stp_blocks_first_contact(&t, bound) {
            ev.push(Event::Rejected {
                request_id: Some(t.request_id),
                account: t.account,
                order_id: None,
                reason: RejectReason::SelfTradePrevented,
            });
            return;
        }
        self.next_id += 1;

        if t.tif == TimeInForce::Fok && self.dry_run_fillable(&t, bound) < t.qty {
            ev.push(expired(t.qty, ExpireReason::FokUnfillable));
            return;
        }

        let mut remaining = t.qty;
        let mut fills: u32 = 0;
        let mut stp_stop = false;
        let maker_side = t.side.opposite();
        while remaining > 0 {
            let Some(m) = self.book.front(maker_side) else {
                break;
            };
            if !bound.accepts(m.price) {
                break;
            }
            let (mid, macct, mprice, mqty) = (m.id, m.account, m.price, m.qty);
            if macct == t.account {
                match t.stp {
                    StpMode::CancelTaker => {
                        stp_stop = true;
                        break;
                    }
                    StpMode::CancelMaker | StpMode::CancelBoth => {
                        let o = self.book.remove(mid).expect("front order is live");
                        ev.push(Event::Cancelled {
                            order_id: o.id,
                            account: o.account,
                            qty: o.qty,
                            reason: CancelReason::SelfTradeMaker,
                        });
                        if t.stp == StpMode::CancelBoth {
                            stp_stop = true;
                            break;
                        }
                        continue;
                    }
                }
            }
            let q = remaining.min(mqty);
            self.book.fill_front(maker_side, mid, q);
            ev.push(Event::Fill {
                fill_id: FillId { seq, n: fills },
                maker_order_id: mid,
                maker_account: macct,
                taker_order_id: id,
                taker_account: t.account,
                taker_side: t.side,
                price: mprice,
                qty: q,
            });
            fills += 1;
            remaining -= q;
            self.reference = mprice;
        }

        if remaining == 0 {
            ev.push(self.accepted(id, &t, 0));
        } else if stp_stop {
            // Never rest after STP: the own order at the touch would cross it.
            ev.push(expired(remaining, ExpireReason::SelfTradePrevented));
        } else if t.kind == OrderKind::Limit && t.tif == TimeInForce::Gtc {
            self.rest(seq, id, &t, remaining);
            ev.push(self.accepted(id, &t, remaining));
        } else {
            ev.push(expired(remaining, ExpireReason::Unfilled));
        }
    }

    fn rest(&mut self, seq: Seq, id: OrderId, t: &Taker, qty: Qty) {
        self.book.insert(RestingOrder {
            id,
            account: t.account,
            side: t.side,
            price: t.price.expect("only limits rest"),
            qty,
            post_only: t.post_only,
            rested_at_seq: seq,
        });
    }

    fn accepted(&self, id: OrderId, t: &Taker, resting_qty: Qty) -> Event {
        Event::Accepted {
            request_id: t.request_id,
            order_id: id,
            account: t.account,
            side: t.side,
            price: t.price,
            qty: t.qty,
            resting_qty,
        }
    }

    /// The account's live order, or the reject event.
    fn owned(
        &self,
        request_id: Option<RequestId>,
        account: AccountId,
        id: OrderId,
    ) -> Result<RestingOrder, Event> {
        match self.book.order(id) {
            Some(o) if o.account == account => Ok(o.clone()),
            _ => Err(Event::Rejected {
                request_id,
                account,
                order_id: Some(id),
                reason: RejectReason::UnknownOrder,
            }),
        }
    }

    fn cancel(&mut self, account: AccountId, id: OrderId, ev: &mut Vec<Event>) {
        match self.owned(None, account, id) {
            Err(e) => ev.push(e),
            Ok(_) => {
                let o = self.book.remove(id).expect("owned order is live");
                ev.push(Event::Cancelled {
                    order_id: id,
                    account,
                    qty: o.qty,
                    reason: CancelReason::UserRequested,
                });
            }
        }
    }

    fn reduce(&mut self, account: AccountId, id: OrderId, new_qty: Qty, ev: &mut Vec<Event>) {
        let reject = |reason| Event::Rejected {
            request_id: None,
            account,
            order_id: Some(id),
            reason,
        };
        let o = match self.owned(None, account, id) {
            Err(e) => return ev.push(e),
            Ok(o) => o,
        };
        if new_qty == 0 {
            return ev.push(reject(RejectReason::QuantityNotPositive));
        }
        if new_qty >= o.qty {
            return ev.push(reject(RejectReason::QuantityNotReduced));
        }
        self.book.reduce(id, new_qty);
        ev.push(Event::Reduced {
            order_id: id,
            account,
            removed_qty: o.qty - new_qty,
            new_qty,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn replace(
        &mut self,
        seq: Seq,
        request_id: RequestId,
        account: AccountId,
        id: OrderId,
        price: Price,
        qty: Qty,
        ev: &mut Vec<Event>,
    ) {
        let o = match self.owned(Some(request_id), account, id) {
            Err(e) => return ev.push(e),
            Ok(o) => o,
        };
        let mut req = OrderRequest::limit(account, o.side, price, qty).req(request_id);
        req.post_only = o.post_only;
        // Validate everything, including STP at first contact, BEFORE touching
        // the original. The original sits on the taker's own side, so removing
        // it cannot change whether the replacement crosses.
        let t = match self.validate(&req) {
            Ok(t) => t,
            Err(reason) => {
                return ev.push(Event::Rejected {
                    request_id: Some(request_id),
                    account,
                    order_id: Some(id),
                    reason,
                })
            }
        };
        // Self-trade on Replace = CancelTaker (spec §3.4): the maker's STP mode
        // is not stored, so the replacement cannot inherit one.
        if !t.post_only && self.stp_blocks_first_contact(&t, self.bound(&t)) {
            return ev.push(Event::Rejected {
                request_id: Some(request_id),
                account,
                order_id: Some(id),
                reason: RejectReason::SelfTradePrevented,
            });
        }
        let old = self.book.remove(id).expect("owned order is live");
        ev.push(Event::Cancelled {
            order_id: id,
            account,
            qty: old.qty,
            reason: CancelReason::Replaced,
        });
        self.execute(seq, t, ev);
    }

    fn set_status(&mut self, status: MarketStatus, ev: &mut Vec<Event>) {
        if status == MarketStatus::Closed && self.status != MarketStatus::Closed {
            // Deterministic order from the ordered ladders (no HashMap walk):
            // asks then bids, each best price first, then FIFO.
            let ids: Vec<OrderId> = [Side::Sell, Side::Buy]
                .into_iter()
                .flat_map(|side| self.book.iter_priority(side).map(|o| o.id))
                .collect();
            for id in ids {
                let o = self.book.remove(id).expect("listed order is live");
                ev.push(Event::Cancelled {
                    order_id: id,
                    account: o.account,
                    qty: o.qty,
                    reason: CancelReason::SessionClosed,
                });
            }
        }
        self.status = status;
        ev.push(Event::StatusChanged { status });
    }
}
