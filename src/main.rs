//! CLI: `yubi-mm <run|bench|tune-naive|calibrate|replay|validate> [options]`.
//!
//! Argument parsing is hand-rolled to keep the dependency list at the five
//! crates allowed by the spec (§2).

use std::path::PathBuf;
use std::process::ExitCode;
use yubi_mm::bench::{
    fee_schedules, implemented_strategies, latency_csv, results_csv, run_bench, run_one,
    summary_md, thread_count, tune_naive, Plan, SummaryInput,
};
use yubi_mm::config::{regime_path, BaseConfig, RunConfig};

const USAGE: &str = "\
usage: yubi-mm <command> [options]

commands:
  validate                 load and validate base.toml and every bench regime
  run                      one session, prints its results row
  bench                    strategies x regimes x eval seeds x fee cases
                           -> out/{results.csv,summary.md,latency.csv}
  tune-naive               grid-search naive's half-spread on tuning seeds
  tune-as                  pick A–S's global gamma on tuning seeds
  calibrate                environment statistics (docs/CALIBRATION.md)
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

/// M5 bench (spec §8): implemented strategies × every regime × eval seeds
/// × fee schedules. Writes results.csv, summary.md, latency.csv and prints
/// the summary.
fn bench(a: &Args, base: &BaseConfig, runs: &[RunConfig]) -> ExitCode {
    let (strategies, skipped) = implemented_strategies(base);
    let fees = match fee_schedules(base) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    let seeds: Vec<u64> =
        (base.bench.eval_seed_start..base.bench.eval_seed_start + base.bench.n_eval).collect();
    let plan = Plan {
        configs: runs,
        strategies: strategies.clone(),
        seeds: seeds.clone(),
        fee_schedules: fees.clone(),
        threads: base.bench.threads,
    };
    let started = std::time::Instant::now();
    let out = match run_bench(&plan) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    let elapsed = started.elapsed().as_secs_f64();
    let fee_names: Vec<String> = fees.iter().map(|(n, _)| n.clone()).collect();
    let summary = summary_md(
        &SummaryInput {
            base,
            configs: runs,
            strategies: &strategies,
            skipped: &skipped,
            seeds: &seeds,
            fee_cases: &fee_names,
        },
        &out.rows,
    );
    let write = |name: &str, body: String| std::fs::write(a.out.join(name), body);
    if let Err(e) = std::fs::create_dir_all(&a.out)
        .and_then(|_| write("results.csv", results_csv(base, &out.rows)))
        .and_then(|_| write("summary.md", summary.clone()))
        .and_then(|_| write("latency.csv", latency_csv(&out)))
    {
        eprintln!("error: cannot write {}: {e}", a.out.display());
        return ExitCode::from(1);
    }
    print!("\n{summary}");
    let timeouts = out.rows.iter().filter(|r| r.env.warmup_timeout).count();
    if timeouts > 0 {
        println!("\nwarmup_timeout in {timeouts} runs (MM started on priors)");
    }
    println!(
        "\n{} runs on {} threads in {elapsed:.1} s -> {}/{{results.csv,summary.md,latency.csv}}",
        out.rows.len(),
        thread_count(base.bench.threads),
        a.out.display()
    );
    ExitCode::SUCCESS
}

