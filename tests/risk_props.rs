//! Risk-gate properties (spec §7), with random and adversarial action streams.
//!
//! **Layer 1, model check.** A stream of operations (MM actions, fills of
//! resting orders, step ticks, kill-switch observations, flatten on/off) is
//! fed to a real [`RiskGate`]. A small model keeps the MM's resting orders and
//! inventory. Accepted GTC limits rest, and accepted IOC/market orders fill
//! *completely* (the worst case for the cap). After every operation:
//! * worst-case inventory stays within the cap: `inv + open_buy ≤ max_inv`,
//!   `inv − open_sell ≥ −max_inv` (so `|inv| ≤ max_inv` whatever fills);
//! * no resting order exceeds `max_order_qty`;
//! * the MM's own book is never crossed (`own_bid < own_ask`);
//! * at most `max_msgs_per_step` Place/Replace accepted per step;
//! * after the kill switch trips, nothing rests and `|inv|` never increases;
//! * in flatten mode, every accepted Place/Replace reduces worst-case `|inv|`
//!   without flipping its sign.
//!
//! **Layer 2, end to end.** An adversarial [`Agent`] drives the real
//! simulator (full engine and ledger checks on every step) and asserts the
//! invariants from its own view each step: cap, order size, uncrossed own
//! book, and after a kill no resting orders and non-increasing `|inv|`.

use proptest::prelude::*;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use std::path::PathBuf;
use yubi_mm::agent::{Action, Agent, MarketView};
use yubi_mm::config::{regime_path, RiskConfig, RunConfig};
use yubi_mm::engine::{
    AccountId, Event, OrderId, OrderKind, OrderRequest, Price, RestingOrder, Side, TimeInForce,
};
use yubi_mm::ledger::Fees;
use yubi_mm::metrics::RunId;
use yubi_mm::risk::{GateCtx, RiskGate};
use yubi_mm::sim::Simulation;

// ---------------------------------------------------------------------------
// Layer 1: gate against a model
// ---------------------------------------------------------------------------

const MID: Price = 100;

fn risk_cfg() -> RiskConfig {
    RiskConfig {
        max_inv: 12,
        max_order_qty: 5,
        max_quote_distance: 20,
        max_msgs_per_step: 4,
        max_drawdown: 50,
        tox_halt_threshold: 0.9,
        tox_halt_steps: 3,
    }
}

#[derive(Debug, Clone)]
enum Op {
    Act(Action),
    /// Fill (completely) the resting order at this index, modulo the count.
    Fill(usize),
    Tick,
    Observe(f64, Option<f64>),
    Flatten(bool),
}

fn side() -> impl Strategy<Value = Side> {
    prop_oneof![Just(Side::Buy), Just(Side::Sell)]
}

/// Random actions, with adversarial weight on big sizes, far and crossing
/// prices, unknown ids and non-resting orders.
fn action() -> impl Strategy<Value = Action> {
    let qty = prop_oneof![3 => 1u64..=5, 1 => 0u64..=20];
    let price = prop_oneof![3 => 95u64..=105, 1 => 60u64..=140];
    let tif = prop_oneof![
        3 => Just(TimeInForce::Gtc),
        1 => Just(TimeInForce::Ioc)
    ];
    let place =
        (side(), price.clone(), qty.clone(), tif, any::<bool>()).prop_map(|(s, p, q, tif, mkt)| {
            let r = if mkt {
                OrderRequest::market(AccountId(1), s, q)
            } else {
                OrderRequest::limit(AccountId(1), s, p, q).tif(tif)
            };
            Action::Place(r)
        });
    prop_oneof![
        4 => place,
        1 => (0u64..12).prop_map(|i| Action::Cancel(OrderId(i))),
        1 => (0u64..12, 0u64..6).prop_map(|(i, q)| Action::ReduceQty(OrderId(i), q)),
        2 => (0u64..12, price, qty).prop_map(|(i, p, q)| Action::Replace(OrderId(i), p, q, 0)),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => action().prop_map(Op::Act),
        2 => any::<usize>().prop_map(Op::Fill),
        2 => Just(Op::Tick),
        1 => (-80.0f64..80.0, proptest::option::of(0.0f64..1.0)).prop_map(|(m, t)| Op::Observe(m, t)),
        1 => any::<bool>().prop_map(Op::Flatten),
    ]
}

