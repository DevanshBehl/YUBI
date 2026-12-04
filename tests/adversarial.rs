//! Adversarial scenarios (spec §11). Every MM strategy that exists is run
//! through each, and the simulator's own invariant checks (conservation every
//! step, full book and ledger checks every `sim.invariant_every` steps and at
//! close) run throughout, so "the session completes" already means "no
//! invariant broke".
//!
//! * empty and one-sided books (views) and one-sided flow (sessions);
//! * zero liquidity: nobody but the MM;
//! * a huge market order sweeping the book;
//! * a jump of ±50σ;
//! * 100% informed flow: the MM's loss is bounded by the kill switch;
//! * sniper-only flow;
//! * session close with inventory: marked exactly at V and at the mark;
//! * pathological configs rejected at load.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use yubi_mm::agent::{build_strategy, Action, Agent, BookLevel, MarketView};
use yubi_mm::bench::{par_map, run_one};
use yubi_mm::config::{regime_path, RunConfig};
use yubi_mm::engine::{AccountId, Event, MarketStatus, OrderRequest, Side, TimeInForce};
use yubi_mm::ledger::Fees;
use yubi_mm::metrics::{RunId, RunResult};
use yubi_mm::sim::traders::{Trader, World};
use yubi_mm::sim::Simulation;

const MMS: [&str; 4] = ["naive", "naive_tuned", "as", "as_gamma0"];

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs")
}

fn load(regime: &str) -> RunConfig {
    RunConfig::load(&dir().join("base.toml"), &regime_path(&dir(), regime)).unwrap()
}

fn id(strategy: &str, regime: &str, seed: u64) -> RunId {
    RunId {
        strategy: strategy.into(),
        regime: regime.into(),
        seed,
        fee_case: "base".into(),
    }
}

fn base_fees(cfg: &RunConfig) -> Fees {
    yubi_mm::bench::fee_schedules(&cfg.base).unwrap()[0].1
}

/// The accounting identities every run must satisfy, whatever happened.
fn check_identities(r: &RunResult, cfg: &RunConfig) {
    let tag = format!("{}/{}/{}", r.id.strategy, r.id.regime, r.id.seed);
    assert!(r.pnl_v.is_finite() && r.pnl_mark.is_finite(), "{tag}");
    let decomposed = r.spread_pnl + r.adverse_pnl + r.inventory_pnl - r.fees;
    assert!(
        (decomposed - r.pnl_v).abs() < 1e-6 * (1.0 + r.pnl_v.abs()),
        "{tag}: decomposition"
    );
    assert!(
        r.inv_max_abs <= cfg.base.risk.max_inv as u64,
        "{tag}: inventory cap"
    );
}

// ---------------------------------------------------------------------------
// Empty / one-sided book, zero liquidity, one-sided flow
// ---------------------------------------------------------------------------

fn view(bids: Vec<BookLevel>, asks: Vec<BookLevel>, mark_mid_x2: u64) -> MarketView {
    MarketView {
        step: 1_000,
        dt: 0.1,
        close_step: 5_310,
        status: MarketStatus::Open,
        bids,
        asks,
        trades: vec![],
        last_trade: None,
        mark_mid_x2,
        maker_fee_tenth_bps: 0,
        taker_fee_tenth_bps: 20,
        own_orders: vec![],
        inventory: 0,
        can_quote: true,
        flatten: false,
        kill_switch: false,
    }
}

