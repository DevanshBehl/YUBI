//! Calibration sanity checks (M4 review). These are not tuning targets: if
//! one fails, the simulator is miscalibrated and that is reported, not tuned
//! away.
//!
//! * No informed traders: the naive MM's MTM@V is >= 0 on average over seeds
//!   (uninformed flow pays the spread).
//! * Only informed flow (no noise traders): its MTM@V is negative on average
//!   (every fill it gets is adverse).
//!
//! Tuning seeds `0..N` (spec §8), calm regime otherwise unchanged.

use std::path::PathBuf;
use yubi_mm::bench::run_one;
use yubi_mm::config::{regime_path, RunConfig};

const SEEDS: u64 = 20;

fn calm() -> RunConfig {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs");
    RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, "calm")).unwrap()
}

/// (mean, standard error, fills per run) of naive pnl@V over tuning seeds.
/// Panics if the MM did not quote in every run: the check would be vacuous.
fn naive_pnl_v(cfg: &RunConfig) -> (f64, f64, f64) {
    let rows: Vec<_> = (0..SEEDS)
        .map(|s| run_one(cfg, "naive", s).unwrap())
        .collect();
    let quoted = rows.iter().filter(|r| r.first_quote_step.is_some()).count();
    assert_eq!(
        quoted,
        rows.len(),
        "{}: the MM quoted in only {quoted} runs",
        cfg.regime.name
    );
    let xs: Vec<f64> = rows.iter().map(|r| r.pnl_v).collect();
    let n = xs.len() as f64;
    let mean = xs.iter().sum::<f64>() / n;
    let sd = (xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
    let fills = rows.iter().map(|r| r.fills as f64).sum::<f64>() / n;
    eprintln!(
        "{}: naive pnl@V mean {mean:.1} (se {:.1}, t {:.2}), fills/run {fills:.1}, per-seed {:?}",
        cfg.regime.name,
        sd / n.sqrt(),
        mean / (sd / n.sqrt()),
        xs.iter().map(|x| x.round() as i64).collect::<Vec<_>>()
    );
    (mean, sd / n.sqrt(), fills)
}

#[test]
fn no_informed_flow_naive_does_not_lose_on_average() {
    let mut cfg = calm();
    cfg.regime.name = "calm/no-informed".into();
    cfg.regime.traders.informed.count = 0;
    let (mean, se, fills) = naive_pnl_v(&cfg);
    assert!(
        fills >= 1.0,
        "naive barely traded ({fills:.1} fills/run): the check would be vacuous"
    );
    assert!(
        mean >= 0.0,
        "miscalibrated: uninformed flow loses money on average ({mean:.1} ± {se:.1})"
    );
}

#[test]
fn only_informed_flow_naive_loses_on_average() {
    let mut cfg = calm();
    cfg.regime.name = "calm/informed-only".into();
    cfg.regime.traders.noise.count = 0;
    // Without noise flow the market prints ~17 public trades per session, so
    // the warmup's 30-trade condition never clears and the MM never quotes
    // (found at M4; reported, not tuned). Warmup is a separate rule from what
    // this test checks, so only its trade-count part is switched off here; the
    // 300-step part stays.
    cfg.base.sim.warmup_min_trades = 0;
    let (mean, se, fills) = naive_pnl_v(&cfg);
    assert!(
        fills >= 1.0,
        "naive barely traded ({fills:.1} fills/run): the check would be vacuous"
    );
    assert!(
        mean < 0.0,
        "miscalibrated: informed-only flow is profitable ({mean:.1} ± {se:.1})"
    );
}
