//! Competing market makers (final round, bench-full robustness check):
//! competitors are full MMs behind their own risk gate; the session keeps
//! every invariant (the simulator's full checks run at close and every 100
//! steps and panic on a violation); it is deterministic; and adding no
//! competitor leaves a run byte-identical.

use std::path::PathBuf;
use yubi_mm::agent::build_strategy;
use yubi_mm::config::{regime_path, RunConfig};
use yubi_mm::ledger::Fees;
use yubi_mm::metrics::RunId;
use yubi_mm::sim::Simulation;

fn load(regime: &str) -> RunConfig {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs");
    RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, regime)).unwrap()
}

fn run(regime: &str, seed: u64, comps: &[&str]) -> (String, Vec<u64>, u64) {
    let cfg = load(regime);
    let fees = Fees::from_config(&cfg.base.ledger);
    let mut sim = Simulation::new(&cfg, "as_tox_gov", seed, fees).unwrap();
    for c in comps {
        sim.add_competitor(build_strategy(c, &cfg.base).unwrap());
    }
    let out = sim.run(RunId {
        strategy: "as_tox_gov".into(),
        regime: regime.into(),
        seed,
        fee_case: "base".into(),
    });
    let own = out.result.maker_qty + out.result.taker_qty;
    (out.result.csv_row(), out.competitor_qty, own)
}

#[test]
fn competitors_trade_and_the_session_stays_valid_and_deterministic() {
    for (regime, seed) in [("toxic", 1000), ("heldout_flash", 1001), ("calm", 1002)] {
        let (row, comp, own) = run(regime, seed, &["naive_tuned", "as"]);
        assert_eq!(comp.len(), 2);
        assert!(comp.iter().all(|&q| q > 0), "{regime}: {comp:?}");
        assert!(own > 0);
        // Deterministic.
        assert_eq!(run(regime, seed, &["naive_tuned", "as"]), (row, comp, own));
    }
}

#[test]
fn no_competitor_leaves_the_run_identical() {
    let cfg = load("volatile");
    let plain = yubi_mm::bench::run_one(&cfg, "as_tox_gov", 1003).unwrap();
    let (row, comp, _) = run("volatile", 1003, &[]);
    assert!(comp.is_empty());
    assert_eq!(row, plain.csv_row());
}

#[test]
fn competitors_change_the_market() {
    // Not vacuous: the competing run differs from the single-MM run.
    let (single, ..) = run("calm", 1004, &[]);
    let (multi, ..) = run("calm", 1004, &["naive_tuned", "as"]);
    assert_ne!(single, multi);
}