#[test]
fn quotes_on_empty_and_one_sided_books_are_sane() {
    let cfg = load("calm");
    let lvl = |price| vec![BookLevel { price, qty: 5 }];
    let cases = [
        ("empty", view(vec![], vec![], 20_000)),
        ("bids only", view(lvl(9_990), vec![], 2 * 9_990)),
        ("asks only", view(vec![], lvl(10_010), 2 * 10_010)),
        ("one-tick market", view(lvl(9_999), lvl(10_000), 19_999)),
    ];
    for name in MMS {
        for (case, v) in &cases {
            let mut mm = build_strategy(name, &cfg.base).unwrap();
            let acts = mm.on_step(v, &[]);
            let places: Vec<&OrderRequest> = acts
                .iter()
                .filter_map(|a| match a {
                    Action::Place(r) => Some(r),
                    _ => None,
                })
                .collect();
            assert_eq!(places.len(), 2, "{name}/{case}: one order per side");
            let px = |side| {
                places
                    .iter()
                    .find(|r| r.side == side)
                    .and_then(|r| r.price)
                    .unwrap()
            };
            let (b, a) = (px(Side::Buy), px(Side::Sell));
            assert!(b >= 1 && b < a, "{name}/{case}: {b} / {a}");
            assert!(
                places.iter().all(|r| r.post_only),
                "{name}/{case}: post-only"
            );
            // Never crosses the visible touch.
            if let Some(best_ask) = v.best_ask() {
                assert!(
                    b < best_ask,
                    "{name}/{case}: bid {b} crosses ask {best_ask}"
                );
            }
            if let Some(best_bid) = v.best_bid() {
                assert!(
                    a > best_bid,
                    "{name}/{case}: ask {a} crosses bid {best_bid}"
                );
            }
        }
    }
}

/// Zero liquidity, two ways. A market with no liquidity providers at all is
/// refused at load (validation: "the book needs background depth"); the
/// simulator-level version is a market where nobody ever takes: LPs rest
/// orders, but there are no noise, informed, momentum or sniper traders.
#[test]
fn zero_liquidity_is_refused_or_survived() {
    let mut no_lp = load("calm");
    no_lp.regime.traders.liquidity_provider.count = 0;
    let err = no_lp.validate().unwrap_err().join("; ");
    assert!(err.contains("liquidity_provider.count"), "{err}");

    let mut cfg = load("calm");
    let t = &mut cfg.regime.traders;
    t.noise.count = 0;
    t.informed.count = 0;
    t.momentum.count = 0;
    t.sniper.count = 0;
    for name in MMS {
        let r = run_one(&cfg, name, 7).unwrap();
        check_identities(&r, &cfg);
        assert!(
            r.env.warmup_timeout,
            "{name}: no trades, so warmup must time out"
        );
        assert!(
            r.first_quote_step.is_some(),
            "{name}: the MM still quotes, on priors"
        );
        assert_eq!((r.fills, r.close_inv, r.pnl_v), (0, 0, 0.0), "{name}");
        assert_eq!(r.public_trades, 0, "{name}");
    }
}

#[test]
fn one_sided_flow_is_capped_by_the_gate() {
    // Every noise order buys: the MM is pushed short and must stop at the cap.
    let mut cfg = load("calm");
    cfg.regime.traders.noise.buy_prob = 1.0;
    cfg.regime.traders.noise.rate = 3.0;
    let jobs: Vec<(&str, u64)> = MMS
        .iter()
        .flat_map(|&m| (0..4).map(move |s| (m, s)))
        .collect();
    let rows = par_map(&jobs, 0, |&(m, s)| run_one(&cfg, m, s).unwrap());
    for r in &rows {
        check_identities(r, &cfg);
        assert!(
            r.close_inv <= 0,
            "{:?}: buy-only flow cannot leave the MM long",
            r.id
        );
    }
    // naive has no inventory control: it reaches the worst-case cap, and the
    // gate is what holds it there.
    assert!(rows
        .iter()
        .filter(|r| r.id.strategy == "naive")
        .any(
            |r| r.inv_max_abs as i64 >= cfg.base.risk.max_inv - cfg.base.mm.quote_size as i64
                && r.gate_rejects > 0
        ));
}

// ---------------------------------------------------------------------------
// A huge market order
// ---------------------------------------------------------------------------

/// Sends one market order of `qty` lots at `step`.
struct Whale {
    step: u64,
    side: Side,
    qty: u64,
}

