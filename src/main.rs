//! CLI: `yubi-mm <run|bench|replay|validate> [options]`.
//!
//! Argument parsing is hand-rolled to keep the dependency list at the five
//! crates allowed by the spec (§2).

use std::path::PathBuf;
use std::process::ExitCode;
use yubi_mm::agent::build_strategy;
use yubi_mm::bench::{results_csv, run_one, run_plan, summary_table, Plan};
use yubi_mm::config::{regime_path, BaseConfig, RunConfig};

const USAGE: &str = "\
usage: yubi-mm <command> [options]

commands:
  validate                 load and validate base.toml and every bench regime
  run                      one session, prints its results row
  bench                    strategies x tuning regimes x eval seeds -> out/results.csv
  replay <file.cmds>       rebuild the engine from a recorded stream (milestone 10)

options:
  --config-dir <dir>       config directory (default: configs)
  --regime <name>          regime for `run` (default: calm)
  --seed <u64>             master seed for `run` (default: 1000)
  --strategy <name>        strategy for `run` (default: naive)
  --out <dir>              output directory (default: out)
";

struct Args {
    command: String,
    positional: Vec<String>,
    config_dir: PathBuf,
    regime: String,
    seed: u64,
    strategy: String,
    out: PathBuf,
}

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let command = it.next().ok_or("missing command")?;
    let mut a = Args {
        command,
        positional: Vec::new(),
        config_dir: PathBuf::from("configs"),
        regime: "calm".into(),
        seed: 1000,
        strategy: "naive".into(),
        out: PathBuf::from("out"),
    };
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--config-dir" => a.config_dir = value("--config-dir")?.into(),
            "--regime" => a.regime = value("--regime")?,
            "--seed" => {
                a.seed = value("--seed")?
                    .parse()
                    .map_err(|e| format!("--seed: {e}"))?
            }
            "--strategy" => a.strategy = value("--strategy")?,
            "--out" => a.out = value("--out")?.into(),
            "-h" | "--help" => return Err(String::new()),
            s if s.starts_with("--") => return Err(format!("unknown option {s}")),
            _ => a.positional.push(arg),
        }
    }
    Ok(a)
}

/// Load base.toml and every regime it benches; report all problems.
fn validate_all(a: &Args) -> Result<(BaseConfig, Vec<RunConfig>), String> {
    let base_path = a.config_dir.join("base.toml");
    let base = BaseConfig::load(&base_path).map_err(|e| e.to_string())?;
    let mut runs = Vec::new();
    let mut errors = Vec::new();
    for name in &base.bench.regimes {
        match RunConfig::load(&base_path, &regime_path(&a.config_dir, name)) {
            Ok(rc) => runs.push(rc),
            Err(e) => errors.push(e.to_string()),
        }
    }
    if errors.is_empty() {
        Ok((base, runs))
    } else {
        Err(errors.join("\n"))
    }
}

/// M4 bench: implemented strategies on the tuning (non-held-out) regimes,
/// eval seeds, base fees. Writes `out/results.csv` and prints a summary.
fn bench(a: &Args, base: &BaseConfig, runs: &[RunConfig]) -> ExitCode {
    let (strategies, skipped): (Vec<String>, Vec<String>) = base
        .bench
        .strategies
        .iter()
        .cloned()
        .partition(|s| build_strategy(s, base).is_ok());
    if !skipped.is_empty() {
        println!(
            "skipping strategies not implemented yet: {}",
            skipped.join(", ")
        );
    }
    let plan = Plan {
        strategies,
        regimes: runs
            .iter()
            .filter(|r| !r.regime.heldout)
            .map(|r| r.regime.name.clone())
            .collect(),
        seeds: (base.bench.eval_seed_start..base.bench.eval_seed_start + base.bench.n_eval)
            .collect(),
    };
    println!(
        "M4 bench: {:?} x {:?} x seeds {}..{} (held-out regime and fee cases from M5)",
        plan.strategies,
        plan.regimes,
        plan.seeds[0],
        plan.seeds[plan.seeds.len() - 1] + 1
    );
    let started = std::time::Instant::now();
    let rows = match run_plan(&a.config_dir, &plan) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    if let Err(e) = std::fs::create_dir_all(&a.out)
        .and_then(|_| std::fs::write(a.out.join("results.csv"), results_csv(base, &rows)))
    {
        eprintln!("error: cannot write {}: {e}", a.out.display());
        return ExitCode::from(1);
    }
    print!("{}", summary_table(base, &rows));
    println!(
        "{} runs in {:.1} s -> {}",
        rows.len(),
        started.elapsed().as_secs_f64(),
        a.out.join("results.csv").display()
    );
    ExitCode::SUCCESS
}

fn run_once(a: &Args) -> ExitCode {
    let base_path = a.config_dir.join("base.toml");
    let cfg = match RunConfig::load(&base_path, &regime_path(&a.config_dir, &a.regime)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    match run_one(&cfg, &a.strategy, a.seed) {
        Ok(r) => {
            println!(
                "{}",
                yubi_mm::metrics::csv_header(&cfg.base.sim.markout_horizons)
            );
            println!("{}", r.csv_row());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

fn main() -> ExitCode {
    let a = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            if !msg.is_empty() {
                eprintln!("error: {msg}\n");
            }
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let (base, runs) = match validate_all(&a) {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(1);
        }
    };
    match a.command.as_str() {
        "validate" | "bench" | "run" | "replay" => {
            println!(
                "configs OK: base + {} regimes [{}]",
                runs.len(),
                runs.iter()
                    .map(|r| if r.regime.heldout {
                        format!("{} (held-out)", r.regime.name)
                    } else {
                        r.regime.name.clone()
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            println!("{}", base.session_header());
            for l in base.fee_header() {
                println!("{l}");
            }
            println!(
                "bench plan: {} strategies x {} regimes x {} eval seeds ({}..{}) x {} fee schedules",
                base.bench.strategies.len(),
                runs.len(),
                base.bench.n_eval,
                base.bench.eval_seed_start,
                base.bench.eval_seed_start + base.bench.n_eval,
                1 + base.bench.fee_cases.len()
            );
            match a.command.as_str() {
                "validate" => ExitCode::SUCCESS,
                "bench" => bench(&a, &base, &runs),
                "run" => run_once(&a),
                _ => {
                    let _ = &a.positional;
                    println!("`{}` is not implemented yet (see spec §12)", a.command);
                    ExitCode::SUCCESS
                }
            }
        }
        other => {
            eprintln!("error: unknown command {other:?}\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
