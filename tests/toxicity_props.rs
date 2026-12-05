//! Toxicity layer (spec §5.5, M9):
//! * every feature, the equal-weight score and the logreg score are causal:
//!   perturbing the future leaves every value up to `t` unchanged (layer
//!   level), and an `as_tox` / `as_tox_logreg` agent replayed on views that
//!   differ only after `t` acts identically up to `t` (agent level);
//! * pulls never break the obligation accounting: presence recomputed from
//!   the MM's own resting orders on every measured step equals the reported
//!   `presence_pct` exactly, in sessions where the layer does pull;
//! * the RTS 8 comparable-size rule holds for every size the layer asks for;
//! * v2 (M9 review): the gate input and the governor are causal (same
//!   replay test), the governor counts presence exactly as `metrics` does,
//!   and it guarantees running presence never drops below `min_presence`
//!   because of pulls (property test on the latency model).

use proptest::prelude::*;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use yubi_mm::agent::avellaneda::AvellanedaStoikov;
use yubi_mm::agent::{Action, Agent, BookLevel, MarketView, PublicTrade};
use yubi_mm::config::BaseConfig;
use yubi_mm::config::{regime_path, RunConfig};
use yubi_mm::engine::{AccountId, Event, FillId, MarketStatus, OrderId, Side};
use yubi_mm::metrics::{two_sided_quote, RunId};
use yubi_mm::sim::Simulation;
use yubi_mm::toxicity::{gate_open, tox_sizes, Governor, ToxModel, Toxicity};

fn load(regime: &str) -> RunConfig {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs");
    RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, regime)).unwrap()
}

/// One synthetic step: top of book, trades, and maybe an own fill.
#[derive(Debug, Clone)]
struct Tick {
    bid: u64,
    spread: u64,
    bid_qty: u128,
    ask_qty: u128,
    trades: Vec<(u64, bool, u64)>,
    own_fill: Option<(bool, u64)>,
}

fn tick() -> impl Strategy<Value = Tick> {
    (
        9_990u64..10_010,
        1u64..4,
        1u128..20,
        1u128..20,
        proptest::collection::vec((0u64..4, any::<bool>(), 1u64..6), 0..3),
        proptest::option::of((any::<bool>(), 0u64..3)),
    )
        .prop_map(|(bid, spread, bq, aq, tr, f)| Tick {
            bid,
            spread,
            bid_qty: bq,
            ask_qty: aq,
            trades: tr
                .into_iter()
                .map(|(d, buy, q)| (if buy { bid + spread + d } else { bid - d }, buy, q))
                .collect(),
            own_fill: f,
        })
}

