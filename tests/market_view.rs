//! The market maker never sees the fundamental `V` (spec §4.4, M3 review).
//!
//! Three layers:
//! 1. **Shape**: an exhaustive destructuring of `MarketView` (no `..`) lists
//!    every field and its type. Adding any field (a `fundamental`, say) breaks
//!    this test's compilation until someone reviews it here.
//! 2. **Construction**: `sim::market_view` takes no fundamental argument
//!    (checked by calling it through a function pointer with exactly that
//!    signature).
//! 3. **Behaviour**: a recording agent sees identical views while the market
//!    cannot reflect `V` (PreOpen) even when `V`'s path is changed, and no
//!    view ever carries `V`'s value.

use std::cell::RefCell;
use std::rc::Rc;
use yubi_mm::agent::{Action, Agent, BookLevel, MarketView, PublicTrade};
use yubi_mm::config::{regime_path, RunConfig};
use yubi_mm::engine::{AccountId, Event, MarketStatus, Price, RestingOrder};
use yubi_mm::ledger::{Fees, Ledger};
use yubi_mm::metrics::RunId;
use yubi_mm::sim::{market_view, PublicStateRef, Simulation};

#[test]
fn market_view_fields_are_all_observable() {
    fn shape(v: MarketView) {
        // Exhaustive on purpose: no `..`.
        let MarketView {
            step,
            dt,
            close_step,
            status,
            bids,
            asks,
            trades,
            last_trade,
            mark_mid_x2,
            maker_fee_tenth_bps,
            taker_fee_tenth_bps,
            own_orders,
            inventory,
            can_quote,
            flatten,
            kill_switch,
        } = v;
        let _: (u64, f64, u64, MarketStatus) = (step, dt, close_step, status);
        let _: (Vec<BookLevel>, Vec<BookLevel>, Vec<PublicTrade>) = (bids, asks, trades);
        let _: (Option<Price>, u64, i32, i32) = (
            last_trade,
            mark_mid_x2,
            maker_fee_tenth_bps,
            taker_fee_tenth_bps,
        );
        let _: (Vec<RestingOrder>, i64, bool, bool, bool) =
            (own_orders, inventory, can_quote, flatten, kill_switch);
    }
    let _ = shape;
}

#[test]
fn view_builder_has_no_fundamental_input() {
    // Compiles only while `market_view` takes exactly these inputs, none of
    // which carries V (Engine and Ledger hold no fundamental; PublicStateRef
    // is built from the engine and the tape).
    let _f: fn(
        &RunConfig,
        &yubi_mm::engine::Engine,
        &Ledger,
        AccountId,
        &PublicStateRef,
        bool,
    ) -> MarketView = market_view;
}

/// Records every view; never trades.
struct Spy(Rc<RefCell<Vec<MarketView>>>);

impl Agent for Spy {
    fn name(&self) -> &str {
        "spy"
    }
    fn on_step(&mut self, view: &MarketView, _: &[Event]) -> Vec<Action> {
        self.0.borrow_mut().push(view.clone());
        Vec::new()
    }
}

fn spy_run(cfg: &RunConfig, seed: u64) -> Vec<MarketView> {
    let log = Rc::new(RefCell::new(Vec::new()));
    let sim = Simulation::with_agent(
        cfg,
        Box::new(Spy(log.clone())),
        seed,
        Fees::new(0, 20).unwrap(),
    )
    .unwrap();
    let _ = sim.run(RunId {
        strategy: "spy".into(),
        regime: cfg.regime.name.clone(),
        seed,
        fee_case: "base".into(),
    });
    Rc::try_unwrap(log).unwrap().into_inner()
}

#[test]
fn views_do_not_depend_on_the_fundamental_beyond_what_the_market_shows() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs");
    let cfg = RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, "calm")).unwrap();
    // In PreOpen no order can rest or trade, so the market shows nothing
    // about V, while V itself moves every step. Give V very different paths
    // (sigma 1 vs 50, same seed): every PreOpen view must be identical.
    let mut a = cfg.clone();
    let mut b = cfg.clone();
    a.regime.fundamental.sigma = 1.0;
    b.regime.fundamental.sigma = 50.0;
    let (va, vb) = (spy_run(&a, 3), spy_run(&b, 3));
    let pre = cfg.base.sim.post_only_step as usize;
    assert!(pre > 0);
    assert_eq!(va[..pre], vb[..pre]);
    // And once trading starts, the views do differ (the market reflects V
    // through the traders), so the test above is not vacuous.
    assert_ne!(va, vb);
}

#[test]
fn a_view_never_carries_v() {
    // Run a session where V drifts far from every price on the book, then
    // check that no float in any view equals V at that step.
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs");
    let cfg = RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, "calm")).unwrap();
    let views = spy_run(&cfg, 11);
    let mut sim_v = Vec::new();
    {
        // Recompute V's path from the same seed with the public API.
        let mut rng = yubi_mm::sim::derive_rng(11, yubi_mm::sim::stream::FUNDAMENTAL);
        let mut f = yubi_mm::sim::fundamental::Fundamental::new(&cfg, &mut rng);
        for t in 0..cfg.base.sim.close_step {
            sim_v.push(f.step(t, &mut rng));
        }
    }
    assert_eq!(views.len(), sim_v.len());
    for (view, v) in views.iter().zip(&sim_v) {
        let floats = [view.dt, view.mark_mid()];
        assert!(
            floats.iter().all(|x| x != v),
            "step {}: view carries V = {v}",
            view.step
        );
    }
}
