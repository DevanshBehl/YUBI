//! Strategy properties (spec §5.2–5.4, M6 review):
//! * rounding never quotes tighter than the model;
//! * the reservation price `r` decreases with inventory `q`;
//! * the total spread `δ` increases with `σ`;
//! * σ, A and k estimates are causal: perturbing the future does not change
//!   the current estimate (estimator level), and an A–S agent replayed on
//!   views that differ only after step `t` acts identically up to `t`;
//! * A–S respects the obligation clamp: the quoted spread never exceeds
//!   `obligation.max_spread_ticks`, touch shifts included.

use proptest::prelude::*;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use yubi_mm::agent::avellaneda::{as_model, AvellanedaStoikov};
use yubi_mm::agent::quoting::{clamp_to_obligation, round_quotes};
use yubi_mm::agent::{Action, Agent, MarketView};
use yubi_mm::config::{regime_path, EstimatorConfig, RunConfig};
use yubi_mm::engine::Event;
use yubi_mm::estimators::{IntensityEstimator, SigmaEstimator};
use yubi_mm::ledger::Fees;
use yubi_mm::metrics::RunId;
use yubi_mm::sim::Simulation;

fn calm() -> RunConfig {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs");
    RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, "calm")).unwrap()
}

fn est_cfg() -> EstimatorConfig {
    calm().base.estimators
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn rounding_never_tighter_than_the_model(
        mid in 50.0f64..20_000.0,
        lo in 0.0f64..20.0,
        hi in 0.0f64..20.0,
        min_spread in 1u64..4,
    ) {
        let (bid, ask) = (mid - lo, mid + hi);
        let q = round_quotes(bid, ask, min_spread, None, None);
        prop_assert!(q.bid as f64 <= bid && q.ask as f64 >= ask, "{q:?} vs {bid}..{ask}");
        prop_assert!(q.ask >= q.bid + min_spread);
        // The clamp leaves a quote alone when it is already narrow enough.
        let (c, bound) = clamp_to_obligation((bid, ask), mid, min_spread, 6, None, None);
        if q.spread() <= 6 {
            prop_assert!(!bound);
            prop_assert_eq!(c, q);
        }
    }

    #[test]
    fn reservation_price_decreases_with_inventory(
        s in 100.0f64..20_000.0,
        q in -50i64..50,
        gamma in 1e-5f64..0.1,
        sigma in 0.05f64..10.0,
        k in 0.05f64..5.0,
        tau in 0.1f64..600.0,
    ) {
        let (r0, d0) = as_model(s, q, gamma, sigma, k, tau);
        let (r1, d1) = as_model(s, q + 1, gamma, sigma, k, tau);
        prop_assert!(r1 < r0, "r({}) = {r1} >= r({q}) = {r0}", q + 1);
        prop_assert_eq!(d0, d1, "δ does not depend on q");
        // q = 0: r is the mid.
        prop_assert_eq!(as_model(s, 0, gamma, sigma, k, tau).0, s);
    }

    #[test]
    fn spread_increases_with_sigma(
        gamma in 1e-5f64..0.1,
        s1 in 0.05f64..10.0,
        ds in 0.01f64..5.0,
        k in 0.05f64..5.0,
        tau in 0.1f64..600.0,
    ) {
        let d1 = as_model(10_000.0, 3, gamma, s1, k, tau).1;
        let d2 = as_model(10_000.0, 3, gamma, s1 + ds, k, tau).1;
        prop_assert!(d2 > d1, "δ(σ={}) = {d2} <= δ(σ={s1}) = {d1}", s1 + ds);
        // And at τ = 0 the spread is the pure liquidity term, independent of σ.
        prop_assert_eq!(
            as_model(10_000.0, 3, gamma, s1, k, 0.0).1,
            as_model(10_000.0, 3, gamma, s1 + ds, k, 0.0).1
        );
    }

    #[test]
    fn as_quotes_respect_the_obligation_clamp(
        s2 in 19_000u64..21_000,
        q in -50i64..50,
        gamma in 1e-5f64..0.05,
        sigma in 0.05f64..10.0,
        k in 0.05f64..5.0,
        tau in 0.0f64..600.0,
        touch in proptest::option::of((0u64..30, 1u64..30)),
        max_spread in 1u64..10,
    ) {
        let s = s2 as f64 / 2.0;
        let (r, d) = as_model(s, q, gamma, sigma, k, tau);
        let (bb, ba) = match touch {
            Some((below, width)) => {
                let b = (s as u64).saturating_sub(below).max(1);
                (Some(b), Some(b + width))
            }
            None => (None, None),
        };
        let (quote, bound) = clamp_to_obligation((r - d / 2.0, r + d / 2.0), r, 1, max_spread, bb, ba);
        prop_assert!(quote.spread() <= max_spread, "{quote:?} wider than {max_spread}");
        prop_assert!(quote.spread() >= 1);
        if let Some(a) = ba { prop_assert!(quote.bid < a, "bid crosses ask {a}: {quote:?}"); }
        if let Some(b) = bb { prop_assert!(quote.ask > b, "ask crosses bid {b}: {quote:?}"); }
        // Clamped without a touch shift: centred on r within one tick.
        // (Unless the window would sit below the 1-tick price floor: with
        // extreme skews r can be negative, and the window saturates at 1.)
        if bound && touch.is_none() && r - max_spread as f64 / 2.0 >= 1.0 {
            let centre = (quote.bid + quote.ask) as f64 / 2.0;
            prop_assert!((centre - r).abs() <= 0.5 + 1e-9, "centre {centre} vs r {r}");
        }
    }

    #[test]
    fn sigma_estimate_is_causal(
        prefix in proptest::collection::vec(-3.0f64..3.0, 1..300),
        a in proptest::collection::vec(-3.0f64..3.0, 1..50),
        b in proptest::collection::vec(-30.0f64..30.0, 1..50),
    ) {
        let run = |suffix: &[f64]| {
            let mut e = SigmaEstimator::new(&est_cfg(), 0.1);
            let mut m = 10_000.0;
            let mut out = Vec::new();
            for x in prefix.iter().chain(suffix) {
                m += x;
                e.observe(m);
                out.push(e.sigma());
            }
            out
        };
        let (ra, rb) = (run(&a), run(&b));
        prop_assert_eq!(&ra[..prefix.len()], &rb[..prefix.len()]);
    }

    #[test]
    fn intensity_estimate_is_causal(
        prefix in proptest::collection::vec((0u64..6, any::<bool>(), 0u64..4, any::<bool>()), 1..400),
        suffix_a in proptest::collection::vec((0u64..6, any::<bool>(), 0u64..4, any::<bool>()), 1..50),
        suffix_b in proptest::collection::vec((0u64..6, any::<bool>(), 0u64..4, any::<bool>()), 1..50),
    ) {
        // Each step: a public trade at depth d (side), quotes at distance
        // qd, and possibly an own fill on the bid.
        let run = |suffix: &[(u64, bool, u64, bool)]| {
            let mut e = IntensityEstimator::new(&est_cfg(), 0.1);
            let mut out = Vec::new();
            for &(d, buy, qd, fill) in prefix.iter().chain(suffix) {
                let p = if buy { 1000 + d } else { 1000 - d };
                let fills: Vec<u64> = if fill { vec![1000 - qd] } else { vec![] };
                e.observe(&[(p, buy)], (Some(1000 - qd), Some(1000 + qd)), &fills, 1000.0);
                let est = e.estimate();
                out.push((est.a, est.k, est.source, est.w));
            }
            out
        };
        let (ra, rb) = (run(&suffix_a), run(&suffix_b));
        prop_assert_eq!(&ra[..prefix.len()], &rb[..prefix.len()]);
    }
}

