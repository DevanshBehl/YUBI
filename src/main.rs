//! CLI: `yubi-mm <run|bench|tune-naive|calibrate|replay|validate> [options]`.
//!
//! Argument parsing is hand-rolled to keep the dependency list at the five
//! crates allowed by the spec (§2).

use std::path::PathBuf;
use std::process::ExitCode;
use yubi_mm::bench::{
    fee_schedules, implemented_strategies, latency_csv, latency_md, results_csv, run_bench,
    run_one, summary_md, thread_count, tune_naive, Plan, SummaryInput,
};
use yubi_mm::config::{regime_path, BaseConfig, RunConfig};

const USAGE: &str = "\
usage: yubi-mm <command> [options]

commands:
  validate                 load and validate base.toml and every bench regime
  run                      one session, prints its results row
  bench                    strategies x regimes x eval seeds, base fees
                           -> out/{results.csv,summary.md,latency.csv,latency.md,
                                  report.html,img/{jump,results}.svg}
                           (--full adds the bench.fee_cases sensitivity runs)
  tune-naive               grid-search naive's half-spread on tuning seeds
  tune-as                  pick A–S's global gamma on tuning seeds
  tune-tox                 pick as_tox's (alpha, kappa, pull_threshold) on tuning seeds
  select                   apply the final-agent rule (docs/DISCLOSURES.md) on tuning seeds
  calibrate                environment statistics (docs/CALIBRATION.md)
  replay <file.cmds>       rebuild a fresh engine from a recorded command stream
                           and check its events against the recording (§9)

options:
  --config-dir <dir>       config directory (default: configs)
  --regime <name>          regime for `run` (default: calm)
  --seed <u64>             master seed for `run` (default: 1000)
  --strategy <name>        strategy for `run` (default: bench.default_agent)
  --out <dir>              output directory (default: out)
  --full                   bench: also run every bench.fee_cases schedule
  --record                 run: write the command stream to <out>/run_<seed>.cmds
  --fees-report <file>     bench --full: also write the summary there
                           (docs/RESULTS_FEES.md)
  --competition-report <f> bench --full: also write the competing-MM check
                           there (docs/RESULTS_COMPETITION.md)
";

