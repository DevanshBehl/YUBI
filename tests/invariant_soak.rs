//! Invariant soak (M5 review): the bench runs the full book and ledger checks
//! only every `sim.invariant_every` steps, so this test runs every regime,
//! held-out included, for 10 seeds each with the full checks on EVERY step,
//! for naive and for A–S.
//! A violation panics inside the simulator with the step number.

use std::path::PathBuf;
use yubi_mm::bench::{par_map, run_one};
use yubi_mm::config::{regime_path, BaseConfig, RunConfig};

#[test]
fn full_invariants_hold_every_step_in_every_regime() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs");
    let base = BaseConfig::load(&dir.join("base.toml")).unwrap();
    assert!(base.bench.regimes.iter().any(|r| r == "heldout_flash"));
    let mut jobs = Vec::new();
    for regime in &base.bench.regimes {
        let mut cfg = RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, regime)).unwrap();
        cfg.base.sim.invariant_every = 1;
        for seed in 0..10 {
            jobs.push((cfg.clone(), seed));
        }
    }
    assert_eq!(jobs.len(), base.bench.regimes.len() * 10);
    // Every implemented MM strategy family: naive and A–S.
    let fills = par_map(&jobs, 0, |(cfg, seed)| {
        let n = run_one(cfg, "naive", *seed).unwrap().fills;
        let a = run_one(cfg, "as", *seed).unwrap().fills;
        n.min(a)
    });
    // Not vacuous: the MM traded in every run.
    assert!(fills.iter().all(|&f| f > 0), "{fills:?}");
}