/// Grid-search naive's half-spread on the tuning regimes and TUNING seeds.
fn tune(base: &BaseConfig, runs: &[RunConfig]) -> ExitCode {
    let tuning: Vec<RunConfig> = runs.iter().filter(|r| !r.regime.heldout).cloned().collect();
    let seeds: Vec<u64> = (0..base.bench.n_tune).collect();
    let started = std::time::Instant::now();
    let r = tune_naive(&tuning, &base.naive.tune_grid, &seeds, base.bench.threads);
    println!(
        "naive PnL@V (mean ± 95% CI) on tuning seeds 0..{}, base fees; held-out regime excluded\n",
        base.bench.n_tune
    );
    print!("{}", r.table);
    println!(
        "\nglobal choice (lexicographic: most tuning regimes meeting the obligation, then \
         max mean PnL@V): half-spread = {} (obligation met in {}/{} tuning regimes)",
        r.best, r.regimes_met.0, r.regimes_met.1
    );
    println!(
        "freeze in configs/base.toml: [naive] tuned_half_spread = {:.1}",
        r.best
    );
    if (r.best - base.naive.tuned_half_spread).abs() > 1e-9 {
        println!(
            "NOTE: configured tuned_half_spread = {} differs from the search result",
            base.naive.tuned_half_spread
        );
    }
    println!("{:.1} s", started.elapsed().as_secs_f64());
    ExitCode::SUCCESS
}

/// Pick A–S's single global γ on the tuning regimes and TUNING seeds, with
/// the same lexicographic objective as `tune-naive` (M6 review).
fn tune_as(base: &BaseConfig, runs: &[RunConfig]) -> ExitCode {
    let tuning: Vec<RunConfig> = runs.iter().filter(|r| !r.regime.heldout).cloned().collect();
    let seeds: Vec<u64> = (0..base.bench.n_tune).collect();
    let started = std::time::Instant::now();
    let r = yubi_mm::bench::tune_global(
        &tuning,
        "as",
        "gamma",
        &base.avellaneda.gamma_grid,
        &seeds,
        base.bench.threads,
        |c, g| c.base.avellaneda.gamma = g,
    );
    println!(
        "A–S PnL@V (mean ± 95% CI) on tuning seeds 0..{}, base fees; held-out regime excluded\n",
        base.bench.n_tune
    );
    print!("{}", r.table);
    println!(
        "\nglobal choice (lexicographic: most tuning regimes meeting the obligation, then \
         max mean PnL@V): gamma = {} (obligation met in {}/{} tuning regimes)",
        r.best, r.regimes_met.0, r.regimes_met.1
    );
    println!(
        "freeze in configs/base.toml: [avellaneda] gamma = {}",
        r.best
    );
    if (r.best - base.avellaneda.gamma).abs() > 1e-12 {
        println!(
            "NOTE: configured gamma = {} differs from the search result",
            base.avellaneda.gamma
        );
    }
    println!("{:.1} s", started.elapsed().as_secs_f64());
    ExitCode::SUCCESS
}

/// docs/CALIBRATION.md: naive at h = 1 on tuning seeds 0..50, every regime,
/// plus the two sanity variants. Prints a markdown table.
fn calibrate(runs: &[RunConfig]) -> ExitCode {
    let seeds: Vec<u64> = (0..50).collect();
    let started = std::time::Instant::now();
    println!("naive h = 1, tuning seeds 0..50\n");
    println!("{}", yubi_mm::bench::calibration_header());
    for r in runs {
        let mut c = r.clone();
        c.base.naive.half_spread = 1.0;
        let label = c.regime.name.clone();
        println!("{}", yubi_mm::bench::calibration_row(&label, &c, &seeds, 0));
        if label == "calm" {
            let mut v = c.clone();
            v.regime.traders.informed.count = 0;
            println!(
                "{}",
                yubi_mm::bench::calibration_row("calm, no informed", &v, &seeds, 0)
            );
        }
        if label == "toxic" {
            let mut v = c.clone();
            v.regime.traders.noise.count = 0;
            println!(
                "{}",
                yubi_mm::bench::calibration_row("toxic, informed only", &v, &seeds, 0)
            );
        }
    }
    println!("\n{:.1} s", started.elapsed().as_secs_f64());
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
        "validate" | "bench" | "run" | "replay" | "calibrate" | "tune-naive" | "tune-as" => {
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
                "calibrate" => calibrate(&runs),
                "tune-naive" => tune(&base, &runs),
                "tune-as" => tune_as(&base, &runs),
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