/// Wraps an agent and records every (view, events, actions) it sees.
type Log = Rc<RefCell<Vec<(MarketView, Vec<Event>, Vec<Action>)>>>;

struct Recorder {
    inner: AvellanedaStoikov,
    log: Log,
}

impl Agent for Recorder {
    fn name(&self) -> &str {
        "as"
    }
    fn on_step(&mut self, view: &MarketView, ev: &[Event]) -> Vec<Action> {
        let a = self.inner.on_step(view, ev);
        self.log
            .borrow_mut()
            .push((view.clone(), ev.to_vec(), a.clone()));
        a
    }
}

#[test]
fn as_agent_is_causal_end_to_end() {
    let cfg = calm();
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let sim = Simulation::with_agent(
        &cfg,
        Box::new(Recorder {
            inner: AvellanedaStoikov::new(&cfg.base),
            log: log.clone(),
        }),
        5,
        Fees::new(0, 20).unwrap(),
    )
    .unwrap();
    let r = sim
        .run(RunId {
            strategy: "as".into(),
            regime: "calm".into(),
            seed: 5,
            fee_case: "base".into(),
        })
        .result;
    assert!(
        r.fills > 50,
        "A–S must actually trade for this to mean anything"
    );
    let log = Rc::try_unwrap(log).unwrap().into_inner();
    // Replay into two fresh agents: the true stream, and one whose views
    // after step t are perturbed (mid moved 7 ticks, trades and fills
    // scrambled). Everything up to and including t must match exactly.
    let t = log.len() * 3 / 5;
    let replay = |perturb: bool| {
        let mut a = AvellanedaStoikov::new(&cfg.base);
        let mut out = Vec::new();
        for (i, (v, ev, _)) in log.iter().enumerate() {
            let mut v = v.clone();
            let mut ev = ev.clone();
            if perturb && i > t {
                v.mark_mid_x2 += 14;
                v.trades.reverse();
                for tr in &mut v.trades {
                    tr.price += 3;
                }
                ev.clear();
            }
            let acts = a.on_step(&v, &ev);
            out.push((acts, a.estimates()));
        }
        out
    };
    let (truth, perturbed) = (replay(false), replay(true));
    // The replay reproduces the live run (the agent is a pure function of
    // its inputs) ...
    for (i, ((acts, _), (_, _, live))) in truth.iter().zip(&log).enumerate() {
        assert_eq!(acts, live, "step {i}: replay differs from the live run");
    }
    // ... nothing up to t depends on the future ...
    assert_eq!(truth[..=t], perturbed[..=t]);
    // ... and the perturbation is not vacuous.
    assert_ne!(truth[t + 1..], perturbed[t + 1..]);
}