impl Trader for Whale {
    fn kind(&self) -> &'static str {
        "whale"
    }
    fn on_step(&mut self, v: &MarketView, _w: &World, _e: &[Event]) -> Vec<Action> {
        if v.step != self.step {
            return vec![];
        }
        vec![Action::Place(
            OrderRequest::market(AccountId(0), self.side, self.qty)
                .tif(TimeInForce::Ioc)
                .req(1),
        )]
    }
}

#[test]
fn a_huge_market_order_sweeps_the_book_without_breaking_anything() {
    let cfg = load("calm");
    for side in [Side::Buy, Side::Sell] {
        for name in MMS {
            let mut sim = Simulation::new(&cfg, name, 11, base_fees(&cfg)).unwrap();
            sim.add_trader(
                Box::new(Whale {
                    step: 2_000,
                    side,
                    qty: 1_000_000,
                }),
                1,
            );
            let r = sim.run(id(name, "calm/whale", 11)).result;
            check_identities(&r, &cfg);
            // The MM is a maker against the whale: at most its resting size
            // per sweep, so the worst case never passes the cap.
            assert!(r.first_quote_step.is_some(), "{name}");
        }
    }
}

// ---------------------------------------------------------------------------
// ±50σ jump
// ---------------------------------------------------------------------------

/// calm with one seeded jump of 50σ. "σ" is read as the regime's σ in
/// ticks/√s (50 ticks in calm), the larger of the two readings: 50 × the
/// per-step σ·√dt would be only ≈ 16 ticks.
fn with_jump(down: bool) -> RunConfig {
    let mut cfg = load("calm");
    let mut c = load("heldout_flash")
        .regime
        .fundamental
        .jump_cluster
        .unwrap();
    let sigma_step = cfg.regime.fundamental.sigma * cfg.base.sim.dt.sqrt();
    c.count = 1;
    c.size_sigmas = 50.0 * cfg.regime.fundamental.sigma / sigma_step;
    c.size_sd_sigmas = 0.0;
    c.down_prob = if down { 1.0 } else { 0.0 };
    c.burst_one_sided_prob = 0.5; // no one-sided noise: just the jump
    cfg.regime.fundamental.jump_cluster = Some(c);
    cfg.regime.name = format!("calm/jump{}", if down { "-50" } else { "+50" });
    cfg
}

#[test]
fn a_fifty_sigma_jump_costs_at_most_the_capped_inventory() {
    let calm = load("calm");
    let max_inv = calm.base.risk.max_inv as f64;
    for down in [false, true] {
        let cfg = with_jump(down);
        let jump = 50.0 * cfg.regime.fundamental.sigma;
        let jobs: Vec<(&str, u64)> = MMS
            .iter()
            .flat_map(|&m| (0..6).map(move |s| (m, s)))
            .collect();
        let rows = par_map(&jobs, 0, |&(m, s)| {
            (run_one(&cfg, m, s).unwrap(), run_one(&calm, m, s).unwrap())
        });
        for (r, baseline) in &rows {
            check_identities(r, &cfg);
            // The jump itself can cost at most |inventory| × |jump| ≤ cap ×
            // jump. The two paths diverge afterwards, so allow the calm
            // session's own spread of outcomes (2 000 tick·lot) on top.
            let loss = baseline.pnl_v - r.pnl_v;
            assert!(
                loss <= max_inv * jump + 2_000.0,
                "{:?}: jump cost {loss:.0} > cap × jump {:.0}",
                r.id,
                max_inv * jump
            );
        }
        // The sniper is the one that picks off the stale quotes.
        assert!(
            rows.iter().all(|(r, _)| r.env.sniper_lots > 0),
            "sniper idle on a 50σ jump"
        );
    }
}

// ---------------------------------------------------------------------------
// 100% informed flow: the kill switch bounds the loss
// ---------------------------------------------------------------------------

type Log = Rc<RefCell<Vec<(u64, i64, u64, bool, usize)>>>;

