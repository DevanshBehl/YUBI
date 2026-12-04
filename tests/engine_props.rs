//! Engine properties (spec §3.3) and Atlas bug regressions (spec §3.2).
//!
//! The property test drives the engine with random command streams that
//! include `ReduceQty`, `Replace`, `SetStatus` and invalid operations, and
//! checks every invariant after every command.

use proptest::prelude::*;
use std::collections::{HashMap, HashSet};
use yubi_mm::engine::*;

const REF: Price = 1_000;
const COLLAR: u64 = 20;

fn params(compaction: Compaction) -> EngineParams {
    EngineParams {
        initial_reference: REF,
        collar_ticks: COLLAR,
        compaction,
    }
}

const DEFAULT_COMPACTION: Compaction = Compaction {
    min_tombstones: 32,
    ratio_pct: 50,
};

// ---------------------------------------------------------------------------
// Random command streams
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Op {
    Place {
        acct: u32,
        side: Side,
        kind: OrderKind,
        /// Offset from the current reference; spans beyond the collar.
        price_off: i64,
        /// Flip price presence to produce PriceRequired / PriceNotAllowed.
        flip_price: bool,
        qty: Qty,
        tif: TimeInForce,
        post_only: bool,
        stp: StpMode,
    },
    Cancel {
        acct: u32,
        pick: usize,
    },
    Reduce {
        acct: u32,
        pick: usize,
        new_qty: Qty,
    },
    Replace {
        acct: u32,
        pick: usize,
        price_off: i64,
        qty: Qty,
    },
    Status(MarketStatus),
}

fn side() -> impl Strategy<Value = Side> {
    prop_oneof![Just(Side::Buy), Just(Side::Sell)]
}

fn op() -> impl Strategy<Value = Op> {
    let place = (
        0u32..3,
        side(),
        prop_oneof![9 => Just(OrderKind::Limit), 1 => Just(OrderKind::Market)],
        -25i64..=25,
        prop::bool::weighted(0.03),
        prop_oneof![1 => Just(0u64), 20 => 1u64..=8],
        prop_oneof![6 => Just(TimeInForce::Gtc), 2 => Just(TimeInForce::Ioc), 2 => Just(TimeInForce::Fok)],
        prop::bool::weighted(0.2),
        prop_oneof![
            Just(StpMode::CancelTaker),
            Just(StpMode::CancelMaker),
            Just(StpMode::CancelBoth)
        ],
    )
        .prop_map(
            |(acct, side, kind, price_off, flip_price, qty, tif, post_only, stp)| Op::Place {
                acct,
                side,
                kind,
                price_off,
                flip_price,
                qty,
                tif,
                post_only,
                stp,
            },
        );
    prop_oneof![
        12 => place,
        3 => (0u32..3, any::<usize>()).prop_map(|(acct, pick)| Op::Cancel { acct, pick }),
        3 => (0u32..3, any::<usize>(), 0u64..=8)
            .prop_map(|(acct, pick, new_qty)| Op::Reduce { acct, pick, new_qty }),
        3 => (0u32..3, any::<usize>(), -25i64..=25, 0u64..=8).prop_map(
            |(acct, pick, price_off, qty)| Op::Replace { acct, pick, price_off, qty }
        ),
        1 => prop_oneof![
            6 => Just(MarketStatus::Open),
            1 => Just(MarketStatus::PostOnly),
            1 => Just(MarketStatus::PreOpen),
            1 => Just(MarketStatus::Closed),
        ]
        .prop_map(Op::Status),
    ]
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec(op(), 1..250)
}

// ---------------------------------------------------------------------------
// Harness: applies ops, checks every property after every command
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone, Copy)]
struct Acct {
    placed: Qty,
    filled: Qty,
    cancelled: Qty,
    expired: Qty,
    reduced: Qty,
}

struct Harness {
    engine: Engine,
    seq: Seq,
    /// Every id ever handed out (live or dead): targets for Cancel/Reduce/Replace.
    ids: Vec<OrderId>,
    acct: HashMap<OrderId, Acct>,
    rest_price: HashMap<OrderId, Price>,
    log: Vec<Vec<Event>>,
    /// Client request ids issued so far, and dispositions seen per request id.
    next_request: RequestId,
    issued: Vec<RequestId>,
    dispositions: HashMap<RequestId, usize>,
    /// Order ids that had a terminal event (Cancelled, Expired, last fill).
    dead: HashSet<OrderId>,
}

fn price_at(reference: Price, off: i64) -> Price {
    (reference as i64 + off).max(1) as Price
}

impl Harness {
    fn new(compaction: Compaction) -> Self {
        let mut h = Harness {
            engine: Engine::new(params(compaction)),
            seq: 0,
            ids: Vec::new(),
            acct: HashMap::new(),
            rest_price: HashMap::new(),
            log: Vec::new(),
            next_request: 1_000,
            issued: Vec::new(),
            dispositions: HashMap::new(),
            dead: HashSet::new(),
        };
        h.apply(Command::SetStatus(MarketStatus::Open));
        h
    }

    fn pick(&self, pick: usize) -> OrderId {
        if self.ids.is_empty() || pick.is_multiple_of(7) {
            OrderId(pick as u64 % 64) // possibly unknown, possibly a dead id
        } else {
            self.ids[pick % self.ids.len()]
        }
    }