fn view_of(step: u64, t: &Tick) -> (MarketView, Vec<Event>) {
    let ask = t.bid + t.spread;
    let v = MarketView {
        step,
        dt: 0.1,
        close_step: 100_000,
        status: MarketStatus::Open,
        bids: vec![BookLevel {
            price: t.bid,
            qty: t.bid_qty,
        }],
        asks: vec![BookLevel {
            price: ask,
            qty: t.ask_qty,
        }],
        trades: t
            .trades
            .iter()
            .map(|&(price, buy, qty)| PublicTrade {
                price,
                qty,
                taker_side: if buy { Side::Buy } else { Side::Sell },
            })
            .collect(),
        last_trade: None,
        mark_mid_x2: t.bid + ask,
        maker_fee_tenth_bps: 0,
        taker_fee_tenth_bps: 20,
        own_orders: vec![],
        inventory: 0,
        can_quote: true,
        flatten: false,
        kill_switch: false,
    };
    // The MM as maker: its bid was hit (taker sold) or its ask lifted.
    let ev = t
        .own_fill
        .map(|(bought, d)| Event::Fill {
            fill_id: FillId { seq: step, n: 0 },
            maker_order_id: OrderId(step),
            maker_account: AccountId(1),
            taker_order_id: OrderId(0),
            taker_account: AccountId(0),
            taker_side: if bought { Side::Sell } else { Side::Buy },
            price: if bought { t.bid - d } else { ask + d },
            qty: 1,
        })
        .into_iter()
        .collect();
    (v, ev)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    #[test]
    fn every_feature_and_score_is_causal(
        prefix in proptest::collection::vec(tick(), 150..400),
        a in proptest::collection::vec(tick(), 1..60),
        b in proptest::collection::vec(tick(), 1..60),
        logreg in any::<bool>(),
    ) {
        let cfg = load("calm").base;
        let model = if logreg { ToxModel::Logreg } else { ToxModel::Score };
        let run = |suffix: &[Tick]| {
            let mut tox = Toxicity::new(&cfg.toxicity, 0.1, model);
            let mut out = Vec::new();
            for (i, t) in prefix.iter().chain(suffix).enumerate() {
                let (v, ev) = view_of(i as u64, t);
                tox.observe(&v, &ev);
                out.push((
                    tox.features(),
                    tox.score(Side::Buy),
                    tox.score(Side::Sell),
                    tox.logreg().w,
                    tox.gate_markout(),
                ));
            }
            out
        };
        let (ra, rb) = (run(&a), run(&b));
        prop_assert_eq!(&ra[..prefix.len()], &rb[..prefix.len()]);
        // Not vacuous: the z-scores are live after warmup.
        prop_assert!(ra[..prefix.len()].iter().any(|x| x.0.z_flow != 0.0 || x.0.z_ofi != 0.0));
    }

    #[test]
    fn sizes_keep_the_comparable_size_rule(
        q in 1u64..20,
        beta in 0.0f64..1.0,
        s0 in 0.0f64..1.0,
        s1 in 0.0f64..1.0,
        ratio in 0.0f64..1.0,
        min_lots in 1u64..3,
    ) {
        let s = tox_sizes(q, beta, [s0, s1], ratio, min_lots);
        let (lo, hi) = (s[0].min(s[1]), s[0].max(s[1]));
        prop_assert!(lo as f64 >= ratio * hi as f64 - 1e-9, "{s:?}");
        prop_assert!(hi <= q && lo >= min_lots.min(q), "{s:?}");
        // A more threatened side never gets more size than the other.
        if s0 > s1 { prop_assert!(s[0] <= s[1], "{s:?}"); }
        if s1 > s0 { prop_assert!(s[1] <= s[0], "{s:?}"); }
    }

    /// The governor's guarantee (spec §5.5 v2). Model: a pull decided at
    /// step t is in effect (the step is absent) at t + latency; every other
    /// step is present. Whatever pulls the layer wants, running presence
    /// never drops below `min_presence`.
    #[test]
    fn governor_keeps_presence_above_the_floor(
        wants in proptest::collection::vec(any::<bool>(), 1..3000),
        latency in 1u64..6,
        min_presence in 0.2f64..0.8,
        margin in 0.0f64..0.2,
    ) {
        let mut g = Governor::new(latency, min_presence + margin);
        let mut decided: std::collections::VecDeque<bool> =
            std::iter::repeat_n(false, latency as usize).collect();
        let mut pulls = 0;
        for &want in &wants {
            let absent = decided.pop_front().unwrap();
            g.observe(!absent);
            prop_assert!(
                g.present as f64 >= min_presence * g.measured as f64 - 1e-9,
                "{} / {}", g.present, g.measured
            );
            let pull = want && g.allows_pulls();
            pulls += usize::from(pull);
            decided.push_back(pull);
        }
        // Not vacuous: pulls happen when the layer wants them often enough
        // and the floor leaves room. With floor f the first pull needs
        // m / (m + latency) ≥ f, i.e. m ≥ f·latency / (1 − f) present steps:
        // at f = 0.9 that is ≤ 45 steps; near f = 1 it can exceed the run.
        let floor = min_presence + margin;
        if floor <= 0.9 && wants.len() > 200 && wants.iter().filter(|w| **w).count() > wants.len() / 2 {
            prop_assert!(pulls > 0);
        }
    }

    #[test]
    fn gate_opens_only_beyond_the_half_spread(
        g in proptest::option::of(-20.0f64..20.0),
        c in 0.0f64..3.0,
        h in 0.5f64..4.0,
    ) {
        prop_assert_eq!(gate_open(g, c, h), g.is_some_and(|g| g < -c * h));
        prop_assert!(!gate_open(None, c, h));
    }
}

/// Records every view and the agent's actions.
type Log = Rc<RefCell<Vec<(MarketView, Vec<Event>, Vec<Action>)>>>;

struct Recorder {
    inner: AvellanedaStoikov,
    log: Log,
}

impl Agent for Recorder {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn on_step(&mut self, v: &MarketView, ev: &[Event]) -> Vec<Action> {
        let a = self.inner.on_step(v, ev);
        self.log
            .borrow_mut()
            .push((v.clone(), ev.to_vec(), a.clone()));
        a
    }
    fn toxicity(&self) -> Option<f64> {
        self.inner.toxicity()
    }
    fn report(&self) -> yubi_mm::agent::AgentReport {
        self.inner.report()
    }
}

/// v1 (0), v2 (1) or governor-only `as_tox_gov` (2) toxicity agent.
#[derive(Debug, Clone, Copy)]
struct Variant(ToxModel, u8);

impl From<ToxModel> for Variant {
    fn from(m: ToxModel) -> Self {
        Variant(m, 0)
    }
}

