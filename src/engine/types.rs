//! Engine value types (spec §3). Integer fixed-point only: a price is a `u64`
//! number of ticks and a quantity a `u64` number of lots, so tick and lot
//! violations cannot be expressed.

use std::fmt;

/// Price in ticks.
pub type Price = u64;
/// Quantity in lots.
pub type Qty = u64;
/// Command sequence number, assigned by the caller, strictly increasing.
pub type Seq = u64;
/// Client-assigned id of a `Place`/`Replace` request, echoed on its
/// disposition so the client can match an outcome to the request even when no
/// order id was issued (`Rejected`). The engine does not interpret it.
pub type RequestId = u64;

/// Engine-assigned order id: strictly increasing and never reused (fixes
/// Atlas B1/B2, where client ids could be reused and match stale tombstones).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OrderId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AccountId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn opposite(self) -> Side {
        match self {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderKind {
    Limit,
    /// Never rests; sweeps at most to `reference ± collar_ticks`.
    Market,
}

/// Time in force. Resting orders are always `Gtc`. For a market order `Gtc`
/// and `Ioc` both mean immediate-or-cancel; `Fok` means fill-or-kill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeInForce {
    Gtc,
    Ioc,
    /// All-or-nothing, checked with a read-only dry run before any mutation.
    Fok,
}

/// Self-trade prevention. Account-based; **the taker's mode decides**. The
/// maker's mode is not stored on the resting order (Atlas B9 stored it but
/// never read it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StpMode {
    /// Stop matching; the taker's remainder expires (or the order is rejected
    /// if it reached its own order before any fill).
    #[default]
    CancelTaker,
    /// Cancel the own resting order and keep matching.
    CancelMaker,
    /// Cancel the own resting order and stop matching.
    CancelBoth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketStatus {
    /// No placements.
    PreOpen,
    /// Book seeding: only GTC limits, all treated as post-only; no trades.
    PostOnly,
    Open,
    /// No placements; entering `Closed` cancels every resting order.
    Closed,
}

/// A new order. Fields are deliberately loose (`price: Option`) so invalid
/// combinations are representable and get a [`RejectReason`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderRequest {
    pub request_id: RequestId,
    pub account: AccountId,
    pub side: Side,
    pub kind: OrderKind,
    pub price: Option<Price>,
    pub qty: Qty,
    pub tif: TimeInForce,
    pub post_only: bool,
    pub stp: StpMode,
}

impl OrderRequest {
    /// GTC limit, not post-only, `CancelTaker`, `request_id` 0 (see [`Self::req`]).
    pub fn limit(account: AccountId, side: Side, price: Price, qty: Qty) -> Self {
        OrderRequest {
            request_id: 0,
            account,
            side,
            kind: OrderKind::Limit,
            price: Some(price),
            qty,
            tif: TimeInForce::Gtc,
            post_only: false,
            stp: StpMode::CancelTaker,
        }
    }

    /// Immediate-or-cancel market order, `CancelTaker`.
    pub fn market(account: AccountId, side: Side, qty: Qty) -> Self {
        OrderRequest {
            request_id: 0,
            account,
            side,
            kind: OrderKind::Market,
            price: None,
            qty,
            tif: TimeInForce::Ioc,
            post_only: false,
            stp: StpMode::CancelTaker,
        }
    }

    pub fn req(mut self, request_id: RequestId) -> Self {
        self.request_id = request_id;
        self
    }

    pub fn post_only(mut self) -> Self {
        self.post_only = true;
        self
    }

    pub fn tif(mut self, tif: TimeInForce) -> Self {
        self.tif = tif;
        self
    }

