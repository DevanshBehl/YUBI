//! Calibration sanity checks (docs/CALIBRATION.md). These are not tuning
//! targets for strategies: if one fails, the environment is miscalibrated and
//! that is reported, not tuned away by loosening the test.
//!
//! Over tuning seeds 0–49 (spec §8), with the shipped configs, the naive MM
//! must quote in every run, and:
//! * calm without informed traders: mean naive PnL@V has t > 3 (uninformed
//!   flow pays the spread);
//! * toxic with informed flow only (no noise traders): t < −3 (every fill is
//!   adverse).

use std::path::PathBuf;
use yubi_mm::bench::{mean_se_t, par_map, run_one};
use yubi_mm::config::{regime_path, RunConfig};

fn load(regime: &str) -> RunConfig {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs");
    RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, regime)).unwrap()
}

/// t-statistic of naive PnL@V over tuning seeds 0..50. Panics if the MM did
/// not quote in every run: the check would be vacuous.
fn naive_t(cfg: &RunConfig) -> f64 {
    let seeds: Vec<u64> = (0..50).collect();
    let rows = par_map(&seeds, 0, |&s| run_one(cfg, "naive", s).unwrap());
    let quoted = rows.iter().filter(|r| r.first_quote_step.is_some()).count();
    assert_eq!(
        quoted,
        rows.len(),
        "{}: the MM quoted in only {quoted} runs",
        cfg.regime.name
    );
    let pnl: Vec<f64> = rows.iter().map(|r| r.pnl_v).collect();
    let (m, se, t) = mean_se_t(&pnl);
    let fills = rows.iter().map(|r| r.fills as f64).sum::<f64>() / rows.len() as f64;
    eprintln!(
        "{}: naive pnl@V {m:.1} ± {se:.1} (t {t:.2}), {fills:.0} fills/run",
        cfg.regime.name
    );
    t
}

#[test]
fn calm_without_informed_flow_naive_wins() {
    let mut cfg = load("calm");
    cfg.regime.name = "calm/no-informed".into();
    cfg.regime.traders.informed.count = 0;
    let t = naive_t(&cfg);
    assert!(
        t > 3.0,
        "miscalibrated: uninformed flow does not pay the spread (t = {t:.2})"
    );
}

#[test]
fn toxic_with_only_informed_flow_naive_loses() {
    let mut cfg = load("toxic");
    cfg.regime.name = "toxic/informed-only".into();
    cfg.regime.traders.noise.count = 0;
    let t = naive_t(&cfg);
    assert!(
        t < -3.0,
        "miscalibrated: informed-only flow is not adverse (t = {t:.2})"
    );
}

/// M7 review: trending's drift sign is drawn per seed (±μ, 50/50) from the
/// fundamental stream, so V's direction is balanced across tuning seeds and
/// identical for every strategy on a seed.
#[test]
fn trending_drift_sign_is_drawn_per_seed() {
    use yubi_mm::sim::fundamental::Fundamental;
    use yubi_mm::sim::{derive_rng, stream};
    let cfg = load("trending");
    let mu_step = cfg.regime.fundamental.mu * cfg.base.sim.dt;
    let signs: Vec<f64> = (0..50)
        .map(|seed| {
            let mut rng = derive_rng(seed, stream::FUNDAMENTAL);
            let d = Fundamental::new(&cfg, &mut rng).drift_per_step();
            assert!((d.abs() - mu_step).abs() < 1e-12);
            d.signum()
        })
        .collect();
    let up = signs.iter().filter(|&&s| s > 0.0).count();
    // Binomial(50, ½): 15..=35 holds with probability > 0.998; the draw is
    // deterministic, so this is a fixed check, not a flaky one.
    assert!((15..=35).contains(&up), "{up}/50 up");
    // Regimes without the flag keep μ as given.
    let calm = load("calm");
    let mut rng = derive_rng(0, stream::FUNDAMENTAL);
    assert_eq!(
        Fundamental::new(&calm, &mut rng).drift_per_step(),
        calm.regime.fundamental.mu * calm.base.sim.dt
    );
}