struct Args {
    command: String,
    positional: Vec<String>,
    config_dir: PathBuf,
    regime: String,
    seed: u64,
    strategy: Option<String>,
    out: PathBuf,
    full: bool,
    fees_report: Option<PathBuf>,
    competition_report: Option<PathBuf>,
    record: bool,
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
        strategy: None,
        out: PathBuf::from("out"),
        full: false,
        fees_report: None,
        competition_report: None,
        record: false,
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
            "--strategy" => a.strategy = Some(value("--strategy")?),
            "--out" => a.out = value("--out")?.into(),
            "--full" => a.full = true,
            "--record" => a.record = true,
            "--fees-report" => a.fees_report = Some(value("--fees-report")?.into()),
            "--competition-report" => {
                a.competition_report = Some(value("--competition-report")?.into())
            }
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
    let (strategies, skipped) = implemented_strategies(base, a.full);
    // Default (`make run`): base fees only. `--full` (`make bench-full`) adds
    // the fee-sensitivity cases (M7 review).
    let fees = match fee_schedules(base) {
        Ok(mut f) => {
            if !a.full {
                f.truncate(1);
            }
            f
        }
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
        .and_then(|_| {
            write(
                "latency.md",
                latency_md(&out, thread_count(base.bench.threads)),
            )
        })
    {
        eprintln!("error: cannot write {}: {e}", a.out.display());
        return ExitCode::from(1);
    }
    // Competing-MM check (bench-full only), before the report so it can show it.
    let comp = if a.full {
        let started = std::time::Instant::now();
        let comp = yubi_mm::bench::run_competition(base, runs, &seeds, base.bench.threads);
        let md = yubi_mm::bench::competition_md(&comp);
        let mut res = std::fs::create_dir_all(&a.out)
            .and_then(|_| std::fs::write(a.out.join("competition.md"), &md));
        if let (Ok(()), Some(p)) = (&res, &a.competition_report) {
            res = std::fs::write(p, &md);
        }
        if let Err(e) = res {
            eprintln!("error: cannot write the competition report: {e}");
            return ExitCode::from(1);
        }
        println!(
            "competing-MM check: {} paired sessions in {:.1} s -> {}/competition.md",
            2 * runs.len() * seeds.len(),
            started.elapsed().as_secs_f64(),
            a.out.display()
        );
        Some(comp)
    } else {
        None
    };
    // The report always covers the default bench (`bench.strategies`, base
    // fees), so `make run` and `make bench-full` show identical numbers; the
    // full run adds the competing-MM section.
    let default_rows: Vec<yubi_mm::metrics::RunResult> = out
        .rows
        .iter()
        .filter(|r| r.id.fee_case == "base" && base.bench.strategies.contains(&r.id.strategy))
        .cloned()
        .collect();
    let default_summary = if a.full {
        summary_md(
            &SummaryInput {
                base,
                configs: runs,
                strategies: &base.bench.strategies,
                skipped: &[],
                seeds: &seeds,
                fee_cases: &fee_names[..1],
            },
            &default_rows,
        )
    } else {
        summary.clone()
    };
    // report.html + standalone charts (final round).
    match yubi_mm::report::build(base, runs, &default_rows, &default_summary, comp.as_ref()) {
        Ok(rep) => {
            let img = a.out.join("img");
            let res = std::fs::create_dir_all(&img)
                .and_then(|_| write("report.html", rep.html))
                .and_then(|_| {
                    rep.images
                        .iter()
                        .try_for_each(|(n, svg)| std::fs::write(img.join(n), svg))
                });
            if let Err(e) = res {
                eprintln!("error: cannot write the report: {e}");
                return ExitCode::from(1);
            }
        }
        Err(e) => {
            eprintln!("error: report: {e}");
            return ExitCode::from(1);
        }
    }
    if let Some(path) = &a.fees_report {
        if !a.full {
            eprintln!("error: --fees-report needs --full");
            return ExitCode::from(1);
        }
        let body = format!(
            "# Fee sensitivity (`make bench-full`)\n\nGenerated by `yubi-mm bench --full`; \
             do not edit by hand. `make run` reports the base fee case only.\n\n{}",
            summary.trim_start_matches("# Bench summary\n")
        );
        if let Err(e) = std::fs::write(path, body) {
            eprintln!("error: cannot write {}: {e}", path.display());
            return ExitCode::from(1);
        }
    }
    print!("\n{summary}");
    let timeouts = out.rows.iter().filter(|r| r.env.warmup_timeout).count();
    if timeouts > 0 {
        println!("\nwarmup_timeout in {timeouts} runs (MM started on priors)");
    }
    println!(
        "\n{} runs on {} threads in {elapsed:.1} s -> {}/{{results.csv,summary.md,latency.csv,latency.md,report.html,img/}}",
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
        "naive PnL@V (mean ± 95% CI) on tuning seeds 0–{}, base fees; held-out regime excluded\n",
        base.bench.n_tune - 1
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
    // Pre-declared rule (M7 review): while the optimum sits at the lower edge
    // of the grid, add the next decade down (γ_min / 10) and search again, on
    // the TUNING seeds only, at most MAX_EXTENSIONS times.
    const MAX_EXTENSIONS: usize = 6;
    let tuning: Vec<RunConfig> = runs.iter().filter(|r| !r.regime.heldout).cloned().collect();
    let seeds: Vec<u64> = (0..base.bench.n_tune).collect();
    let started = std::time::Instant::now();
    let mut grid = base.avellaneda.gamma_grid.clone();
    grid.sort_by(f64::total_cmp);
    let mut extensions = Vec::new();
    let r = loop {
        let r = yubi_mm::bench::tune_global(
            &tuning,
            "as",
            "gamma",
            &grid,
            &seeds,
            base.bench.threads,
            |c, g| c.base.avellaneda.gamma = g,
        );
        let lo = grid[0];
        if r.best == lo && extensions.len() < MAX_EXTENSIONS {
            println!(
                "optimum at the lower grid edge (gamma = {lo:e}): extending to {:e}",
                lo / 10.0
            );
            extensions.push(lo / 10.0);
            grid.insert(0, lo / 10.0);
            continue;
        }
        break r;
    };
    println!(
        "\nA–S PnL@V (mean ± 95% CI) on tuning seeds 0–{}, base fees; held-out regime excluded\n",
        base.bench.n_tune - 1
    );
    print!("{}", r.table);
    println!(
        "\nglobal choice (lexicographic: most tuning regimes meeting the obligation, then \
         max mean PnL@V): gamma = {} (obligation met in {}/{} tuning regimes)",
        r.best, r.regimes_met.0, r.regimes_met.1
    );
    if r.best == grid[0] {
        println!(
            "WARNING: still at the lower edge after {MAX_EXTENSIONS} extensions; \
             compare with as_gamma0 (the gamma -> 0 limit)"
        );
    }
    println!(
        "grid extensions (tuning seeds only): {}",
        if extensions.is_empty() {
            "none".to_string()
        } else {
            extensions
                .iter()
                .map(|g| format!("{g:e}"))
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    // Implied inventory skew at mid-session, γ·σ²·τ, with σ² = σ² + λ_j·σ_j²
    // (diffusion plus jumps) from each regime's config.
    let s = &base.sim;
    let flatten_start = s.close_step - s.flatten_window;
    let tau_mid = (flatten_start - s.open_step) as f64 / 2.0 * s.dt;
    println!("\nimplied skew at mid-session (tau = {tau_mid:.0} s), ticks per lot of inventory:");
    for c in &tuning {
        let f = &c.regime.fundamental;
        let sigma = (f.sigma.powi(2) + f.jump_rate * f.jump_sigma.powi(2)).sqrt();
        println!(
            "  {:<10} sigma_eff = {sigma:.2}: {:.4} ticks/lot (x quote_size {} = {:.3} ticks)",
            c.regime.name,
            yubi_mm::agent::avellaneda::skew_per_lot(r.best, sigma, tau_mid),
            base.mm.quote_size,
            yubi_mm::agent::avellaneda::skew_per_lot(r.best, sigma, tau_mid)
                * base.mm.quote_size as f64
        );
    }
    println!(
        "freeze in configs/base.toml: [avellaneda] gamma = {}",
        r.best
    );
    if (r.best - base.avellaneda.gamma).abs() > 1e-15 {
        println!(
            "NOTE: configured gamma = {} differs from the search result",
            base.avellaneda.gamma
        );
    }
    println!("{:.1} s", started.elapsed().as_secs_f64());
    ExitCode::SUCCESS
}

/// (α, κ, pull_threshold) for `tune-tox`.
struct ToxPoint(f64, f64, f64);

impl std::fmt::Display for ToxPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "α {} κ {} pull {}", self.0, self.1, self.2)
    }
}

/// Toxicity layer (§5.5, M9): grid-search α, κ and pull_threshold for
/// `as_tox` over the pre-declared product grid, tuning regimes and seeds
/// only, lexicographic objective; γ stays frozen.
fn tune_tox(base: &BaseConfig, runs: &[RunConfig]) -> ExitCode {
    let tuning: Vec<RunConfig> = runs.iter().filter(|r| !r.regime.heldout).cloned().collect();
    let seeds: Vec<u64> = (0..base.bench.n_tune).collect();
    let t = &base.toxicity;
    let mut grid = Vec::new();
    for &a in &t.alpha_grid {
        for &k in &t.kappa_grid {
            for &p in &t.pull_grid {
                grid.push(ToxPoint(a, k, p));
            }
        }
    }
    let started = std::time::Instant::now();
    let r = yubi_mm::bench::tune_points(
        &tuning,
        "as_tox",
        "(alpha, kappa, pull)",
        &grid,
        &seeds,
        base.bench.threads,
        |c, p| {
            c.base.toxicity.alpha = p.0;
            c.base.toxicity.kappa = p.1;
            c.base.toxicity.pull_threshold = p.2;
        },
    );
    println!(
        "as_tox PnL@V (mean ± 95% CI) on tuning seeds 0–{}, base fees, gamma = {} (frozen); \
         held-out regime excluded\n",
        base.bench.n_tune - 1,
        base.avellaneda.gamma
    );
    print!("{}", r.table);
    let b = &grid[r.best];
    println!(
        "\nglobal choice (lexicographic: most tuning regimes meeting the obligation, then \
         max mean PnL@V): {b} (obligation met in {}/{} tuning regimes)",
        r.regimes_met.0, r.regimes_met.1
    );
    let edge = |x: f64, g: &[f64]| {
        let (lo, hi) = (
            g.iter().copied().fold(f64::INFINITY, f64::min),
            g.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        );
        if x == lo || x == hi {
            " (grid edge)"
        } else {
            ""
        }
    };
    println!(
        "edges: alpha {}{}, kappa {}{}, pull {}{}",
        b.0,
        edge(b.0, &t.alpha_grid),
        b.1,
        edge(b.1, &t.kappa_grid),
        b.2,
        edge(b.2, &t.pull_grid)
    );
    println!(
        "freeze in configs/base.toml: [toxicity] alpha = {}, kappa = {}, pull_threshold = {}",
        b.0, b.1, b.2
    );
    println!("{:.1} s", started.elapsed().as_secs_f64());
    ExitCode::SUCCESS
}

/// `select` row: (candidate, regime, seed, PnL@V, obligation met, spread/size test met).
type SelRow = (usize, usize, u64, f64, bool, bool);

/// Final agent selection (docs/DISCLOSURES.md). Tuning seeds and regimes, base
/// fees. Prints the original rule (≥ `obligation.min_met_rate` in every
/// regime) for the record, and applies the amended rule (post-eval,
/// conservative):
/// eligible = obligation met in ≥ `select_min_met` of runs in every regime,
/// OR governed AND the spread/size test passes in ≥ `select_min_met` of runs
/// in every regime; rank by mean paired ΔPnL@V vs `bench.baseline`; if the
/// winner is not governed, `select_fallback`.
fn select(base: &BaseConfig, runs: &[RunConfig]) -> ExitCode {
    let tuning: Vec<RunConfig> = runs.iter().filter(|r| !r.regime.heldout).cloned().collect();
    let seeds: Vec<u64> = (0..base.bench.n_tune).collect();
    let b = &base.bench;
    let cands = &b.select_candidates;
    let baseline = &b.baseline;
    let started = std::time::Instant::now();
    let mut jobs = Vec::new();
    for (ci, c) in cands.iter().enumerate() {
        for (ri, rc) in tuning.iter().enumerate() {
            for &s in &seeds {
                jobs.push((ci, c.clone(), ri, rc, s));
            }
        }
    }
    // (candidate, regime, seed, PnL@V, obligation met, spread/size test met)
    let rows = yubi_mm::bench::par_map(&jobs, b.threads, |(ci, c, ri, rc, s)| {
        let r = run_one(rc, c, *s).expect("valid config");
        let rules_ok = r.size_fail_pct + r.spread_fail_pct <= b.select_rule_fail_pct;
        (*ci, *ri, *s, r.pnl_v, r.obligation_met, rules_ok)
    });
    let bi = cands.iter().position(|c| c == baseline).expect("validated");
    let series = |ci: usize, ri: usize| -> Vec<(u64, f64)> {
        rows.iter()
            .filter(|r| r.0 == ci && r.1 == ri)
            .map(|r| (r.2, r.3))
            .collect()
    };
    let rate = |ci: usize, ri: usize, f: fn(&SelRow) -> bool| {
        let g: Vec<_> = rows.iter().filter(|r| r.0 == ci && r.1 == ri).collect();
        g.iter().filter(|r| f(r)).count() as f64 / g.len() as f64
    };
    let orig_min = base.obligation.min_met_rate;
    print!("| strategy |");
    for rc in &tuning {
        print!(" {} ΔPnL@V (t), met, spread/size ok |", rc.regime.name);
    }
    println!(
        " mean Δ | original rule (≥ {:.0}%) | amended rule |",
        100.0 * orig_min
    );
    println!("|---|{}---|---|---|", "---|".repeat(tuning.len()));
    let mut best_orig: Option<(usize, f64)> = None;
    let mut best: Option<(usize, f64, &str)> = None;
    for (ci, cand) in cands.iter().enumerate() {
        let governed = b.governed.contains(cand);
        let (mut sum, mut orig, mut a, mut bb) = (0.0, true, true, governed);
        print!("| {cand} |");
        for ri in 0..tuning.len() {
            let p = yubi_mm::bench::paired(&series(ci, ri), &series(bi, ri));
            let met = rate(ci, ri, |r| r.4);
            let ok = rate(ci, ri, |r| r.5);
            orig &= met >= orig_min;
            a &= met >= b.select_min_met;
            bb &= ok >= b.select_min_met;
            sum += p.diff.mean;
            print!(
                " {:+.0} ({:+.1}), {:.0}%, {:.0}% |",
                p.diff.mean,
                p.t,
                100.0 * met,
                100.0 * ok
            );
        }
        let mean = sum / tuning.len() as f64;
        let why = match (a, bb) {
            (true, _) => "eligible (a)",
            (false, true) => "eligible (b)",
            _ => "**no**",
        };
        println!(
            " {mean:+.0} | {} | {why} |",
            if orig { "yes" } else { "no" }
        );
        if orig && best_orig.is_none_or(|(_, x)| mean > x) {
            best_orig = Some((ci, mean));
        }
        if (a || bb) && best.is_none_or(|(_, x, _)| mean > x) {
            best = Some((ci, mean, why));
        }
    }
    if let Some((ci, m)) = best_orig {
        println!("\noriginal rule (record only): {} ({m:+.0})", cands[ci]);
    }
    let Some((ci, mean, why)) = best else {
        eprintln!("no candidate is eligible under the amended rule");
        return ExitCode::from(1);
    };
    let winner = &cands[ci];
    let chosen = if b.governed.contains(winner) {
        winner.clone()
    } else {
        b.select_fallback.clone()
    };
    println!(
        "amended rule: top eligible {winner} ({why}, mean paired ΔPnL@V vs {baseline} {mean:+.0}); \
         {}",
        if &chosen == winner {
            "it is governed, so it is the submitted agent".to_string()
        } else {
            format!("not governed, so the pre-declared fallback applies: {chosen}")
        }
    );
    println!(
        "freeze in configs/base.toml: [bench] default_agent = \"{chosen}\" (and put it in bench.strategies)"
    );
    println!("{:.1} s", started.elapsed().as_secs_f64());
    ExitCode::SUCCESS
}

/// `replay <file.cmds>` (§9): rebuild a fresh engine from the recorded
/// stream and check the event count and digest against the recording.
fn replay_cmd(a: &Args) -> ExitCode {
    let [path] = a.positional.as_slice() else {
        eprintln!("usage: yubi-mm replay <file.cmds>");
        return ExitCode::from(2);
    };
    let started = std::time::Instant::now();
    let result = std::fs::read_to_string(path)
        .map_err(|e| format!("reading {path}: {e}"))
        .and_then(|t| yubi_mm::replay::parse_cmds(&t))
        .and_then(|f| yubi_mm::replay::verify(&f).map(|d| (f.commands.len(), d)));
    match result {
        Ok((n, d)) => {
            println!(
                "replay OK: {n} commands -> {} events, fnv1a64={:016x} (identical to the \
                 recording) in {:.2} s",
                d.count,
                d.hash,
                started.elapsed().as_secs_f64()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("replay FAILED: {e}");
            ExitCode::from(1)
        }
    }
}

/// docs/CALIBRATION.md: naive at h = 1 on tuning seeds 0–49, every regime,
/// plus the two sanity variants. Prints a markdown table.
fn calibrate(runs: &[RunConfig]) -> ExitCode {
    let seeds: Vec<u64> = (0..50).collect();
    let started = std::time::Instant::now();
    println!("naive h = 1, tuning seeds 0–49\n");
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
    let strategy = a
        .strategy
        .as_deref()
        .unwrap_or(&cfg.base.bench.default_agent);
    let fees = yubi_mm::ledger::Fees::from_config(&cfg.base.ledger);
    let id = yubi_mm::metrics::RunId {
        strategy: strategy.to_string(),
        regime: cfg.regime.name.clone(),
        seed: a.seed,
        fee_case: "base".into(),
    };
    let out = yubi_mm::sim::Simulation::new(&cfg, strategy, a.seed, fees).map(|sim| {
        if a.record {
            sim.record().run(id)
        } else {
            sim.run(id)
        }
    });
    match out {
        Ok(o) => {
            let r = o.result;
            if let Some(rec) = o.recording {
                let path = a.out.join(format!("run_{}.cmds", a.seed));
                let text = rec.to_text(
                    &format!(
                        "strategy={strategy} regime={} seed={} fee_case=base",
                        cfg.regime.name, a.seed
                    ),
                    &yubi_mm::engine::EngineParams::from_config(&cfg.base.engine),
                );
                if let Err(e) =
                    std::fs::create_dir_all(&a.out).and_then(|_| std::fs::write(&path, text))
                {
                    eprintln!("error: writing {}: {e}", path.display());
                    return ExitCode::from(1);
                }
                eprintln!(
                    "recorded {} commands, {} -> {}",
                    rec.commands.len(),
                    rec.digest.trailer().trim_start_matches("# "),
                    path.display()
                );
            }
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
    if a.command == "replay" {
        return replay_cmd(&a);
    }
    let (base, runs) = match validate_all(&a) {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(1);
        }
    };
    match a.command.as_str() {
        "validate" | "bench" | "run" | "calibrate" | "tune-naive" | "tune-as" | "tune-tox"
        | "select" => {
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
                "bench plan: {} strategies x {} regimes x {} eval seeds ({}–{}), base fees \
                 (bench --full: {} fee schedules)",
                base.bench.strategies.len(),
                runs.len(),
                base.bench.n_eval,
                base.bench.eval_seed_start,
                base.bench.eval_seed_start + base.bench.n_eval - 1,
                1 + base.bench.fee_cases.len()
            );
            match a.command.as_str() {
                "validate" => ExitCode::SUCCESS,
                "bench" => bench(&a, &base, &runs),
                "run" => run_once(&a),
                "calibrate" => calibrate(&runs),
                "tune-naive" => tune(&base, &runs),
                "tune-as" => tune_as(&base, &runs),
                "tune-tox" => tune_tox(&base, &runs),
                "select" => select(&base, &runs),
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