    fn next_command(&mut self, op: &Op) -> Command {
        let r = self.engine.reference_price();
        // Client-assigned, unique per Place/Replace.
        self.next_request += 1;
        let request_id = self.next_request;
        match *op {
            Op::Place {
                acct,
                side,
                kind,
                price_off,
                flip_price,
                qty,
                tif,
                post_only,
                stp,
            } => {
                let has_price = (kind == OrderKind::Limit) != flip_price;
                Command::Place(OrderRequest {
                    request_id,
                    account: AccountId(acct),
                    side,
                    kind,
                    price: has_price.then(|| price_at(r, price_off)),
                    qty,
                    tif,
                    post_only,
                    stp,
                })
            }
            Op::Cancel { acct, pick } => Command::Cancel {
                account: AccountId(acct),
                order_id: self.pick(pick),
            },
            Op::Reduce {
                acct,
                pick,
                new_qty,
            } => Command::ReduceQty {
                account: AccountId(acct),
                order_id: self.pick(pick),
                new_qty,
            },
            Op::Replace {
                acct,
                pick,
                price_off,
                qty,
            } => Command::Replace {
                request_id,
                account: AccountId(acct),
                order_id: self.pick(pick),
                price: price_at(r, price_off),
                qty,
            },
            Op::Status(s) => Command::SetStatus(s),
        }
    }

    fn apply(&mut self, cmd: Command) -> Vec<Event> {
        self.seq += 1;
        let status_before = self.engine.status();
        let ref_before = self.engine.reference_price();
        // Snapshot the target of ReduceQty / Replace.
        let target = match &cmd {
            Command::ReduceQty { order_id, .. } | Command::Replace { order_id, .. } => {
                self.engine.book().order(*order_id).cloned()
            }
            _ => None,
        };
        let target_queue = target
            .as_ref()
            .map(|o| self.engine.book().level_orders(o.side, o.price));

        let ev = self.engine.apply(&SequencedCommand {
            seq: self.seq,
            cmd: cmd.clone(),
        });

        // Book invariants: not crossed, level totals, no empty levels, index
        // agrees with ladders, FIFO by rested_at_seq, tombstone accounting.
        if let Err(e) = self.engine.check_invariants() {
            panic!("{e} after {cmd:?} -> {ev:?}");
        }
        assert!(!ev.is_empty(), "no event for {cmd:?}");

        // Every Place/Replace gets exactly one disposition, carrying its
        // request id; no event carries any other request id.
        let request = match &cmd {
            Command::Place(r) => Some(r.request_id),
            Command::Replace { request_id, .. } => Some(*request_id),
            _ => None,
        };
        let carried: Vec<RequestId> = ev.iter().filter_map(disposition_request).collect();
        match request {
            Some(rq) => {
                assert_eq!(carried, vec![rq], "dispositions for request {rq}: {ev:?}");
                self.issued.push(rq);
                *self.dispositions.entry(rq).or_default() += 1;
            }
            None => assert!(carried.is_empty(), "{ev:?}"),
        }

        match &cmd {
            Command::Place(req) => self.check_placement(
                req.side,
                req.kind,
                req.price,
                req.qty,
                req.tif,
                req.post_only,
                status_before,
                ref_before,
                &ev,
                0,
            ),
            Command::Replace { price, qty, .. } => {
                let Some(orig) = target.clone() else {
                    assert!(matches!(
                        ev[..],
                        [Event::Rejected {
                            reason: RejectReason::UnknownOrder,
                            ..
                        }]
                    ));
                    return self.record(cmd, ev, 0);
                };
                if let Event::Rejected { .. } = ev[0] {
                    // A rejected Replace leaves the original untouched.
                    assert_eq!(ev.len(), 1);
                    assert_eq!(self.engine.book().order(orig.id), Some(&orig));
                    assert_eq!(
                        self.engine.book().level_orders(orig.side, orig.price),
                        target_queue.clone().unwrap()
                    );
                } else {
                    assert!(
                        matches!(ev[0], Event::Cancelled { reason: CancelReason::Replaced, order_id, qty: q, .. } if order_id == orig.id && q == orig.qty)
                    );
                    assert!(self.engine.book().order(orig.id).is_none());
                    // Keeps side, GTC and post-only.
                    self.check_placement(
                        orig.side,
                        OrderKind::Limit,
                        Some(*price),
                        *qty,
                        TimeInForce::Gtc,
                        orig.post_only,
                        status_before,
                        ref_before,
                        &ev,
                        1,
                    );
                    // Atomic (B7): once the original is cancelled, the new order
                    // cannot be rejected; everything was validated first.
                    assert!(
                        !matches!(ev.last(), Some(Event::Rejected { .. })),
                        "Replace cancelled the original, then rejected the new order: {ev:?}"
                    );
                }
            }
            Command::ReduceQty { new_qty, .. } => match (&target, &ev[..]) {
                (
                    Some(orig),
                    [Event::Reduced {
                        order_id,
                        removed_qty,
                        new_qty: nq,
                        ..
                    }],
                ) => {
                    assert_eq!(*order_id, orig.id);
                    assert_eq!(*nq, *new_qty);
                    assert!(*new_qty > 0, "new_qty 0 must be rejected (use Cancel)");
                    assert_eq!(*removed_qty, orig.qty - new_qty);
                    let now = self.engine.book().order(orig.id).expect("still resting");
                    assert_eq!(now.qty, *new_qty);
                    assert_eq!(now.rested_at_seq, orig.rested_at_seq);
                    // Queue position kept.
                    assert_eq!(
                        self.engine.book().level_orders(orig.side, orig.price),
                        target_queue.clone().unwrap()
                    );
                }
                (_, [Event::Rejected { .. }]) => {
                    if let Some(orig) = &target {
                        assert_eq!(self.engine.book().order(orig.id), Some(orig));
                    }
                }
                other => panic!("unexpected ReduceQty outcome {other:?}"),
            },
            Command::Cancel { .. } => {
                assert!(matches!(
                    ev[..],
                    [Event::Cancelled {
                        reason: CancelReason::UserRequested,
                        ..
                    }] | [Event::Rejected { .. }]
                ));
            }
            Command::SetStatus(s) => {
                assert!(matches!(ev.last(), Some(Event::StatusChanged { status }) if status == s));
                if *s == MarketStatus::Closed {
                    assert!(self.engine.book().is_empty());
                }
            }
        }
        let new_qty = match &cmd {
            Command::Place(r) => r.qty,
            Command::Replace { qty, .. } => *qty,
            _ => 0,
        };
        self.record(cmd, ev, new_qty)
    }

