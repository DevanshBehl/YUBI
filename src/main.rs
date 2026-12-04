//! CLI: `yubi-mm <run|bench|replay|validate> [options]`.
//!
//! Argument parsing is hand-rolled to keep the dependency list at the five
//! crates allowed by the spec (§2).

use std::path::PathBuf;
use std::process::ExitCode;
use yubi_mm::config::{regime_path, BaseConfig, RunConfig};

const USAGE: &str = "\
usage: yubi-mm <command> [options]

commands:
  validate                 load and validate base.toml and every bench regime
  run                      one session (milestone 4)
  bench                    seeds x regimes x strategies (milestone 5)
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
            if a.command != "validate" {
                // Keep the flags referenced until the subcommands land.
                let _ = (&a.positional, &a.regime, a.seed, &a.strategy, &a.out);
                println!("`{}` is not implemented yet (see spec §12)", a.command);
            }
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("error: unknown command {other:?}\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