struct Model {
    gate: RiskGate,
    inv: i64,
    own: Vec<RestingOrder>,
    next_id: u64,
    step: u64,
    accepted_this_step: u32,
    flatten: bool,
}

impl Model {
    fn open(&self, s: Side) -> i64 {
        self.own
            .iter()
            .filter(|o| o.side == s)
            .map(|o| o.qty as i64)
            .sum()
    }

    fn worst(&self) -> (i64, i64) {
        (
            self.inv + self.open(Side::Buy),
            self.inv - self.open(Side::Sell),
        )
    }

    fn check(&self, cfg: &RiskConfig) -> Result<(), TestCaseError> {
        let (hi, lo) = self.worst();
        prop_assert!(
            hi <= cfg.max_inv && lo >= -cfg.max_inv,
            "worst case {lo}..{hi}"
        );
        prop_assert!(self.inv.abs() <= cfg.max_inv);
        prop_assert!(self
            .own
            .iter()
            .all(|o| o.qty >= 1 && o.qty <= cfg.max_order_qty));
        let bid = self
            .own
            .iter()
            .filter(|o| o.side == Side::Buy)
            .map(|o| o.price)
            .max();
        let ask = self
            .own
            .iter()
            .filter(|o| o.side == Side::Sell)
            .map(|o| o.price)
            .min();
        if let (Some(b), Some(a)) = (bid, ask) {
            prop_assert!(b < a, "own book crossed: {b} >= {a}");
        }
        prop_assert!(self.accepted_this_step <= cfg.max_msgs_per_step);
        if self.gate.killed().is_some() {
            prop_assert!(self.own.is_empty(), "resting orders after the kill switch");
        }
        Ok(())
    }