impl Variant {
    const ALL: [Variant; 5] = [
        Variant(ToxModel::Score, 0),
        Variant(ToxModel::Logreg, 0),
        Variant(ToxModel::Score, 1),
        Variant(ToxModel::Logreg, 1),
        Variant(ToxModel::Score, 2),
    ];
    fn build(self, cfg: &BaseConfig) -> AvellanedaStoikov {
        match self.1 {
            0 => AvellanedaStoikov::with_toxicity(cfg, self.0),
            1 => AvellanedaStoikov::with_toxicity_v2(cfg, self.0),
            _ => AvellanedaStoikov::with_governor(cfg),
        }
    }
    fn governed(self) -> bool {
        self.1 > 0
    }
}

fn recorded(
    regime: &str,
    model: impl Into<Variant>,
    seed: u64,
) -> (RunConfig, yubi_mm::metrics::RunResult, Log) {
    let cfg = load(regime);
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let fees = yubi_mm::bench::fee_schedules(&cfg.base).unwrap()[0].1;
    let agent = Recorder {
        inner: model.into().build(&cfg.base),
        log: log.clone(),
    };
    let r = Simulation::with_agent(&cfg, Box::new(agent), seed, fees)
        .unwrap()
        .run(RunId {
            strategy: "x".into(),
            regime: regime.into(),
            seed,
            fee_case: "base".into(),
        })
        .result;
    (cfg, r, log)
}

#[test]
fn agent_is_causal_end_to_end() {
    for model in Variant::ALL {
        let (cfg, r, log) = recorded("toxic", model, 4);
        assert!(r.fills > 50);
        let log = log.borrow();
        let t = log.len() * 3 / 5;
        let replay = |perturb: bool| {
            let mut a = model.build(&cfg.base);
            let mut out = Vec::new();
            for (i, (v, ev, _)) in log.iter().enumerate() {
                let (mut v, mut ev) = (v.clone(), ev.clone());
                if perturb && i > t {
                    v.mark_mid_x2 += 14;
                    v.trades.reverse();
                    for tr in &mut v.trades {
                        tr.price += 3;
                        tr.taker_side = tr.taker_side.opposite();
                    }
                    v.bids.clear();
                    ev.clear();
                }
                let acts = a.on_step(&v, &ev);
                out.push((acts, a.toxicity_state(), a.toxicity(), a.v2_state()));
            }
            out
        };
        let (truth, pert) = (replay(false), replay(true));
        for (i, ((acts, ..), (_, _, live))) in truth.iter().zip(log.iter()).enumerate() {
            assert_eq!(
                acts, live,
                "{model:?} step {i}: replay differs from the live run"
            );
        }
        assert_eq!(truth[..=t], pert[..=t], "{model:?}: the future leaked");
        assert_ne!(
            truth[t + 1..],
            pert[t + 1..],
            "{model:?}: perturbation was vacuous"
        );
    }
}

#[test]
fn pulls_never_break_the_obligation_accounting() {
    let mut pulled_somewhere = false;
    for (regime, seed) in [("toxic", 1), ("volatile", 2), ("calm", 3)] {
        for model in Variant::ALL {
            let cfg0 = load(regime);
            let mut probe = model.build(&cfg0.base);
            let (cfg, r, log) = recorded(regime, model, seed);
            let ob = &cfg.base.obligation;
            let log = log.borrow();
            // Recompute §7.1 presence from the book as the MM saw it.
            let (mut measured, mut present) = (0u64, 0u64);
            for (v, _, _) in log.iter() {
                if !v.can_quote || v.flatten {
                    continue;
                }
                measured += 1;
                if let Some(q) = two_sided_quote(&v.own_orders, ob.min_size_lots) {
                    if q.spread <= ob.max_spread_ticks && q.comparable(ob.min_size_ratio) {
                        present += 1;
                    }
                }
            }
            let recomputed = 100.0 * present as f64 / measured as f64;
            // v2: the governor's own count is exactly the simulator's.
            if model.governed() {
                for (v, ev, _) in log.iter() {
                    probe.on_step(v, ev);
                }
                let (gp, gm, _) = probe.v2_state().unwrap();
                assert_eq!((gp, gm), (present, measured), "{regime}/{model:?}");
            }
            assert!(
                (recomputed - r.presence_pct).abs() < 1e-9,
                "{regime}/{model:?}: recomputed {recomputed} vs reported {}",
                r.presence_pct
            );
            assert_eq!(
                r.obligation_met,
                recomputed / 100.0 >= ob.min_presence,
                "{regime}/{model:?}"
            );
            // A pulled side means absence: presence can be at most the share
            // of steps the layer kept both sides in (up to the latency lag).
            assert!(r.agent.pulled_pct.is_finite());
            if r.agent.pulled_pct > 5.0 {
                pulled_somewhere = true;
                assert!(
                    r.presence_pct <= 100.0 - r.agent.pulled_pct + 5.0,
                    "{regime}/{model:?}"
                );
            }
        }
    }
    assert!(pulled_somewhere, "no session pulled: the check was vacuous");
}

