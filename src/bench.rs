//! Benchmark runner (spec §8). M4 scope: run strategies × regimes × seeds
//! sequentially, write `results.csv` (rows sorted by `(strategy, regime,
//! seed, fee_case)`), and print a per-(strategy, regime) mean table. Threads,
//! confidence intervals, paired tests and fee cases arrive in M5.

use crate::config::{regime_path, BaseConfig, RunConfig};
use crate::ledger::Fees;
use crate::metrics::{csv_header, RunId, RunResult};
use crate::sim::Simulation;
use std::fmt::Write as _;
use std::path::Path;

pub struct Plan {
    pub strategies: Vec<String>,
    pub regimes: Vec<String>,
    pub seeds: Vec<u64>,
}

/// Run one session with the base fee schedule.
pub fn run_one(cfg: &RunConfig, strategy: &str, seed: u64) -> Result<RunResult, String> {
    let sim = Simulation::new(cfg, strategy, seed, Fees::from_config(&cfg.base.ledger))?;
    Ok(sim
        .run(RunId {
            strategy: strategy.to_string(),
            regime: cfg.regime.name.clone(),
            seed,
            fee_case: "base".into(),
        })
        .result)
}

pub fn run_plan(config_dir: &Path, plan: &Plan) -> Result<Vec<RunResult>, String> {
    let base_path = config_dir.join("base.toml");
    let mut rows = Vec::new();
    for regime in &plan.regimes {
        let cfg = RunConfig::load(&base_path, &regime_path(config_dir, regime))
            .map_err(|e| e.to_string())?;
        for strategy in &plan.strategies {
            for &seed in &plan.seeds {
                rows.push(run_one(&cfg, strategy, seed)?);
            }
        }
    }
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(rows)
}

pub fn results_csv(base: &BaseConfig, rows: &[RunResult]) -> String {
    let mut s = csv_header(&base.sim.markout_horizons);
    s.push('\n');
    for r in rows {
        s.push_str(&r.csv_row());
        s.push('\n');
    }
    s
}

fn mean(xs: impl Iterator<Item = f64>) -> f64 {
    let v: Vec<f64> = xs.filter(|x| !x.is_nan()).collect();
    if v.is_empty() {
        f64::NAN
    } else {
        v.iter().sum::<f64>() / v.len() as f64
    }
}

/// Per-(strategy, regime) means, as a fixed-width table.
pub fn summary_table(base: &BaseConfig, rows: &[RunResult]) -> String {
    let h = &base.sim.markout_horizons;
    let hi = h.len().saturating_sub(1);
    let mut out = String::new();
    for l in base.fee_header() {
        let _ = writeln!(out, "{l}");
    }
    let _ = writeln!(
        out,
        "{:<8} {:<10} {:>5} {:>10} {:>10} {:>8} {:>7} {:>7} {:>9} {:>9} {:>7}",
        "strategy",
        "regime",
        "runs",
        "pnl@V",
        "pnl@mark",
        "fees",
        "fills",
        "inv_sd",
        format!("mo@mid{}", h[0]),
        format!("mo@V{}", h[hi]),
        "dd@V"
    );
    let mut keys: Vec<(String, String)> = rows
        .iter()
        .map(|r| (r.id.strategy.clone(), r.id.regime.clone()))
        .collect();
    keys.dedup();
    for (st, rg) in keys {
        let g: Vec<&RunResult> = rows
            .iter()
            .filter(|r| r.id.strategy == st && r.id.regime == rg)
            .collect();
        let m = |f: &dyn Fn(&RunResult) -> f64| mean(g.iter().map(|r| f(r)));
        let _ = writeln!(
            out,
            "{:<8} {:<10} {:>5} {:>10.1} {:>10.1} {:>8.1} {:>7.1} {:>7.2} {:>9.3} {:>9.3} {:>7.1}",
            st,
            rg,
            g.len(),
            m(&|r| r.pnl_v),
            m(&|r| r.pnl_mark),
            m(&|r| r.fees),
            m(&|r| r.fills as f64),
            m(&|r| r.inv_sd),
            m(&|r| r.markout_mid[0]),
            m(&|r| r.markout_v[hi]),
            m(&|r| r.max_dd_v),
        );
    }
    out
}