    pub fn stp(mut self, stp: StpMode) -> Self {
        self.stp = stp;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Place(OrderRequest),
    Cancel {
        account: AccountId,
        order_id: OrderId,
    },
    /// Decrease quantity in place, keeping queue priority (fixes B7). To
    /// remove an order entirely use `Cancel`; `new_qty == 0` is rejected.
    ReduceQty {
        account: AccountId,
        order_id: OrderId,
        new_qty: Qty,
    },
    /// Cancel + new at `price`/`qty`, keeping side, TIF (always GTC for a
    /// resting order) and post-only. The new order is validated **before** the
    /// original is cancelled; an invalid replacement leaves it untouched
    /// (fixes B7). A replacement that takes liquidity uses `StpMode::CancelTaker`.
    Replace {
        request_id: RequestId,
        account: AccountId,
        order_id: OrderId,
        price: Price,
        qty: Qty,
    },
    SetStatus(MarketStatus),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequencedCommand {
    pub seq: Seq,
    pub cmd: Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RejectReason {
    MarketNotOpen,
    QuantityNotPositive,
    PriceRequired,
    PriceNotAllowed,
    /// Post-only needs a GTC limit order.
    PostOnlyRequiresLimit,
    PostOnlyWouldCross,
    /// `CancelTaker` met the account's own order before any fill.
    SelfTradePrevented,
    /// Unknown id, or an id owned by another account (not distinguished, so
    /// nobody can probe other accounts' orders).
    UnknownOrder,
    OutsideCollar,
    /// Kept from Atlas for the API; unreachable here because the reference
    /// price is seeded from `engine.initial_reference` (fixes B8).
    NoReferencePrice,
    /// `ReduceQty` must lower the quantity.
    QuantityNotReduced,
    /// Emitted by the simulator's pre-trade risk gate (spec §7), never by the
    /// engine: the order would breach the worst-case inventory cap.
    RiskInventoryCap,
    /// Risk gate: quantity outside `1..=max_order_qty`.
    RiskOrderQty,
    /// Risk gate: limit price more than `max_quote_distance` from the mark mid.
    RiskQuoteDistance,
    /// Risk gate: more than `max_msgs_per_step` messages this step.
    RiskMsgRate,
    /// Risk gate: kill switch tripped; only reducing IOC orders pass.
    RiskKillSwitch,
    /// Risk gate: flatten mode; only inventory-reducing orders pass.
    RiskFlattenOnly,
    /// Risk gate: a resting order would cross the MM's own opposite order.
    RiskSelfCross,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CancelReason {
    UserRequested,
    Replaced,
    /// Own resting order cancelled by the taker's `CancelMaker`/`CancelBoth`.
    SelfTradeMaker,
    /// Entering `Closed` cancels every resting order.
    SessionClosed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExpireReason {
    /// IOC or market remainder: no more liquidity within the limit or collar.
    Unfilled,
    /// FOK dry run found less than the full quantity; nothing traded.
    FokUnfillable,
    /// `CancelTaker`/`CancelBoth` stopped matching after the order traded or
    /// cancelled an own maker.
    SelfTradePrevented,
}

/// Unique per fill: the command's sequence number plus a per-command counter
/// (fixes B10, where the id came from an O(F²) scan of the event list).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FillId {
    pub seq: Seq,
    pub n: u32,
}

/// Engine output. Each command emits at least one event:
/// * `Place`: zero or more `Fill`/`Cancelled` (STP makers), then exactly one
///   disposition carrying its `request_id`: `Accepted`, `Rejected` or `Expired`;
/// * `Cancel`: `Cancelled` or `Rejected`;
/// * `ReduceQty`: `Reduced` (non-terminal: the order keeps resting) or `Rejected`;
/// * `Replace`: `Rejected`, or `Cancelled { reason: Replaced }` followed by the
///   events of the new order's placement;
/// * `SetStatus`: `Cancelled { reason: SessionClosed }` for every resting order
///   when entering `Closed` (asks then bids, each best price first, then
///   FIFO), then `StatusChanged`.
///
/// Terminal events: `Cancelled` and `Expired` end an order id (as does its last
/// fill); a disposition ends a request id. After that, only a `Rejected` that
/// echoes the id in response to a later command may mention it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Accepted {
        request_id: RequestId,
        order_id: OrderId,
        account: AccountId,
        side: Side,
        price: Option<Price>,
        qty: Qty,
        /// 0 if the order was filled in full on entry.
        resting_qty: Qty,
    },
    Rejected {
        /// The `Place`/`Replace` request; `None` for `Cancel`/`ReduceQty`.
        request_id: Option<RequestId>,
        account: AccountId,
        /// The order the command referred to (`Cancel`/`ReduceQty`/`Replace`).
        order_id: Option<OrderId>,
        reason: RejectReason,
    },
    /// Executes at the maker's price.
    Fill {
        fill_id: FillId,
        maker_order_id: OrderId,
        maker_account: AccountId,
        taker_order_id: OrderId,
        taker_account: AccountId,
        taker_side: Side,
        price: Price,
        qty: Qty,
    },
    Cancelled {
        order_id: OrderId,
        account: AccountId,
        qty: Qty,
        reason: CancelReason,
    },
    /// Non-terminal: `removed_qty` taken off a resting order that keeps its
    /// queue position with `new_qty` remaining.
    Reduced {
        order_id: OrderId,
        account: AccountId,
        removed_qty: Qty,
        new_qty: Qty,
    },
    Expired {
        request_id: RequestId,
        order_id: OrderId,
        account: AccountId,
        qty: Qty,
        reason: ExpireReason,
    },
    StatusChanged {
        status: MarketStatus,
    },
}

/// Returned by `check_invariants`; carries a human-readable description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvariantViolation(pub String);

impl fmt::Display for InvariantViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "engine invariant violated: {}", self.0)
    }
}

impl std::error::Error for InvariantViolation {}