#[test]
fn every_requested_size_pair_is_comparable() {
    // Within one step, the sizes the layer requests for the two sides keep
    // the RTS 8 rule (it can only shrink the threatened side so far).
    let (cfg, _, log) = recorded("toxic", Variant(ToxModel::Score, 0), 6);
    let ratio = cfg.base.obligation.min_size_ratio;
    let mut both = 0;
    for (_, _, acts) in log.borrow().iter() {
        let size = |side: Side| {
            acts.iter().find_map(|a| match a {
                Action::Place(r) if r.side == side => Some(r.qty),
                _ => None,
            })
        };
        if let (Some(b), Some(a)) = (size(Side::Buy), size(Side::Sell)) {
            both += 1;
            assert!(b.min(a) as f64 >= ratio * b.max(a) as f64, "{b} vs {a}");
        }
    }
    assert!(both > 0);
}

#[test]
fn v2_gate_stays_shut_without_matured_fills_and_governor_blocks_low_presence() {
    // Before any own fill matures the gate is shut: v2 quotes exactly like
    // plain A–S on the same views.
    let (cfg, _, log) = recorded("calm", Variant(ToxModel::Score, 1), 5);
    let mut plain = AvellanedaStoikov::new(&cfg.base);
    let mut v2 = AvellanedaStoikov::with_toxicity_v2(&cfg.base, ToxModel::Score);
    for (v, ev, _) in log.borrow().iter() {
        let (a, b) = (plain.on_step(v, ev), v2.on_step(v, ev));
        let any_fill = ev.iter().any(|e| matches!(e, Event::Fill { .. }));
        if any_fill {
            break;
        }
        assert_eq!(a, b, "step {}", v.step);
    }
    // The governor: below the floor (counting in-flight steps), no pulls.
    let mut g = Governor::new(2, 0.6);
    for _ in 0..10 {
        g.observe(true);
    }
    assert!(g.allows_pulls()); // 10 / 12 ≥ 0.6
    for _ in 0..4 {
        g.observe(false);
    }
    assert!(g.allows_pulls()); // 10 / 16 = 0.625 ≥ 0.6
    g.observe(false);
    assert!(!g.allows_pulls()); // 10 / 17 < 0.6
}

#[test]
fn governor_holds_presence_under_maximal_pull_pressure() {
    // Stress (not the frozen config): gate forced open as soon as the own
    // markout is negative (c = 0), and the layer wants to pull every side on
    // every step (threshold 0). v1 collapses; the governor (v2, as_tox_gov)
    // holds presence.
    for (regime, seed) in [("toxic", 2), ("calm", 7)] {
        let mut cfg = load(regime);
        cfg.base.toxicity.gate_c = 0.0;
        cfg.base.toxicity.pull_threshold = 0.0;
        let run = |name: &str| yubi_mm::bench::run_one(&cfg, name, seed).unwrap();
        let v1 = run("as_tox");
        let floor = 100.0 * cfg.base.obligation.min_presence;
        assert!(v1.presence_pct < floor, "{regime}: v1 {}", v1.presence_pct);
        for name in ["as_tox_v2", "as_tox_gov"] {
            let g = run(name);
            assert!(
                g.agent.governor_pct > 1.0,
                "{regime}/{name}: governor never bound"
            );
            assert!(g.agent.pulled_pct > 5.0, "{regime}/{name}: no pulls");
            assert!(
                g.presence_pct >= floor,
                "{regime}/{name}: {}",
                g.presence_pct
            );
            assert!(g.obligation_met, "{regime}/{name}");
        }
    }
}

#[test]
fn as_tox_gov_is_v1_until_the_governor_binds() {
    // Governor-only ablation: same actions as v1 `as_tox` on every step up to
    // the first step where the governor disallows pulls.
    let (cfg, _, log) = recorded("toxic", Variant(ToxModel::Score, 2), 3);
    let mut v1 = AvellanedaStoikov::with_toxicity(&cfg.base, ToxModel::Score);
    let mut gov = AvellanedaStoikov::with_governor(&cfg.base);
    let mut compared = 0;
    for (v, ev, _) in log.borrow().iter() {
        let (a, b) = (v1.on_step(v, ev), gov.on_step(v, ev));
        let (_, measured, allows) = gov.v2_state().unwrap();
        if measured > 0 && !allows {
            break;
        }
        assert_eq!(a, b, "step {}", v.step);
        compared += 1;
    }
    assert!(compared > 300, "{compared}");
}
