//! Toxicity layer (spec §5.5, M9):
//! * every feature, the equal-weight score and the logreg score are causal:
//!   perturbing the future leaves every value up to `t` unchanged (layer
//!   level), and an `as_tox` / `as_tox_logreg` agent replayed on views that
//!   differ only after `t` acts identically up to `t` (agent level);
//! * pulls never break the obligation accounting: presence recomputed from
//!   the MM's own resting orders on every measured step equals the reported
//!   `presence_pct` exactly, in sessions where the layer does pull;
//! * the RTS 8 comparable-size rule holds for every size the layer asks for.

use proptest::prelude::*;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use yubi_mm::agent::avellaneda::AvellanedaStoikov;
use yubi_mm::agent::{Action, Agent, BookLevel, MarketView, PublicTrade};
use yubi_mm::config::{regime_path, RunConfig};
use yubi_mm::engine::{AccountId, Event, FillId, MarketStatus, OrderId, Side};
use yubi_mm::metrics::{two_sided_quote, RunId};
use yubi_mm::sim::Simulation;
use yubi_mm::toxicity::{tox_sizes, ToxModel, Toxicity};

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

fn recorded(
    regime: &str,
    model: ToxModel,
    seed: u64,
) -> (RunConfig, yubi_mm::metrics::RunResult, Log) {
    let cfg = load(regime);
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let fees = yubi_mm::bench::fee_schedules(&cfg.base).unwrap()[0].1;
    let agent = Recorder {
        inner: AvellanedaStoikov::with_toxicity(&cfg.base, model),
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
    for model in [ToxModel::Score, ToxModel::Logreg] {
        let (cfg, r, log) = recorded("toxic", model, 4);
        assert!(r.fills > 50);
        let log = log.borrow();
        let t = log.len() * 3 / 5;
        let replay = |perturb: bool| {
            let mut a = AvellanedaStoikov::with_toxicity(&cfg.base, model);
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
                out.push((acts, a.toxicity_state(), a.toxicity()));
            }
            out
        };
        let (truth, pert) = (replay(false), replay(true));
        for (i, ((acts, _, _), (_, _, live))) in truth.iter().zip(log.iter()).enumerate() {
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
        for model in [ToxModel::Score, ToxModel::Logreg] {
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
    let (cfg, _, log) = recorded("toxic", ToxModel::Score, 6);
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