    /// Checks one placement's events, starting at `ev[start]`.
    #[allow(clippy::too_many_arguments)]
    fn check_placement(
        &self,
        side: Side,
        kind: OrderKind,
        price: Option<Price>,
        qty: Qty,
        tif: TimeInForce,
        post_only: bool,
        status: MarketStatus,
        ref_before: Price,
        ev: &[Event],
        start: usize,
    ) {
        let ev = &ev[start..];
        let (last, body) = ev.split_last().expect("placement emits a disposition");
        // Exactly one disposition, last.
        assert!(
            matches!(
                last,
                Event::Accepted { .. } | Event::Rejected { .. } | Event::Expired { .. }
            ),
            "{ev:?}"
        );
        for e in body {
            assert!(
                matches!(
                    e,
                    Event::Fill { .. }
                        | Event::Cancelled {
                            reason: CancelReason::SelfTradeMaker,
                            ..
                        }
                ),
                "unexpected event before disposition: {ev:?}"
            );
        }
        let mut filled = 0;
        let mut expected_n = 0;
        for e in body {
            if let Event::Fill {
                fill_id,
                maker_order_id,
                taker_side,
                price: fp,
                qty: q,
                ..
            } = e
            {
                assert_eq!(*taker_side, side);
                assert!(*q > 0);
                // Fill ids are a per-command counter (B10).
                assert_eq!(fill_id.seq, self.seq);
                assert_eq!(fill_id.n, expected_n);
                expected_n += 1;
                // Executes at the maker's resting price ...
                assert_eq!(Some(fp), self.rest_price.get(maker_order_id), "{ev:?}");
                // ... which is within the taker's limit or the market collar.
                let worst = match (kind, side) {
                    (OrderKind::Limit, _) => price.unwrap(),
                    (OrderKind::Market, Side::Buy) => ref_before + COLLAR,
                    (OrderKind::Market, Side::Sell) => ref_before - COLLAR,
                };
                match side {
                    Side::Buy => assert!(*fp <= worst, "buy filled above limit: {ev:?}"),
                    Side::Sell => assert!(*fp >= worst, "sell filled below limit: {ev:?}"),
                }
                filled += q;
            }
        }
        // Post-only (explicit, or forced by the PostOnly phase) never takes.
        if post_only || status == MarketStatus::PostOnly {
            assert_eq!(filled, 0, "post-only took liquidity: {ev:?}");
        }
        // FOK is all-or-nothing.
        if tif == TimeInForce::Fok {
            assert!(filled == 0 || filled == qty, "FOK partial: {ev:?}");
        }
        match last {
            Event::Accepted {
                qty: q,
                resting_qty,
                ..
            } => {
                assert_eq!(*q, qty);
                assert_eq!(filled + resting_qty, qty);
            }
            Event::Expired { qty: q, .. } => assert_eq!(filled + q, qty),
            Event::Rejected { .. } => assert!(body.is_empty(), "reject after side effects: {ev:?}"),
            _ => unreachable!(),
        }
    }

    fn record(&mut self, _cmd: Command, ev: Vec<Event>, new_qty: Qty) -> Vec<Event> {
        for e in &ev {
            // Terminal events are final: once an order id was Cancelled,
            // Expired or fully filled, no later event may reference it (a
            // Rejected echoing it in reply to a later command is not a
            // reference to a live order and is allowed).
            for id in referenced(e) {
                assert!(
                    !self.dead.contains(&id),
                    "{id:?} referenced after its terminal event: {e:?}"
                );
            }
            match *e {
                Event::Accepted {
                    order_id,
                    price,
                    resting_qty,
                    ..
                } => {
                    self.new_id(order_id, new_qty);
                    if resting_qty > 0 {
                        self.rest_price.insert(order_id, price.unwrap());
                    } else {
                        self.dead.insert(order_id);
                    }
                }
                Event::Fill {
                    maker_order_id,
                    taker_order_id,
                    qty,
                    ..
                } => {
                    self.new_id(taker_order_id, new_qty);
                    let m = self.acct.get_mut(&maker_order_id).unwrap();
                    m.filled += qty;
                    if m.placed == m.filled + m.cancelled + m.expired + m.reduced {
                        self.dead.insert(maker_order_id);
                    }
                    self.acct.get_mut(&taker_order_id).unwrap().filled += qty;
                }
                Event::Cancelled { order_id, qty, .. } => {
                    self.acct.get_mut(&order_id).unwrap().cancelled += qty;
                    self.dead.insert(order_id);
                }
                Event::Reduced {
                    order_id,
                    removed_qty,
                    ..
                } => self.acct.get_mut(&order_id).unwrap().reduced += removed_qty,
                Event::Expired { order_id, qty, .. } => {
                    self.new_id(order_id, new_qty);
                    self.acct.get_mut(&order_id).unwrap().expired += qty;
                    self.dead.insert(order_id);
                }
                Event::Rejected { .. } | Event::StatusChanged { .. } => {}
            }
        }
        // Per-order conservation:
        // placed = filled + cancelled + expired + reduced + resting.
        for (id, a) in &self.acct {
            let resting = self.engine.book().order(*id).map_or(0, |o| o.qty);
            assert_eq!(
                a.placed,
                a.filled + a.cancelled + a.expired + a.reduced + resting,
                "qty not conserved for {id:?}: {a:?}, resting {resting}"
            );
        }
        self.log.push(ev.clone());
        ev
    }