/// Records (step, inventory, mark ×2, kill switch, own fills) per step.
struct Recorder {
    inner: Box<dyn Agent>,
    log: Log,
}

impl Agent for Recorder {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn on_step(&mut self, v: &MarketView, ev: &[Event]) -> Vec<Action> {
        let fills = ev
            .iter()
            .filter(|e| matches!(e, Event::Fill { .. }))
            .count();
        self.log
            .borrow_mut()
            .push((v.step, v.inventory, v.mark_mid_x2, v.kill_switch, fills));
        self.inner.on_step(v, ev)
    }
}

#[test]
fn informed_only_flow_loss_is_bounded_by_the_kill_switch() {
    let mut cfg = load("toxic");
    let t = &mut cfg.regime.traders;
    t.noise.count = 0;
    t.momentum.count = 0;
    t.sniper.count = 0;
    // A tighter drawdown limit than the bench's, so it trips within a session.
    cfg.base.risk.max_drawdown = 2_000;
    let max_dd = cfg.base.risk.max_drawdown as f64;
    let max_inv = cfg.base.risk.max_inv;
    let mut tripped = 0;
    for name in MMS {
        for seed in 0..4 {
            let log: Log = Rc::new(RefCell::new(Vec::new()));
            let agent = Recorder {
                inner: build_strategy(name, &cfg.base).unwrap(),
                log: log.clone(),
            };
            let sim = Simulation::with_agent(&cfg, Box::new(agent), seed, base_fees(&cfg)).unwrap();
            let r = sim.run(id(name, "toxic/informed-only", seed)).result;
            check_identities(&r, &cfg);
            let Some(k) = r.kill_step else {
                // Not tripped: the drawdown never exceeded the limit.
                assert!(
                    r.max_dd_mark <= max_dd,
                    "{:?}: dd {} without a trip",
                    r.id,
                    r.max_dd_mark
                );
                continue;
            };
            tripped += 1;
            assert_eq!(r.kill_reason, Some("drawdown"));
            let log = log.borrow();
            // After the trip the MM is flat on activity: no fills, constant
            // inventory (orders were cancelled; new risk is refused).
            let after: Vec<_> = log.iter().filter(|e| e.0 > k + 1).collect();
            assert!(
                after.iter().all(|e| e.4 == 0),
                "{:?}: fills after the kill",
                r.id
            );
            let inv_k = after.first().map_or(0, |e| e.1);
            assert!(
                after.iter().all(|e| e.1 == inv_k),
                "{:?}: inventory moved after kill",
                r.id
            );
            assert!(inv_k.abs() <= max_inv);
            // So the final loss is the loss at the trip (limit + one step's
            // overshoot) plus the frozen inventory re-marked to the close.
            let mark_k = after.first().map_or(0, |e| e.2) as f64 / 2.0;
            let mark_close = log.last().unwrap().2 as f64 / 2.0;
            let post = inv_k as f64 * (mark_close - mark_k);
            let at_trip = r.pnl_mark - post;
            // One step can move MTM by at most cap × the largest one-step mark
            // move plus a fill's distance from mark; 10 ticks × cap is generous
            // for toxic's 10-tick jumps.
            assert!(
                at_trip >= -(max_dd + 10.0 * max_inv as f64) - 1e-6,
                "{:?}: MTM at the trip {at_trip:.0}",
                r.id
            );
        }
    }
    assert!(tripped > 0, "the scenario never exercised the kill switch");
}

// ---------------------------------------------------------------------------
// Sniper-only flow
// ---------------------------------------------------------------------------