#[test]
fn as_obligation_clamp_binds_and_is_reported() {
    // In volatile, γσ²τ is large: the clamp must bind, and the run reports it.
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs");
    let cfg = RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, "volatile")).unwrap();
    let r = yubi_mm::bench::run_one(&cfg, "as", 3).unwrap();
    assert!(r.agent.clamp_pct > 0.0, "{:?}", r.agent);
    assert!(r.quoted_spread <= cfg.base.obligation.max_spread_ticks as f64 + 1e-9);
    // Switching the clamp off changes the quotes (the flag is honoured).
    let mut off = cfg.clone();
    off.base.avellaneda.obligation_clamp = false;
    let r_off = yubi_mm::bench::run_one(&off, "as", 3).unwrap();
    assert!(r_off.agent.clamp_pct == 0.0 && r_off.quoted_spread > r.quoted_spread);
}

#[test]
fn horizon_ends_at_the_flatten_window() {
    use yubi_mm::agent::BookLevel;
    use yubi_mm::engine::MarketStatus;
    let mut cfg = calm().base;
    cfg.avellaneda.gamma = 0.05;
    cfg.avellaneda.obligation_clamp = false;
    let flatten_start = cfg.sim.close_step - cfg.sim.flatten_window;
    let view = |step: u64| MarketView {
        step,
        dt: cfg.sim.dt,
        close_step: cfg.sim.close_step,
        status: MarketStatus::Open,
        bids: vec![BookLevel {
            price: 9_990,
            qty: 5,
        }],
        asks: vec![BookLevel {
            price: 10_010,
            qty: 5,
        }],
        trades: vec![],
        last_trade: None,
        mark_mid_x2: 20_000,
        maker_fee_tenth_bps: 0,
        taker_fee_tenth_bps: 20,
        own_orders: vec![],
        inventory: 20,
        can_quote: true,
        flatten: false,
        kill_switch: false,
    };
    let centre = |step: u64| {
        let mut a = AvellanedaStoikov::new(&cfg);
        let prices: Vec<u64> = a
            .on_step(&view(step), &[])
            .iter()
            .filter_map(|x| match x {
                Action::Place(r) => r.price,
                _ => None,
            })
            .collect();
        assert_eq!(prices.len(), 2);
        (prices[0] + prices[1]) as f64 / 2.0
    };
    // One step (0.1 s) before the flatten window: τ ≈ 0, so r ≈ mid despite
    // q = 20 and a large γ (prior σ = 1.5: skew 20·0.05·2.25·0.1 ≈ 0.2).
    assert!((centre(flatten_start - 1) - 10_000.0).abs() <= 1.0);
    // Far from it the same inventory skews the quotes well below mid.
    assert!(centre(flatten_start - 1000) < 10_000.0 - 20.0);
}

proptest! {
    /// `as_gamma0` is the `γ → 0` limit of the A–S formulas: no skew,
    /// spread `2/k`.
    #[test]
    fn gamma0_is_the_small_gamma_limit(
        q in -50i64..50,
        sigma in 0.05f64..10.0,
        k in 0.05f64..5.0,
        tau in 0.0f64..600.0,
    ) {
        let (r0, d0) = as_model(10_000.0, q, 0.0, sigma, k, tau);
        prop_assert_eq!((r0, d0), (10_000.0, 2.0 / k));
        let (r, d) = as_model(10_000.0, q, 1e-12, sigma, k, tau);
        prop_assert!((r - r0).abs() < 1e-4 && (d - d0).abs() < 1e-4, "{r} {d} vs {r0} {d0}");
    }
}