    fn apply(&mut self, op: Op) -> Result<(), TestCaseError> {
        match op {
            Op::Tick => {
                self.step += 1;
                self.accepted_this_step = 0;
            }
            Op::Flatten(f) => self.flatten = f,
            Op::Fill(i) => {
                if !self.own.is_empty() {
                    let o = self.own.remove(i % self.own.len());
                    self.inv += match o.side {
                        Side::Buy => o.qty as i64,
                        Side::Sell => -(o.qty as i64),
                    };
                }
            }
            Op::Observe(mtm, tox) => {
                if self.gate.observe(self.step, mtm, tox).is_some() {
                    // The simulator cancels every MM order on a trip.
                    self.own.clear();
                }
            }
            Op::Act(a) => {
                let (inv0, worst0, killed) = (self.inv, self.worst(), self.gate.killed().is_some());
                let ctx = GateCtx {
                    step: self.step,
                    inventory: self.inv,
                    own: &self.own.clone(),
                    mark_mid_x2: 2 * MID,
                    flatten: self.flatten,
                };
                if self.gate.check(&a, &ctx).is_err() {
                    return Ok(());
                }
                let known = |id: &OrderId| self.own.iter().any(|o| o.id == *id);
                // A Replace of an unknown order passes the gate (the engine
                // rejects it) but adds no risk; it still counts as a message.
                let adds = match &a {
                    Action::Place(_) => true,
                    Action::Replace(id, ..) => known(id),
                    _ => false,
                };
                let add_side = match &a {
                    Action::Place(r) => Some(r.side),
                    Action::Replace(id, ..) => {
                        self.own.iter().find(|o| o.id == *id).map(|o| o.side)
                    }
                    _ => None,
                };
                if matches!(a, Action::Replace(..)) && !adds {
                    self.accepted_this_step += 1;
                }
                if adds {
                    self.accepted_this_step += 1;
                }
                match a {
                    Action::Cancel(id) => self.own.retain(|o| o.id != id),
                    Action::ReduceQty(id, q) => {
                        if let Some(i) = self.own.iter().position(|o| o.id == id) {
                            if q == 0 {
                                self.own.remove(i);
                            } else if q < self.own[i].qty {
                                self.own[i].qty = q;
                            }
                        }
                    }
                    Action::Replace(id, p, q, _) => {
                        if let Some(o) = self.own.iter_mut().find(|o| o.id == id) {
                            o.price = p;
                            o.qty = q;
                        }
                    }
                    Action::Place(r) => {
                        let rests = r.kind == OrderKind::Limit && r.tif == TimeInForce::Gtc;
                        if rests {
                            self.next_id += 1;
                            self.own.push(RestingOrder {
                                id: OrderId(self.next_id % 12),
                                account: AccountId(1),
                                side: r.side,
                                price: r.price.unwrap(),
                                qty: r.qty,
                                post_only: false,
                                rested_at_seq: self.next_id,
                            });
                        } else {
                            // Worst case: an IOC/market order fills completely.
                            self.inv += match r.side {
                                Side::Buy => r.qty as i64,
                                Side::Sell => -(r.qty as i64),
                            };
                        }
                    }
                }
                if killed {
                    prop_assert!(
                        self.inv.abs() <= inv0.abs(),
                        "|inv| grew after kill: {inv0} -> {}",
                        self.inv
                    );
                    prop_assert!(self.inv.signum() * inv0.signum() >= 0, "flipped after kill");
                }
                if self.flatten && adds {
                    let (hi, lo) = self.worst();
                    let (hi0, lo0) = worst0;
                    // Long: only sells, and the worst case after every sell
                    // fills stays >= 0 (never flips); the buy side cannot
                    // grow. Short: the mirror image.
                    prop_assert!(
                        (inv0 > 0 && add_side == Some(Side::Sell) && lo >= 0 && hi <= hi0)
                            || (inv0 < 0 && add_side == Some(Side::Buy) && hi <= 0 && lo >= lo0),
                        "non-reducing order accepted in flatten mode: inv {inv0}, \
                         worst {lo0}..{hi0} -> {lo}..{hi}"
                    );
                }
            }
        }
        Ok(())
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn gate_keeps_every_risk_invariant(ops in proptest::collection::vec(op(), 1..200)) {
        let cfg = risk_cfg();
        let mut m = Model {
            gate: RiskGate::new(&cfg),
            inv: 0,
            own: Vec::new(),
            next_id: 0,
            step: 0,
            accepted_this_step: 0,
            flatten: false,
        };
        for op in ops {
            m.apply(op)?;
            m.check(&cfg)?;
        }
    }
}

/// Coverage guard: the random streams above actually reach every reject
/// reason, a kill, and accepted orders in flatten mode and after a kill.
#[test]
fn op_streams_reach_every_branch() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    use std::collections::BTreeSet;
    let cfg = risk_cfg();
    let mut runner = TestRunner::deterministic();
    let mut reasons = BTreeSet::new();
    let (mut kills, mut flatten_ok, mut killed_ok) = (0, 0, 0);
    for _ in 0..300 {
        let ops = proptest::collection::vec(op(), 1..200)
            .new_tree(&mut runner)
            .unwrap()
            .current();
        let mut gate = RiskGate::new(&cfg);
        let (mut inv, mut flatten, mut step) = (0i64, false, 0u64);
        let mut own: Vec<RestingOrder> = Vec::new();
        for o in ops {
            match o {
                Op::Tick => step += 1,
                Op::Flatten(f) => flatten = f,
                Op::Observe(mtm, t) => {
                    if gate.observe(step, mtm, t).is_some() {
                        kills += 1;
                        own.clear();
                    }
                }
                Op::Fill(_) => {}
                Op::Act(a) => {
                    let ctx = GateCtx {
                        step,
                        inventory: inv,
                        own: &own.clone(),
                        mark_mid_x2: 200,
                        flatten,
                    };
                    match gate.check(&a, &ctx) {
                        Err(r) => {
                            reasons.insert(format!("{r:?}"));
                        }
                        Ok(()) => {
                            if let Action::Place(r) = &a {
                                if gate.killed().is_some() {
                                    killed_ok += 1;
                                } else if flatten {
                                    flatten_ok += 1;
                                }
                                if r.kind == OrderKind::Limit && r.tif == TimeInForce::Gtc {
                                    own.push(RestingOrder {
                                        id: OrderId(own.len() as u64),
                                        account: AccountId(1),
                                        side: r.side,
                                        price: r.price.unwrap(),
                                        qty: r.qty,
                                        post_only: false,
                                        rested_at_seq: 0,
                                    });
                                } else {
                                    inv += if r.side == Side::Buy {
                                        r.qty as i64
                                    } else {
                                        -(r.qty as i64)
                                    };
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    for r in [
        "RiskInventoryCap",
        "RiskOrderQty",
        "RiskQuoteDistance",
        "RiskMsgRate",
        "RiskKillSwitch",
        "RiskFlattenOnly",
        "RiskSelfCross",
    ] {
        assert!(reasons.contains(r), "never produced {r}: {reasons:?}");
    }
    assert!(
        kills > 0 && flatten_ok > 0 && killed_ok > 0,
        "{kills} {flatten_ok} {killed_ok}"
    );
}

// ---------------------------------------------------------------------------
// Layer 2: adversarial agent in the real simulator
// ---------------------------------------------------------------------------

/// Sends a random, often hostile, burst of actions every step, and checks
/// the risk invariants from its own view.
struct Adversary {
    rng: ChaCha8Rng,
    max_inv: i64,
    max_qty: u64,
    killed_inv: Option<i64>,
    saw_kill: bool,
    max_abs_inv: i64,
}

impl Agent for Adversary {
    fn name(&self) -> &str {
        "adversary"
    }

    fn on_step(&mut self, v: &MarketView, _: &[Event]) -> Vec<Action> {
        // --- invariants, from the view ---
        assert!(
            v.inventory.abs() <= self.max_inv,
            "step {}: inventory {}",
            v.step,
            v.inventory
        );
        self.max_abs_inv = self.max_abs_inv.max(v.inventory.abs());
        assert!(
            v.own_orders.iter().all(|o| o.qty <= self.max_qty),
            "step {}: oversize order",
            v.step
        );
        let bid = v
            .own_orders
            .iter()
            .filter(|o| o.side == Side::Buy)
            .map(|o| o.price)
            .max();
        let ask = v
            .own_orders
            .iter()
            .filter(|o| o.side == Side::Sell)
            .map(|o| o.price)
            .min();
        if let (Some(b), Some(a)) = (bid, ask) {
            assert!(b < a, "step {}: own book crossed {b} >= {a}", v.step);
        }
        if v.kill_switch {
            self.saw_kill = true;
            assert!(
                v.own_orders.is_empty(),
                "step {}: resting after kill",
                v.step
            );
            let prev = *self.killed_inv.get_or_insert(v.inventory);
            assert!(
                v.inventory.abs() <= prev.abs(),
                "step {}: |inv| grew after kill",
                v.step
            );
            self.killed_inv = Some(v.inventory);
        }
        if !v.can_quote {
            return Vec::new();
        }
        // --- hostile actions ---
        let mid = v.mark_mid() as i64;
        let n = if self.rng.gen_bool(0.1) {
            15
        } else {
            self.rng.gen_range(0..5)
        };
        let mut out = Vec::new();
        for _ in 0..n {
            let side = if self.rng.gen_bool(0.5) {
                Side::Buy
            } else {
                Side::Sell
            };
            let qty = if self.rng.gen_bool(0.2) {
                self.rng.gen_range(0..30)
            } else {
                self.rng.gen_range(1..=10)
            };
            let off = if self.rng.gen_bool(0.1) {
                self.rng.gen_range(-300..300)
            } else {
                self.rng.gen_range(-4..5)
            };
            let price = (mid + off).max(1) as Price;
            let own = &v.own_orders;
            let pick = || own.first().map(|o| o.id).unwrap_or(OrderId(999_999));
            out.push(match self.rng.gen_range(0..10) {
                0..=3 => Action::Place(OrderRequest::limit(AccountId(0), side, price, qty)),
                4 => Action::Place(OrderRequest::market(AccountId(0), side, qty)),
                5 => Action::Place(
                    OrderRequest::limit(AccountId(0), side, price, qty).tif(TimeInForce::Ioc),
                ),
                6 => Action::Cancel(pick()),
                7 => Action::ReduceQty(pick(), qty / 2),
                _ => Action::Replace(pick(), price, qty, 0),
            });
        }
        out
    }
}

fn short_session(regime: &str, max_drawdown: i64) -> RunConfig {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs");
    let mut c = RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, regime)).unwrap();
    let s = &mut c.base.sim;
    s.close_step = s.open_step + 1500;
    s.warmup_steps = 50;
    s.warmup_min_trades = 0;
    s.warmup_max_steps = 100;
    s.flatten_window = 200;
    s.invariant_every = 1;
    c.base.risk.max_drawdown = max_drawdown;
    c.validate().unwrap();
    c
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]

    #[test]
    fn adversarial_agent_cannot_break_risk_invariants(
        seed in any::<u64>(),
        toxic in any::<bool>(),
        tight_kill in any::<bool>(),
    ) {
        let cfg = short_session(if toxic { "toxic" } else { "calm" }, if tight_kill { 300 } else { 1_000_000_000 });
        let adv = Adversary {
            rng: ChaCha8Rng::seed_from_u64(seed),
            max_inv: cfg.base.risk.max_inv,
            max_qty: cfg.base.risk.max_order_qty,
            killed_inv: None,
            saw_kill: false,
            max_abs_inv: 0,
        };
        let sim = Simulation::with_agent(&cfg, Box::new(adv), seed % 1000, Fees::new(0, 20).unwrap()).unwrap();
        let r = sim.run(RunId { strategy: "adversary".into(), regime: cfg.regime.name.clone(), seed, fee_case: "base".into() }).result;
        prop_assert!(r.gate_rejects > 0, "the adversary was never rejected");
        prop_assert!(r.fills > 0);
    }
}

/// Coverage: with a tight drawdown limit the adversary does trip the kill
/// switch, and it reaches the inventory cap.
#[test]
fn adversary_trips_the_kill_switch_and_reaches_the_cap() {
    let cfg = short_session("toxic", 300);
    let (mut kills, mut near_cap) = (0, 0);
    for seed in 0..8 {
        let r = Simulation::with_agent(
            &cfg,
            Box::new(Adversary {
                rng: ChaCha8Rng::seed_from_u64(seed),
                max_inv: cfg.base.risk.max_inv,
                max_qty: cfg.base.risk.max_order_qty,
                killed_inv: None,
                saw_kill: false,
                max_abs_inv: 0,
            }),
            seed,
            Fees::new(0, 20).unwrap(),
        )
        .unwrap()
        .run(RunId {
            strategy: "adversary".into(),
            regime: "toxic".into(),
            seed,
            fee_case: "base".into(),
        })
        .result;
        kills += usize::from(r.kill_step.is_some());
        near_cap += usize::from(
            r.inv_max_abs as i64 >= cfg.base.risk.max_inv - cfg.base.risk.max_order_qty as i64,
        );
    }
    assert!(kills > 0, "kill switch never tripped");
    assert!(near_cap > 0, "inventory never got near the cap");
}