#[test]
fn sniper_only_flow_profits_the_sniper_and_costs_the_mm() {
    let mut cfg = load("volatile");
    let t = &mut cfg.regime.traders;
    t.noise.count = 0;
    t.informed.count = 0;
    t.momentum.count = 0;
    t.sniper.count = 1;
    let jobs: Vec<(&str, u64)> = MMS
        .iter()
        .flat_map(|&m| (0..8).map(move |s| (m, s)))
        .collect();
    let rows = par_map(&jobs, 0, |&(m, s)| run_one(&cfg, m, s).unwrap());
    for r in &rows {
        check_identities(r, &cfg);
    }
    for name in MMS {
        let rs: Vec<&RunResult> = rows.iter().filter(|r| r.id.strategy == name).collect();
        let lots: u64 = rs.iter().map(|r| r.env.sniper_lots).sum();
        assert!(lots > 0, "{name}: sniper idle");
        // Fee-aware: after its taker fee the sniper's edge at V is positive.
        let net = rs
            .iter()
            .map(|r| r.env.sniper_net_edge * r.env.sniper_lots as f64)
            .filter(|x| x.is_finite())
            .sum::<f64>()
            / lots as f64;
        assert!(net > 0.0, "{name}: sniper net edge {net:.2}");
        // The statistic charges the real fee: gross − net = taker fee per lot
        // (2 bp ≈ 2.0 ticks at prices near 10 000).
        let gross = rs
            .iter()
            .map(|r| r.env.sniper_edge * r.env.sniper_lots as f64)
            .filter(|x| x.is_finite())
            .sum::<f64>()
            / lots as f64;
        assert!(
            (gross - net - 2.0).abs() < 0.1,
            "{name}: fee per lot {:.3}",
            gross - net
        );
        // Every MM fill is against the sniper (LPs are post-only makers), so
        // the MM cannot make money: spread capture never beats the pick-off.
        let mean = rs.iter().map(|r| r.pnl_v).sum::<f64>() / rs.len() as f64;
        assert!(mean < 0.0, "{name}: MM made {mean:.0} against snipers only");
        assert!(rs.iter().all(|r| r.env.mm_sniped_lots == r.maker_qty));
    }
}

// ---------------------------------------------------------------------------
// Session close with inventory
// ---------------------------------------------------------------------------

/// Buys `qty` lots once, early, and never trades again.
struct BuyAndHold {
    qty: u64,
    done: bool,
}

impl Agent for BuyAndHold {
    fn name(&self) -> &str {
        "buy_and_hold"
    }
    fn on_step(&mut self, v: &MarketView, _ev: &[Event]) -> Vec<Action> {
        if self.done || !v.can_quote || v.best_ask().is_none() {
            return vec![];
        }
        self.done = true;
        vec![Action::Place(
            OrderRequest::limit(AccountId(0), Side::Buy, v.best_ask().unwrap() + 5, self.qty)
                .tif(TimeInForce::Ioc)
                .req(1),
        )]
    }
}

#[test]
fn inventory_at_close_is_marked_exactly() {
    let cfg = load("calm");
    let agent = BuyAndHold {
        qty: 3,
        done: false,
    };
    let sim = Simulation::with_agent(&cfg, Box::new(agent), 5, base_fees(&cfg)).unwrap();
    let r = sim.run(id("buy_and_hold", "calm", 5)).result;
    check_identities(&r, &cfg);
    assert_eq!(r.close_inv, 3, "held through flatten and close");
    assert_eq!(r.taker_qty, 3);
    // pnl_v − pnl_mark = close_inv · (V_close − mark_close): both are
    // cash + inventory × price, so the difference isolates the mark.
    let implied_mark = r.v_close - (r.pnl_v - r.pnl_mark) / r.close_inv as f64;
    assert!(implied_mark > 1.0 && (implied_mark - r.v_close).abs() < 20.0);

    // Real strategies: whenever they close with inventory, both PnLs are
    // consistent with a single mark price at close.
    let rows = par_map(&(0..8).collect::<Vec<u64>>(), 0, |&s| {
        run_one(&cfg, "as", s).unwrap()
    });
    for r in rows.iter().filter(|r| r.close_inv != 0) {
        check_identities(r, &cfg);
        let mark = r.v_close - (r.pnl_v - r.pnl_mark) / r.close_inv as f64;
        // The mark is a half-tick price.
        assert!(
            ((mark * 2.0).round() - mark * 2.0).abs() < 1e-6,
            "{:?}: mark {mark}",
            r.id
        );
    }
}