    /// Ids are engine-assigned, dense and strictly increasing (B1/B2).
    fn new_id(&mut self, id: OrderId, qty: Qty) {
        if self.acct.contains_key(&id) {
            return;
        }
        let expect = self.ids.last().map_or(1, |l| l.0 + 1);
        assert_eq!(id.0, expect, "ids must be dense and increasing");
        self.ids.push(id);
        self.acct.insert(
            id,
            Acct {
                placed: qty,
                ..Acct::default()
            },
        );
    }
}

/// The request id a disposition carries, if the event is one.
fn disposition_request(e: &Event) -> Option<RequestId> {
    match e {
        Event::Accepted { request_id, .. } | Event::Expired { request_id, .. } => Some(*request_id),
        Event::Rejected { request_id, .. } => *request_id,
        _ => None,
    }
}

/// Order ids an event refers to as a live order (Rejected only echoes ids).
fn referenced(e: &Event) -> Vec<OrderId> {
    match e {
        Event::Accepted { order_id, .. }
        | Event::Cancelled { order_id, .. }
        | Event::Expired { order_id, .. }
        | Event::Reduced { order_id, .. } => vec![*order_id],
        Event::Fill {
            maker_order_id,
            taker_order_id,
            ..
        } => vec![*maker_order_id, *taker_order_id],
        Event::Rejected { .. } | Event::StatusChanged { .. } => vec![],
    }
}

fn harness(ops: &[Op], compaction: Compaction) -> Harness {
    let mut h = Harness::new(compaction);
    for op in ops {
        let cmd = h.next_command(op);
        h.apply(cmd);
    }
    h
}

fn run(ops: &[Op], compaction: Compaction) -> Vec<Vec<Event>> {
    harness(ops, compaction).log
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// Every §3.3 invariant holds after every command of a random stream.
    #[test]
    fn invariants_hold_under_random_streams(ops in ops()) {
        run(&ops, DEFAULT_COMPACTION);
    }

    /// Determinism: same commands give identical events (compared as bytes of
    /// their debug rendering).
    #[test]
    fn same_commands_same_events(ops in ops()) {
        let a = format!("{:?}", run(&ops, DEFAULT_COMPACTION));
        let b = format!("{:?}", run(&ops, DEFAULT_COMPACTION));
        prop_assert_eq!(a, b);
    }

    /// Every Place/Replace request gets exactly one disposition carrying its
    /// request id, over the whole stream (the per-command check is in the
    /// harness; this also catches a disposition arriving in a later command).
    #[test]
    fn every_request_gets_exactly_one_disposition(ops in ops()) {
        let h = harness(&ops, DEFAULT_COMPACTION);
        let all: Vec<RequestId> = h.log.iter().flatten().filter_map(disposition_request).collect();
        prop_assert_eq!(all.len(), h.issued.len());
        for rq in &h.issued {
            prop_assert_eq!(h.dispositions.get(rq).copied(), Some(1), "request {}", rq);
            prop_assert_eq!(all.iter().filter(|r| *r == rq).count(), 1);
        }
    }

    /// B11: compaction is invisible: forced on and off give identical events.
    #[test]
    fn compaction_does_not_change_matching(ops in ops()) {
        let always = run(&ops, Compaction::ALWAYS);
        let never = run(&ops, Compaction::NEVER);
        prop_assert_eq!(always, never);
    }
}

/// Guards the generator itself: a property suite that never reaches a code
/// path proves nothing about it. Draws streams from a fixed-seed runner and
/// requires every outcome the properties talk about to actually occur.
#[test]
fn generator_reaches_every_outcome() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    let mut runner = TestRunner::deterministic();
    let mut seen: std::collections::BTreeMap<String, usize> = Default::default();
    for _ in 0..300 {
        let ops = ops().new_tree(&mut runner).unwrap().current();
        for ev in run(&ops, DEFAULT_COMPACTION).iter().flatten() {
            let key = match ev {
                Event::Accepted { resting_qty: 0, .. } => "Accepted/filled".to_string(),
                Event::Accepted {
                    qty, resting_qty, ..
                } if resting_qty < qty => "Accepted/partial".to_string(),
                Event::Accepted { .. } => "Accepted/rested".to_string(),
                Event::Rejected { reason, .. } => format!("Rejected/{reason:?}"),
                Event::Cancelled { reason, .. } => format!("Cancelled/{reason:?}"),
                Event::Expired { reason, .. } => format!("Expired/{reason:?}"),
                Event::Reduced { .. } => "Reduced".to_string(),
                Event::Fill { .. } => "Fill".to_string(),
                Event::StatusChanged { status } => format!("Status/{status:?}"),
            };
            *seen.entry(key).or_default() += 1;
        }
    }
    let required = [
        "Accepted/filled",
        "Accepted/partial",
        "Accepted/rested",
        "Fill",
        "Rejected/MarketNotOpen",
        "Rejected/QuantityNotPositive",
        "Rejected/PriceRequired",
        "Rejected/PriceNotAllowed",
        "Rejected/PostOnlyRequiresLimit",
        "Rejected/PostOnlyWouldCross",
        "Rejected/SelfTradePrevented",
        "Rejected/UnknownOrder",
        "Rejected/OutsideCollar",
        "Rejected/QuantityNotReduced",
        "Cancelled/UserRequested",
        "Reduced",
        "Cancelled/Replaced",
        "Cancelled/SelfTradeMaker",
        "Cancelled/SessionClosed",
        "Expired/Unfilled",
        "Expired/FokUnfillable",
        "Expired/SelfTradePrevented",
        "Status/Open",
        "Status/PostOnly",
        "Status/PreOpen",
        "Status/Closed",
    ];
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|k| !seen.contains_key(*k))
        .collect();
    assert!(
        missing.is_empty(),
        "generator never produced {missing:?}; saw {seen:?}"
    );
}

// ---------------------------------------------------------------------------
// Unit regressions (spec §3.2) and targeted behaviour
// ---------------------------------------------------------------------------

const A: AccountId = AccountId(1);
const B: AccountId = AccountId(2);

struct T {
    e: Engine,
    seq: Seq,
}

impl T {
    fn open() -> Self {
        Self::with(DEFAULT_COMPACTION)
    }
    fn with(c: Compaction) -> Self {
        let mut t = T {
            e: Engine::new(params(c)),
            seq: 0,
        };
        t.cmd(Command::SetStatus(MarketStatus::Open));
        t
    }
    fn cmd(&mut self, cmd: Command) -> Vec<Event> {
        self.seq += 1;
        let ev = self.e.apply(&SequencedCommand { seq: self.seq, cmd });
        self.e.check_invariants().unwrap();
        ev
    }
    fn place(&mut self, r: OrderRequest) -> Vec<Event> {
        self.cmd(Command::Place(r))
    }
    /// Rest a limit and return its id.
    fn rest(&mut self, acct: AccountId, side: Side, price: Price, qty: Qty) -> OrderId {
        match self
            .place(OrderRequest::limit(acct, side, price, qty))
            .last()
        {
            Some(Event::Accepted {
                order_id,
                resting_qty,
                ..
            }) if *resting_qty == qty => *order_id,
            other => panic!("did not rest: {other:?}"),
        }
    }
}

fn fills(ev: &[Event]) -> Vec<(OrderId, Price, Qty)> {
    ev.iter()
        .filter_map(|e| match e {
            Event::Fill {
                maker_order_id,
                price,
                qty,
                ..
            } => Some((*maker_order_id, *price, *qty)),
            _ => None,
        })
        .collect()
}

fn reason(ev: &[Event]) -> Option<RejectReason> {
    match ev.last() {
        Some(Event::Rejected { reason, .. }) => Some(*reason),
        _ => None,
    }
}

#[test]
fn b1_b2_cancelled_ids_never_match_and_are_never_reused() {
    let mut t = T::open();
    let a = t.rest(A, Side::Sell, 1001, 5);
    assert!(matches!(
        t.cmd(Command::Cancel {
            account: A,
            order_id: a
        })[..],
        [Event::Cancelled { .. }]
    ));
    // The tombstone is gone for every purpose: cancel again is unknown.
    assert_eq!(
        reason(&t.cmd(Command::Cancel {
            account: A,
            order_id: a
        })),
        Some(RejectReason::UnknownOrder)
    );
    // A new order at the same level gets a fresh, larger id; a taker hits it,
    // never the tombstone.
    let b = t.rest(A, Side::Sell, 1001, 5);
    assert!(b > a);
    let ev = t.place(OrderRequest::limit(B, Side::Buy, 1001, 5));
    assert_eq!(fills(&ev), vec![(b, 1001, 5)]);
}

#[test]
fn b7_reduce_keeps_priority() {
    let mut t = T::open();
    let first = t.rest(A, Side::Sell, 1002, 5);
    let second = t.rest(B, Side::Sell, 1002, 5);
    let ev = t.cmd(Command::ReduceQty {
        account: A,
        order_id: first,
        new_qty: 2,
    });
    assert!(matches!(
        ev[..],
        [Event::Reduced { order_id, removed_qty: 3, new_qty: 2, .. }] if order_id == first
    ));
    let ev = t.place(OrderRequest::limit(AccountId(3), Side::Buy, 1002, 4));
    assert_eq!(fills(&ev), vec![(first, 1002, 2), (second, 1002, 2)]);
}

#[test]
fn b7_reduce_must_lower_qty() {
    let mut t = T::open();
    let id = t.rest(A, Side::Buy, 999, 5);
    for (q, r) in [
        (5, RejectReason::QuantityNotReduced),
        (6, RejectReason::QuantityNotReduced),
        (0, RejectReason::QuantityNotPositive),
    ] {
        assert_eq!(
            reason(&t.cmd(Command::ReduceQty {
                account: A,
                order_id: id,
                new_qty: q
            })),
            Some(r)
        );
    }
    assert_eq!(t.e.book().order(id).unwrap().qty, 5);
}