// ---------------------------------------------------------------------------
// Pathological configs
// ---------------------------------------------------------------------------

type Mutation = Box<dyn Fn(&mut RunConfig)>;

fn write_regime(name: &str, body: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join("adversarial");
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join(format!("{name}.toml"));
    std::fs::write(&p, body).unwrap();
    p
}

#[test]
fn pathological_configs_are_rejected_at_load() {
    let calm_text = std::fs::read_to_string(regime_path(&dir(), "calm")).unwrap();
    let base = dir().join("base.toml");
    // Text-level: each replacement must make loading fail, naming the field.
    let text_cases: &[(&str, &str, &str, &str)] = &[
        (
            "neg_sigma",
            "sigma = 1.0",
            "sigma = -1.0",
            "fundamental.sigma",
        ),
        ("nan_mu", "mu = 0.0", "mu = nan", "fundamental.mu"),
        (
            "unknown_field",
            "[fundamental]",
            "[fundamental]\nvolatility = 1.0",
            "volatility",
        ),
        ("neg_count", "count = 10", "count = -10", "count"),
        ("zero_latency_lp", "latency = 2", "latency = 0", "latency"),
        (
            "sniper_slower",
            "latency = 1                      # <= sim.mm_latency",
            "latency = 5",
            "sniper",
        ),
        (
            "momentum_zero_threshold",
            "threshold = 0.04",
            "threshold = 0.0",
            "momentum.threshold",
        ),
        (
            "sniper_zero_size",
            "max_size = 10",
            "max_size = 0",
            "sniper.max_size",
        ),
    ];
    for (name, from, to, needle) in text_cases {
        assert!(
            calm_text.contains(from),
            "{name}: pattern {from:?} not in calm.toml"
        );
        let p = write_regime(name, &calm_text.replacen(from, to, 1));
        let err = RunConfig::load(&base, &p).expect_err(name).to_string();
        assert!(
            err.contains(needle),
            "{name}: error does not name {needle:?}: {err}"
        );
    }
    // Value-level: each mutation must fail validation.
    let ok = load("calm");
    assert!(ok.validate().is_ok());
    let mutations: Vec<(&str, Mutation)> = vec![
        (
            "max_spread < min_spread",
            Box::new(|c| c.base.obligation.max_spread_ticks = 0),
        ),
        (
            "size ratio > 1",
            Box::new(|c| c.base.obligation.min_size_ratio = 1.5),
        ),
        (
            "presence > 1",
            Box::new(|c| c.base.obligation.min_presence = 1.2),
        ),
        (
            "negative gamma",
            Box::new(|c| c.base.avellaneda.gamma = -0.1),
        ),
        (
            "empty gamma grid",
            Box::new(|c| c.base.avellaneda.gamma_grid.clear()),
        ),
        ("zero max_inv", Box::new(|c| c.base.risk.max_inv = 0)),
        (
            "quote size > max order",
            Box::new(|c| c.base.mm.quote_size = c.base.risk.max_order_qty + 1),
        ),
        (
            "mm faster than nothing",
            Box::new(|c| c.base.sim.mm_latency = 0),
        ),
        (
            "k_min > k_max",
            Box::new(|c| c.base.estimators.k_min = c.base.estimators.k_max + 1.0),
        ),
        (
            "warmup longer than session",
            Box::new(|c| c.base.sim.warmup_max_steps = c.base.sim.close_step),
        ),
    ];
    for (name, m) in mutations {
        let mut c = ok.clone();
        m(&mut c);
        assert!(c.validate().is_err(), "{name} was accepted");
        // And the simulator refuses to start on it.
        assert!(
            Simulation::new(&c, "naive", 0, base_fees(&ok)).is_err(),
            "{name}: sim started"
        );
    }
}