#[test]
fn b7_invalid_replace_leaves_original() {
    let mut t = T::open();
    let id = t.place(OrderRequest::limit(A, Side::Buy, 999, 5).post_only());
    let Some(Event::Accepted { order_id: id, .. }) = id.last().cloned() else {
        panic!()
    };
    let _ask = t.rest(B, Side::Sell, 1001, 5);
    let before = t.e.book().order(id).cloned();
    for (price, qty, why) in [
        (999 + COLLAR + 5, 5, RejectReason::OutsideCollar),
        (999, 0, RejectReason::QuantityNotPositive),
        // Keeps post-only, so crossing the ask is refused, not executed.
        (1001, 5, RejectReason::PostOnlyWouldCross),
    ] {
        let ev = t.cmd(Command::Replace {
            request_id: 901,
            account: A,
            order_id: id,
            price,
            qty,
        });
        assert_eq!(reason(&ev), Some(why));
        assert_eq!(t.e.book().order(id).cloned(), before);
    }
    // Someone else's order is unknown to A.
    assert_eq!(
        reason(&t.cmd(Command::Replace {
            request_id: 902,
            account: B,
            order_id: id,
            price: 998,
            qty: 1
        })),
        Some(RejectReason::UnknownOrder)
    );
    // A valid replace: cancel + new, new id, post-only kept.
    let ev = t.cmd(Command::Replace {
        request_id: 903,
        account: A,
        order_id: id,
        price: 1000,
        qty: 3,
    });
    assert!(matches!(
        ev[0],
        Event::Cancelled {
            reason: CancelReason::Replaced,
            qty: 5,
            ..
        }
    ));
    let Some(Event::Accepted {
        order_id: new,
        resting_qty: 3,
        ..
    }) = ev.last().cloned()
    else {
        panic!("{ev:?}")
    };
    assert!(new > id);
    assert!(t.e.book().order(new).unwrap().post_only);
}

#[test]
fn b7_replace_stp_is_checked_before_cancelling() {
    let mut t = T::open();
    let bid = t.rest(A, Side::Buy, 999, 5);
    let _own_ask = t.rest(A, Side::Sell, 1001, 5);
    let ev = t.cmd(Command::Replace {
        request_id: 904,
        account: A,
        order_id: bid,
        price: 1001,
        qty: 5,
    });
    assert_eq!(reason(&ev), Some(RejectReason::SelfTradePrevented));
    assert_eq!(t.e.book().order(bid).unwrap().price, 999);
}

#[test]
fn b8_collar_applies_with_an_empty_book() {
    let mut t = T::open();
    assert!(t.e.book().is_empty());
    assert_eq!(
        reason(&t.place(OrderRequest::limit(A, Side::Buy, REF + COLLAR + 1, 1))),
        Some(RejectReason::OutsideCollar)
    );
    t.rest(A, Side::Buy, REF + COLLAR, 1);
}

#[test]
fn b9_takers_stp_mode_decides() {
    let mut t = T::open();
    let own = t.rest(A, Side::Sell, 1001, 5);
    let other = t.rest(B, Side::Sell, 1001, 5);
    // CancelMaker: the own maker is cancelled and matching continues.
    let ev = t.place(OrderRequest::limit(A, Side::Buy, 1001, 5).stp(StpMode::CancelMaker));
    assert!(
        matches!(ev[0], Event::Cancelled { order_id, reason: CancelReason::SelfTradeMaker, .. } if order_id == own)
    );
    assert_eq!(fills(&ev), vec![(other, 1001, 5)]);

    // CancelTaker at first contact: rejected, maker untouched.
    let own = t.rest(A, Side::Sell, 1002, 5);
    let ev = t.place(OrderRequest::limit(A, Side::Buy, 1002, 5));
    assert_eq!(reason(&ev), Some(RejectReason::SelfTradePrevented));
    assert!(t.e.book().order(own).is_some());

    // CancelTaker after a fill: remainder expires, never rests (would cross).
    let mut t = T::open();
    let other = t.rest(B, Side::Sell, 1001, 2);
    t.rest(A, Side::Sell, 1002, 5);
    let ev = t.place(OrderRequest::limit(A, Side::Buy, 1003, 5));
    assert_eq!(fills(&ev), vec![(other, 1001, 2)]);
    assert!(matches!(
        ev.last(),
        Some(Event::Expired {
            qty: 3,
            reason: ExpireReason::SelfTradePrevented,
            ..
        })
    ));
}

#[test]
fn b10_fill_ids_are_a_per_command_counter() {
    let mut t = T::open();
    for p in [1001, 1002, 1003] {
        t.rest(B, Side::Sell, p, 1);
    }
    let ev = t.place(OrderRequest::market(A, Side::Buy, 3));
    let ids: Vec<FillId> = ev
        .iter()
        .filter_map(|e| match e {
            Event::Fill { fill_id, .. } => Some(*fill_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        ids,
        (0..3).map(|n| FillId { seq: t.seq, n }).collect::<Vec<_>>()
    );
}

#[test]
fn b11_compaction_bounds_tombstones() {
    let c = Compaction {
        min_tombstones: 4,
        ratio_pct: 50,
    };
    let mut t = T::with(c);
    let keep = t.rest(B, Side::Sell, 1005, 1);
    let ids: Vec<OrderId> = (0..20).map(|_| t.rest(A, Side::Sell, 1005, 1)).collect();
    for id in ids {
        t.cmd(Command::Cancel {
            account: A,
            order_id: id,
        });
        // The rule is never left overdue: tombstones <= max(4, 50% of queue).
        let len = t.e.book().level_queue_len(Side::Sell, 1005);
        let tomb = len - t.e.book().level_orders(Side::Sell, 1005).len();
        assert!(!(tomb > 4 && tomb * 100 > 50 * len), "tomb {tomb} of {len}");
    }
    assert_eq!(t.e.book().level_orders(Side::Sell, 1005), vec![keep]);
    assert!(t.e.book().level_queue_len(Side::Sell, 1005) < 21);

    let mut t = T::with(Compaction::NEVER);
    t.rest(B, Side::Sell, 1005, 1);
    let ids: Vec<OrderId> = (0..20).map(|_| t.rest(A, Side::Sell, 1005, 1)).collect();
    for id in ids {
        t.cmd(Command::Cancel {
            account: A,
            order_id: id,
        });
    }
    assert_eq!(t.e.book().level_queue_len(Side::Sell, 1005), 21);
}

#[test]
fn levels_vanish_when_emptied() {
    let mut t = T::open();
    let id = t.rest(A, Side::Buy, 990, 3);
    t.cmd(Command::Cancel {
        account: A,
        order_id: id,
    });
    assert_eq!(t.e.book().best_bid(), None);
    assert!(t.e.book().depth(Side::Buy, 5).is_empty());
}

#[test]
fn price_time_priority_and_maker_price() {
    let mut t = T::open();
    let a1 = t.rest(A, Side::Sell, 1002, 2);
    let b1 = t.rest(B, Side::Sell, 1001, 2);
    let a2 = t.rest(A, Side::Sell, 1001, 2);
    // Best price first, then time; executes at the maker's price.
    let ev = t.place(OrderRequest::limit(AccountId(3), Side::Buy, 1005, 5));
    assert_eq!(
        fills(&ev),
        vec![(b1, 1001, 2), (a2, 1001, 2), (a1, 1002, 1)]
    );
    // Partial fill keeps its place.
    assert_eq!(t.e.book().order(a1).unwrap().qty, 1);
    assert_eq!(t.e.reference_price(), 1002);
}

#[test]
fn fok_is_all_or_nothing_and_does_not_mutate() {
    let mut t = T::open();
    t.rest(B, Side::Sell, 1001, 2);
    t.rest(B, Side::Sell, 1002, 2);
    let before = format!("{:?}", t.e.book().depth(Side::Sell, 10));
    let ev = t.place(OrderRequest::limit(A, Side::Buy, 1002, 5).tif(TimeInForce::Fok));
    assert!(matches!(
        ev[..],
        [Event::Expired {
            qty: 5,
            reason: ExpireReason::FokUnfillable,
            ..
        }]
    ));
    assert_eq!(format!("{:?}", t.e.book().depth(Side::Sell, 10)), before);
    let ev = t.place(OrderRequest::limit(A, Side::Buy, 1002, 4).tif(TimeInForce::Fok));
    assert_eq!(fills(&ev).len(), 2);
}

#[test]
fn market_orders_respect_the_collar_and_never_rest() {
    let mut t = T::open();
    t.rest(B, Side::Sell, REF + COLLAR, 1);
    // Move the reference down, so REF + COLLAR is outside the new collar.
    t.rest(B, Side::Sell, REF - 5, 1);
    t.place(OrderRequest::market(A, Side::Buy, 1));
    assert_eq!(t.e.reference_price(), REF - 5);
    let ev = t.place(OrderRequest::market(A, Side::Buy, 1));
    assert!(fills(&ev).is_empty());
    assert!(matches!(
        ev[..],
        [Event::Expired {
            reason: ExpireReason::Unfilled,
            ..
        }]
    ));
    assert!(t.e.book().best_bid().is_none());
}

#[test]
fn post_only_rejects_when_it_would_cross() {
    let mut t = T::open();
    t.rest(B, Side::Sell, 1001, 1);
    assert_eq!(
        reason(&t.place(OrderRequest::limit(A, Side::Buy, 1001, 1).post_only())),
        Some(RejectReason::PostOnlyWouldCross)
    );
    assert_eq!(
        reason(&t.place(OrderRequest::market(A, Side::Buy, 1).post_only())),
        Some(RejectReason::PostOnlyRequiresLimit)
    );
    assert_eq!(
        reason(
            &t.place(
                OrderRequest::limit(A, Side::Buy, 999, 1)
                    .post_only()
                    .tif(TimeInForce::Ioc)
            )
        ),
        Some(RejectReason::PostOnlyRequiresLimit)
    );
}

#[test]
fn session_phases() {
    let mut t = T {
        e: Engine::new(params(DEFAULT_COMPACTION)),
        seq: 0,
    };
    assert_eq!(t.e.status(), MarketStatus::PreOpen);
    assert_eq!(
        reason(&t.place(OrderRequest::limit(A, Side::Buy, 999, 1))),
        Some(RejectReason::MarketNotOpen)
    );

    t.cmd(Command::SetStatus(MarketStatus::PostOnly));
    t.rest(B, Side::Sell, 1001, 1);
    // PostOnly: a crossing limit is refused, market and IOC orders are not open.
    assert_eq!(
        reason(&t.place(OrderRequest::limit(A, Side::Buy, 1001, 1))),
        Some(RejectReason::PostOnlyWouldCross)
    );
    assert_eq!(
        reason(&t.place(OrderRequest::market(A, Side::Buy, 1))),
        Some(RejectReason::MarketNotOpen)
    );
    assert_eq!(
        reason(&t.place(OrderRequest::limit(A, Side::Buy, 999, 1).tif(TimeInForce::Ioc))),
        Some(RejectReason::MarketNotOpen)
    );
    let bid = t.rest(A, Side::Buy, 999, 1);

    t.cmd(Command::SetStatus(MarketStatus::Open));
    assert_eq!(
        fills(&t.place(OrderRequest::market(A, Side::Buy, 1))).len(),
        1
    );

    let ev = t.cmd(Command::SetStatus(MarketStatus::Closed));
    assert!(
        matches!(ev[0], Event::Cancelled { order_id, reason: CancelReason::SessionClosed, .. } if order_id == bid)
    );
    assert!(t.e.book().is_empty());
    assert_eq!(
        reason(&t.place(OrderRequest::limit(A, Side::Buy, 999, 1))),
        Some(RejectReason::MarketNotOpen)
    );
}

#[test]
fn invalid_requests_are_rejected_without_side_effects() {
    let mut t = T::open();
    let cases = [
        (
            OrderRequest {
                price: None,
                ..OrderRequest::limit(A, Side::Buy, 999, 1)
            },
            RejectReason::PriceRequired,
        ),
        (
            OrderRequest {
                price: Some(999),
                ..OrderRequest::market(A, Side::Buy, 1)
            },
            RejectReason::PriceNotAllowed,
        ),
        (
            OrderRequest::limit(A, Side::Buy, 999, 0),
            RejectReason::QuantityNotPositive,
        ),
        (
            OrderRequest::limit(A, Side::Sell, REF - COLLAR - 1, 1),
            RejectReason::OutsideCollar,
        ),
    ];
    for (req, why) in cases {
        assert_eq!(reason(&t.place(req)), Some(why));
    }
    assert!(t.e.book().is_empty());
    // Rejected orders consume no id.
    let id = t.rest(A, Side::Buy, 999, 1);
    assert_eq!(id, OrderId(1));
}

#[test]
#[should_panic(expected = "seq")]
fn commands_must_be_sequenced() {
    let mut e = Engine::new(params(DEFAULT_COMPACTION));
    let cmd = Command::SetStatus(MarketStatus::Open);
    e.apply(&SequencedCommand {
        seq: 5,
        cmd: cmd.clone(),
    });
    e.apply(&SequencedCommand { seq: 5, cmd });
}

#[test]
fn closing_cancels_asks_then_bids_best_price_first_then_fifo() {
    let mut t = T::open();
    // Rest in a scrambled order so neither id order nor insertion order matches.
    let b_low = t.rest(A, Side::Buy, 995, 1);
    let a_far = t.rest(B, Side::Sell, 1004, 1);
    let b_best_2 = t.rest(B, Side::Buy, 998, 1);
    let a_best_1 = t.rest(A, Side::Sell, 1001, 1);
    let b_best_1 = {
        // Older order at 998 placed after b_best_2? No: FIFO means b_best_2 first.
        t.rest(A, Side::Buy, 998, 1)
    };
    let a_best_2 = t.rest(B, Side::Sell, 1001, 1);
    let ev = t.cmd(Command::SetStatus(MarketStatus::Closed));
    let order: Vec<OrderId> = ev
        .iter()
        .filter_map(|e| match e {
            Event::Cancelled {
                order_id,
                reason: CancelReason::SessionClosed,
                ..
            } => Some(*order_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        vec![a_best_1, a_best_2, a_far, b_best_2, b_best_1, b_low],
        "asks (best first, FIFO), then bids (best first, FIFO)"
    );
    assert!(matches!(
        ev.last(),
        Some(Event::StatusChanged {
            status: MarketStatus::Closed
        })
    ));
    assert!(t.e.book().is_empty());
}

#[test]
fn request_id_is_echoed_on_every_disposition() {
    let mut t = T::open();
    let rq = |ev: &[Event]| {
        ev.iter().rev().find_map(|e| match e {
            Event::Accepted { request_id, .. } | Event::Expired { request_id, .. } => {
                Some(Some(*request_id))
            }
            Event::Rejected { request_id, .. } => Some(*request_id),
            _ => None,
        })
    };
    // Accepted (rests).
    let ev = t.place(OrderRequest::limit(A, Side::Sell, 1001, 2).req(11));
    assert_eq!(rq(&ev), Some(Some(11)));
    let ask = match ev.last() {
        Some(Event::Accepted { order_id, .. }) => *order_id,
        e => panic!("{e:?}"),
    };
    // Rejected (validation).
    assert_eq!(
        rq(&t.place(OrderRequest::limit(A, Side::Buy, 999, 0).req(12))),
        Some(Some(12))
    );
    // Rejected (STP at first contact).
    let ev = t.place(OrderRequest::limit(A, Side::Buy, 1001, 1).req(13));
    assert_eq!(reason(&ev), Some(RejectReason::SelfTradePrevented));
    assert_eq!(rq(&ev), Some(Some(13)));
    // Accepted after a full fill, and Expired.
    assert_eq!(
        rq(&t.place(OrderRequest::market(B, Side::Buy, 1).req(14))),
        Some(Some(14))
    );
    let ev = t.place(OrderRequest::market(B, Side::Sell, 5).req(15));
    assert!(matches!(
        ev.last(),
        Some(Event::Expired { request_id: 15, .. })
    ));
    // Replace: rejected and accepted both echo; Cancel/ReduceQty carry none.
    let ev = t.cmd(Command::Replace {
        request_id: 16,
        account: B,
        order_id: ask,
        price: 1002,
        qty: 1,
    });
    assert_eq!(rq(&ev), Some(Some(16)));
    let ev = t.cmd(Command::Replace {
        request_id: 17,
        account: A,
        order_id: ask,
        price: 1002,
        qty: 1,
    });
    assert!(matches!(
        ev.last(),
        Some(Event::Accepted { request_id: 17, .. })
    ));
    let ev = t.cmd(Command::Cancel {
        account: A,
        order_id: ask,
    });
    assert_eq!(rq(&ev), Some(None));
}
