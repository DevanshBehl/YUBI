//! Benchmark harness (spec §8).
//!
//! `bench` runs strategies × regimes × eval seeds × fee schedules on
//! `std::thread::scope` workers. Results are sorted by `(strategy, regime,
//! seed, fee_case)` before anything is written, so output never depends on
//! thread scheduling. Outputs:
//! * `results.csv`: one row per run (deterministic);
//! * `summary.md`: mean ± 95% CI (t-distribution) per metric, and paired
//!   differences vs `bench.baseline` on the same seed (paired t, win rate),
//!   per fee case, with the held-out regime in its own section;
//! * `latency.csv`: MM decision latency per run (wall clock, not
//!   deterministic, so kept out of `results.csv`).
//!
//! `tune-naive` grid-searches the naive half-spread on tuning seeds only.

use crate::agent::build_strategy;
use crate::config::{BaseConfig, RunConfig};
use crate::ledger::Fees;
use crate::metrics::{csv_header, LatencyStats, RunId, RunResult};
use crate::sim::{SessionOutput, Simulation};
use std::fmt::Write as _;

// ---------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------

/// One session with an explicit fee schedule.
pub fn run_session(
    cfg: &RunConfig,
    strategy: &str,
    seed: u64,
    fee_case: &str,
    fees: Fees,
) -> Result<SessionOutput, String> {
    let sim = Simulation::new(cfg, strategy, seed, fees)?;
    Ok(sim.run(RunId {
        strategy: strategy.to_string(),
        regime: cfg.regime.name.clone(),
        seed,
        fee_case: fee_case.to_string(),
    }))
}

/// One session with the base fee schedule.
pub fn run_one(cfg: &RunConfig, strategy: &str, seed: u64) -> Result<RunResult, String> {
    let fees = Fees::from_config(&cfg.base.ledger);
    Ok(run_session(cfg, strategy, seed, "base", fees)?.result)
}

/// `threads = 0` means `available_parallelism`.
pub fn thread_count(threads: usize) -> usize {
    if threads > 0 {
        threads
    } else {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    }
}

/// Map `f` over `items` on scoped threads; results keep the input order, so
/// the output never depends on scheduling.
pub fn par_map<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    let next = AtomicUsize::new(0);
    let out: Mutex<Vec<Option<R>>> = Mutex::new((0..items.len()).map(|_| None).collect());
    std::thread::scope(|sc| {
        for _ in 0..thread_count(threads).min(items.len().max(1)) {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(i) else { break };
                let r = f(item);
                out.lock().unwrap()[i] = Some(r);
            });
        }
    });
    out.into_inner()
        .unwrap()
        .into_iter()
        .map(|r| r.expect("every item processed"))
        .collect()
}

/// `("base", [ledger])` then every `bench.fee_cases` entry.
pub fn fee_schedules(base: &BaseConfig) -> Result<Vec<(String, Fees)>, String> {
    let mut v = vec![("base".to_string(), Fees::from_config(&base.ledger))];
    for fc in &base.bench.fee_cases {
        let tenth = |bps: f64| {
            crate::config::fee_tenth_bps(bps)
                .ok_or_else(|| format!("fee case {}: {bps} bps is not a multiple of 0.1", fc.name))
        };
        let fees = Fees::new(tenth(fc.maker_fee_bps)?, tenth(fc.taker_fee_bps)?)?;
        v.push((fc.name.clone(), fees));
    }
    Ok(v)
}

pub struct Plan<'a> {
    pub configs: &'a [RunConfig],
    pub strategies: Vec<String>,
    pub seeds: Vec<u64>,
    pub fee_schedules: Vec<(String, Fees)>,
    pub threads: usize,
}

pub struct BenchOutput {
    /// Sorted by `RunId`.
    pub rows: Vec<RunResult>,
    /// Same order as `rows`.
    pub latency: Vec<LatencyStats>,
}

pub fn run_bench(plan: &Plan) -> Result<BenchOutput, String> {
    struct Job<'a> {
        cfg: &'a RunConfig,
        strategy: &'a str,
        seed: u64,
        fee_case: &'a str,
        fees: Fees,
    }
    let mut jobs = Vec::new();
    for cfg in plan.configs {
        for strategy in &plan.strategies {
            for &seed in &plan.seeds {
                for (fee_case, fees) in &plan.fee_schedules {
                    jobs.push(Job {
                        cfg,
                        strategy,
                        seed,
                        fee_case,
                        fees: *fees,
                    });
                }
            }
        }
    }
    let outs = par_map(&jobs, plan.threads, |j| {
        run_session(j.cfg, j.strategy, j.seed, j.fee_case, j.fees)
    });
    let mut pairs = Vec::with_capacity(outs.len());
    for o in outs {
        let o = o?;
        pairs.push((o.result, o.latency));
    }
    pairs.sort_by(|a, b| a.0.id.cmp(&b.0.id));
    let (rows, latency) = pairs.into_iter().unzip();
    Ok(BenchOutput { rows, latency })
}

/// Strategies from `bench.strategies` that exist yet, and those skipped.
/// The strategies a bench runs (`full`: plus `bench.full_strategies`), split
/// into implemented and not-yet-implemented.
pub fn implemented_strategies(base: &BaseConfig, full: bool) -> (Vec<String>, Vec<String>) {
    let extra: &[String] = if full {
        &base.bench.full_strategies
    } else {
        &[]
    };
    base.bench
        .strategies
        .iter()
        .chain(extra)
        .cloned()
        .partition(|s| build_strategy(s, base).is_ok())
}

// ---------------------------------------------------------------------------
// Output files
// ---------------------------------------------------------------------------

pub fn results_csv(base: &BaseConfig, rows: &[RunResult]) -> String {
    let mut s = csv_header(&base.sim.markout_horizons);
    s.push('\n');
    for r in rows {
        s.push_str(&r.csv_row());
        s.push('\n');
    }
    s
}

pub fn latency_csv(out: &BenchOutput) -> String {
    let mut s = String::from("strategy,regime,seed,fee_case,calls,p50_ns,p99_ns,max_ns\n");
    for (r, l) in out.rows.iter().zip(&out.latency) {
        let _ = writeln!(
            s,
            "{},{},{},{},{},{},{},{}",
            r.id.strategy,
            r.id.regime,
            r.id.seed,
            r.id.fee_case,
            l.calls,
            l.p50_ns,
            l.p99_ns,
            l.max_ns
        );
    }
    s
}

/// Decision-latency report (spec §8, M10): per strategy, over its runs
/// (base fee case), the median of per-run p50, the median and max of per-run
/// p99, and the overall max of `Agent::on_step` wall-clock time. Wall-clock,
/// so not deterministic: kept out of results.csv and summary.md.
pub fn latency_md(out: &BenchOutput, threads: usize) -> String {
    let mut s = format!(
        "# Strategy decision latency\n\n\
         Wall-clock time of each `Agent::on_step` call (`std::time::Instant`, \
         inside the simulator loop), base fee case, {} runs on {threads} threads. \
         Per-run percentiles, then summarised over runs: pooled percentiles are \
         not recoverable from per-run ones. Not deterministic: machine-dependent.\n\n\
         | strategy | runs | calls | median p50 (µs) | median p99 (µs) | max p99 (µs) | max (µs) |\n\
         |---|---|---|---|---|---|---|\n",
        out.rows.iter().filter(|r| r.id.fee_case == "base").count()
    );
    let mut names: Vec<&str> = out.rows.iter().map(|r| r.id.strategy.as_str()).collect();
    names.dedup();
    names.sort_unstable();
    names.dedup();
    let med = |mut v: Vec<u64>| -> f64 {
        v.sort_unstable();
        if v.is_empty() {
            f64::NAN
        } else {
            v[v.len() / 2] as f64 / 1e3
        }
    };
    for name in names {
        let ls: Vec<&LatencyStats> = out
            .rows
            .iter()
            .zip(&out.latency)
            .filter(|(r, _)| r.id.strategy == name && r.id.fee_case == "base")
            .map(|(_, l)| l)
            .collect();
        let _ = writeln!(
            s,
            "| {} | {} | {} | {:.2} | {:.2} | {:.2} | {:.2} |",
            crate::agent::display_with_id(name),
            ls.len(),
            ls.iter().map(|l| l.calls).sum::<u64>(),
            med(ls.iter().map(|l| l.p50_ns).collect()),
            med(ls.iter().map(|l| l.p99_ns).collect()),
            ls.iter().map(|l| l.p99_ns).max().unwrap_or(0) as f64 / 1e3,
            ls.iter().map(|l| l.max_ns).max().unwrap_or(0) as f64 / 1e3,
        );
    }
    s
}

/// Competing market makers (bench-full only, late robustness check):
/// `bench.default_agent` in the same market as `bench.competitors`, eval
/// seeds, base fees, every regime; paired against its single-MM run.
/// One shared-market session and its single-MM twin (same seed).
pub struct CompRow {
    pub regime: String,
    pub heldout: bool,
    pub seed: u64,
    /// The default agent alone (the ordinary bench run).
    pub single: RunResult,
    /// The default agent with the competitors in the same market.
    pub multi: RunResult,
    /// The competitors' results in that market (`bench.competitors` order).
    pub comps: Vec<crate::sim::CompetitorResult>,
}

/// The competing-MM check (late robustness check, `make bench-full`).
pub struct Competition {
    pub agent: String,
    pub competitors: Vec<String>,
    pub seeds: Vec<u64>,
    pub horizons: Vec<u64>,
    /// Regimes in config order: `(name, held-out)`.
    pub regimes: Vec<(String, bool)>,
    pub rows: Vec<CompRow>,
}

/// Per-regime head-to-head numbers for one MM in the shared market.
pub struct MmLine {
    pub strategy: String,
    pub pnl_v: Ci,
    /// Share of all MM volume in the shared market (0–1).
    pub share: f64,
    pub markout_v: Vec<f64>,
}

impl Competition {
    pub fn regime_rows(&self, regime: &str) -> Vec<&CompRow> {
        self.rows.iter().filter(|r| r.regime == regime).collect()
    }

    /// `(seed, PnL at V)` of `strategy` in the shared market.
    pub fn pnl_series(&self, regime: &str, strategy: &str) -> Vec<(u64, f64)> {
        self.regime_rows(regime)
            .iter()
            .map(|r| {
                let v = if strategy == self.agent {
                    r.multi.pnl_v
                } else {
                    r.comps
                        .iter()
                        .find(|c| c.strategy == strategy)
                        .map_or(f64::NAN, |c| c.pnl_v)
                };
                (r.seed, v)
            })
            .collect()
    }

    /// Every MM's line in the shared market (agent first).
    pub fn lines(&self, regime: &str) -> Vec<MmLine> {
        let g = self.regime_rows(regime);
        let total: Vec<f64> = g
            .iter()
            .map(|r| {
                (r.multi.maker_qty + r.multi.taker_qty) as f64
                    + r.comps.iter().map(|c| c.qty as f64).sum::<f64>()
            })
            .collect();
        let mean_share = |own: &dyn Fn(&CompRow) -> f64| -> f64 {
            let xs: Vec<f64> = g
                .iter()
                .zip(&total)
                .filter(|(_, t)| **t > 0.0)
                .map(|(r, t)| own(r) / t)
                .collect();
            xs.iter().sum::<f64>() / xs.len().max(1) as f64
        };
        let mean_mk = |f: &dyn Fn(&CompRow) -> f64| -> f64 {
            let xs: Vec<f64> = g.iter().map(|r| f(r)).filter(|x| x.is_finite()).collect();
            xs.iter().sum::<f64>() / xs.len().max(1) as f64
        };
        let mut out = vec![MmLine {
            strategy: self.agent.clone(),
            pnl_v: Ci::of(g.iter().map(|r| r.multi.pnl_v)),
            share: mean_share(&|r| (r.multi.maker_qty + r.multi.taker_qty) as f64),
            markout_v: (0..self.horizons.len())
                .map(|k| mean_mk(&|r| r.multi.markout_v[k]))
                .collect(),
        }];
        for (j, c) in self.competitors.iter().enumerate() {
            out.push(MmLine {
                strategy: c.clone(),
                pnl_v: Ci::of(g.iter().map(|r| r.comps[j].pnl_v)),
                share: mean_share(&|r| r.comps[j].qty as f64),
                markout_v: (0..self.horizons.len())
                    .map(|k| mean_mk(&|r| r.comps[j].markout_v[k]))
                    .collect(),
            });
        }
        out
    }

    /// Agent − `other` in the shared market, paired by seed.
    pub fn head_to_head(&self, regime: &str, other: &str) -> Paired {
        paired(
            &self.pnl_series(regime, &self.agent),
            &self.pnl_series(regime, other),
        )
    }
}

/// Run the competing-MM check: for every regime and seed, the default agent
/// alone and with `bench.competitors` in the same market.
pub fn run_competition(
    base: &BaseConfig,
    runs: &[RunConfig],
    seeds: &[u64],
    threads: usize,
) -> Competition {
    let agent = &base.bench.default_agent;
    let comps = &base.bench.competitors;
    let mut jobs = Vec::new();
    for rc in runs {
        for &s in seeds {
            jobs.push((rc, s));
        }
    }
    let rows = par_map(&jobs, threads, |&(rc, seed)| {
        let fees = Fees::from_config(&rc.base.ledger);
        let id = RunId {
            strategy: agent.clone(),
            regime: rc.regime.name.clone(),
            seed,
            fee_case: "base".into(),
        };
        let single = Simulation::new(rc, agent, seed, fees)
            .expect("valid config")
            .run(id.clone())
            .result;
        let mut sim = Simulation::new(rc, agent, seed, fees).expect("valid config");
        for c in comps {
            sim.add_competitor(build_strategy(c, &rc.base).expect("validated"));
        }
        let out = sim.run(id);
        CompRow {
            regime: rc.regime.name.clone(),
            heldout: rc.regime.heldout,
            seed,
            single,
            multi: out.result,
            comps: out.competitors,
        }
    });
    Competition {
        agent: agent.clone(),
        competitors: comps.clone(),
        seeds: seeds.to_vec(),
        horizons: base.sim.markout_horizons.clone(),
        regimes: runs
            .iter()
            .map(|r| (r.regime.name.clone(), r.regime.heldout))
            .collect(),
        rows,
    }
}

fn steps(n: u64) -> String {
    format!("{n} step{}", if n == 1 { "" } else { "s" })
}

/// `docs/RESULTS_COMPETITION.md`.
pub fn competition_md(c: &Competition) -> String {
    use crate::agent::{display_name, display_with_id};
    let agent = &c.agent;
    let h = &c.horizons;
    let regime_label = |name: &str, held: bool| {
        if held {
            format!("**{name}** (held-out)")
        } else {
            name.to_string()
        }
    };
    let mut o = format!(
        "# Competing market makers (late robustness check, `make bench-full`)\n\n\
         Generated by `yubi-mm bench --full`; do not edit by hand. Added in the final \
         round, after the agent was selected; nothing was tuned on it.\n\n\
         MM = market maker. The submitted agent, {}, trades in the same market as {} \
         (each a full MM with its own risk gate and kill switch, same latency and \
         warmup). Eval seeds {}–{}, base fees, 100 seeds per regime. PnL at V = cash + \
         inventory × the hidden true value V at close (ticks·lots); t = paired \
         t-statistic; win = share of seeds where the first-named MM did better.\n\n",
        display_with_id(agent),
        c.competitors
            .iter()
            .map(|x| display_with_id(x))
            .collect::<Vec<_>>()
            .join(" and "),
        c.seeds.first().copied().unwrap_or(0),
        c.seeds.last().copied().unwrap_or(0),
    );

    // 1. Head-to-head inside the shared market.
    let _ = write!(
        o,
        "## Head-to-head in the same shared-market runs\n\n\
         Same sessions, so the same V path, flow and book for every MM; paired by seed.\n\n\
         | regime |"
    );
    for x in &c.competitors {
        let _ = write!(
            o,
            " {} − {} (t, win) |",
            display_name(agent),
            display_name(x)
        );
    }
    o.push_str("\n|---|");
    for _ in &c.competitors {
        o.push_str("---|");
    }
    o.push('\n');
    for (name, held) in &c.regimes {
        let _ = write!(o, "| {} |", regime_label(name, *held));
        for x in &c.competitors {
            let d = c.head_to_head(name, x);
            let _ = write!(
                o,
                " {} ({:+.2}, {:.0}%) |",
                d.diff.fmt(0),
                d.t,
                100.0 * d.win_rate
            );
        }
        o.push('\n');
    }
    let _ = write!(
        o,
        "\n| regime | market maker | PnL at V | share of MM volume |"
    );
    for x in h {
        let _ = write!(o, " markout after {} vs V |", steps(*x));
    }
    o.push_str("\n|---|---|---|---|");
    for _ in h {
        o.push_str("---|");
    }
    o.push('\n');
    for (name, held) in &c.regimes {
        for l in c.lines(name) {
            let _ = write!(
                o,
                "| {} | {} | {} | {:.0}% |",
                regime_label(name, *held),
                display_name(&l.strategy),
                l.pnl_v.fmt(0),
                100.0 * l.share
            );
            for m in &l.markout_v {
                let _ = write!(o, " {m:+.2} |");
            }
            o.push('\n');
        }
    }

    // 2. The agent against its own single-MM run.
    let _ = write!(
        o,
        "\n## {} with competitors vs alone\n\n\
         Paired against the agent's single-MM run of the same seed. The V path and every \
         exogenous trader's random stream are identical; the shuffle order within a step \
         is not (more participants), so this pairing is close but not exact.\n\n\
         | regime | Δ PnL at V vs alone (t, win) | PnL at V alone → competing | \
         obligation met alone → competing | presence % alone → competing |",
        display_name(agent)
    );
    for x in h {
        let _ = write!(o, " markout after {} vs V, alone → competing |", steps(*x));
    }
    o.push_str("\n|---|---|---|---|---|");
    for _ in h {
        o.push_str("---|");
    }
    o.push('\n');
    for (name, held) in &c.regimes {
        let g = c.regime_rows(name);
        let s1: Vec<(u64, f64)> = g.iter().map(|p| (p.seed, p.single.pnl_v)).collect();
        let s2: Vec<(u64, f64)> = g.iter().map(|p| (p.seed, p.multi.pnl_v)).collect();
        let d = paired(&s2, &s1);
        let mean =
            |f: &dyn Fn(&CompRow) -> f64| g.iter().map(|p| f(p)).sum::<f64>() / g.len() as f64;
        let met = |f: &dyn Fn(&CompRow) -> bool| {
            100.0 * g.iter().filter(|p| f(p)).count() as f64 / g.len() as f64
        };
        let _ = write!(
            o,
            "| {} | {} ({:+.2}, {:.0}%) | {:.0} → {:.0} | {:.0}% → {:.0}% | {:.1} → {:.1} |",
            regime_label(name, *held),
            d.diff.fmt(0),
            d.t,
            100.0 * d.win_rate,
            mean(&|p| p.single.pnl_v),
            mean(&|p| p.multi.pnl_v),
            met(&|p| p.single.obligation_met),
            met(&|p| p.multi.obligation_met),
            mean(&|p| p.single.presence_pct),
            mean(&|p| p.multi.presence_pct),
        );
        for k in 0..h.len() {
            let _ = write!(
                o,
                " {:+.2} → {:+.2} |",
                mean(&|p| p.single.markout_v[k]),
                mean(&|p| p.multi.markout_v[k])
            );
        }
        o.push('\n');
    }
    o
}

// ---------------------------------------------------------------------------
// Statistics
// ---------------------------------------------------------------------------

/// Two-sided 95% Student-t quantile `t_{0.975, df}`: exact table for small
/// `df`, Cornish–Fisher expansion beyond (error < 1e-4 for df ≥ 10).
pub fn t975(df: usize) -> f64 {
    const TABLE: [f64; 10] = [
        f64::NAN,
        12.7062,
        4.3027,
        3.1824,
        2.7764,
        2.5706,
        2.4469,
        2.3646,
        2.3060,
        2.2622,
    ];
    if df < TABLE.len() {
        return TABLE[df];
    }
    let z: f64 = 1.959_963_984_540_054;
    let n = df as f64;
    z + (z.powi(3) + z) / (4.0 * n)
        + (5.0 * z.powi(5) + 16.0 * z.powi(3) + 3.0 * z) / (96.0 * n * n)
        + (3.0 * z.powi(7) + 19.0 * z.powi(5) + 17.0 * z.powi(3) - 15.0 * z) / (384.0 * n.powi(3))
}

/// Mean, standard error and t-statistic of `xs`.
pub fn mean_se_t(xs: &[f64]) -> (f64, f64, f64) {
    let n = xs.len() as f64;
    let m = xs.iter().sum::<f64>() / n;
    let sd = (xs.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
    let se = sd / n.sqrt();
    (m, se, m / se)
}

/// Mean ± 95% CI half-width over the non-NaN values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ci {
    pub n: usize,
    pub mean: f64,
    pub half: f64,
}

impl Ci {
    pub fn of(xs: impl Iterator<Item = f64>) -> Ci {
        let v: Vec<f64> = xs.filter(|x| !x.is_nan()).collect();
        match v.len() {
            0 => Ci {
                n: 0,
                mean: f64::NAN,
                half: f64::NAN,
            },
            1 => Ci {
                n: 1,
                mean: v[0],
                half: f64::NAN,
            },
            n => {
                let (m, se, _) = mean_se_t(&v);
                Ci {
                    n,
                    mean: m,
                    half: t975(n - 1) * se,
                }
            }
        }
    }

    fn fmt(&self, prec: usize) -> String {
        if self.mean.is_nan() {
            "–".into()
        } else if self.half.is_nan() {
            format!("{:.*}", prec, self.mean)
        } else {
            format!("{:.*} ± {:.*}", prec, self.mean, prec, self.half)
        }
    }
}

/// Paired difference `strategy − baseline` on the same seeds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Paired {
    pub diff: Ci,
    pub t: f64,
    /// Share of seeds where the strategy beat the baseline (ties count ½).
    pub win_rate: f64,
}

pub fn paired(a: &[(u64, f64)], b: &[(u64, f64)]) -> Paired {
    let d: Vec<f64> = a
        .iter()
        .filter_map(|(s, x)| b.iter().find(|(t, _)| t == s).map(|(_, y)| x - y))
        .filter(|x| !x.is_nan())
        .collect();
    let diff = Ci::of(d.iter().copied());
    let t = if d.len() > 1 {
        mean_se_t(&d).2
    } else {
        f64::NAN
    };
    let wins: f64 = d
        .iter()
        .map(|x| {
            if *x > 0.0 {
                1.0
            } else if *x == 0.0 {
                0.5
            } else {
                0.0
            }
        })
        .sum();
    Paired {
        diff,
        t,
        win_rate: if d.is_empty() {
            f64::NAN
        } else {
            wins / d.len() as f64
        },
    }
}

/// Share of runs that met the §7.1 obligation (NaN for no runs).
pub fn met_rate(rows: &[&RunResult]) -> f64 {
    if rows.is_empty() {
        return f64::NAN;
    }
    rows.iter().filter(|r| r.obligation_met).count() as f64 / rows.len() as f64
}

// ---------------------------------------------------------------------------
// summary.md
// ---------------------------------------------------------------------------

type Metric = (&'static str, usize, fn(&RunResult) -> f64);
/// Shown as "n/a (no gate)" where a strategy has no absolute gate.
const GATE_COLUMN: &str = "% steps gate open";
/// A summary column: name, decimals, extractor.
type Column = (String, usize, Box<dyn Fn(&RunResult) -> f64>);

fn metrics() -> Vec<Metric> {
    vec![
        ("PnL at true value V", 0, |r| r.pnl_v),
        ("PnL at market mid", 0, |r| r.pnl_mark),
        ("Sharpe at V", 2, |r| r.sharpe_v),
        ("spread", 0, |r| r.spread_pnl),
        ("adverse", 0, |r| r.adverse_pnl),
        ("inventory", 0, |r| r.inventory_pnl),
        ("fees", 0, |r| r.fees),
        ("fills", 0, |r| r.fills as f64),
        ("inventory std dev", 1, |r| r.inv_sd),
        ("max drawdown at V", 0, |r| r.max_dd_v),
        ("presence %", 1, |r| r.presence_pct),
        ("own spread (ticks)", 2, |r| r.quoted_spread),
        ("% steps failing size rule", 1, |r| r.size_fail_pct),
        ("% steps spread clamped", 1, |r| r.agent.clamp_pct),
        ("% steps with a side pulled", 1, |r| r.agent.pulled_pct),
        ("toxicity score", 2, |r| r.agent.tox_score_mean),
        (GATE_COLUMN, 1, |r| r.agent.gate_pct),
    ]
}

pub struct SummaryInput<'a> {
    pub base: &'a BaseConfig,
    pub configs: &'a [RunConfig],
    pub strategies: &'a [String],
    pub skipped: &'a [String],
    pub seeds: &'a [u64],
    pub fee_cases: &'a [String],
}

pub fn summary_md(inp: &SummaryInput, rows: &[RunResult]) -> String {
    let base = inp.base;
    let baseline = &base.bench.baseline;
    let horizons = &base.sim.markout_horizons;
    let mut o = String::new();
    let _ = writeln!(o, "# Bench summary\n");
    let _ = writeln!(o, "- {}", base.session_header());
    for l in base.fee_header() {
        // Only the fee cases this bench ran (`make run`: base only).
        if inp
            .fee_cases
            .iter()
            .any(|f| l.starts_with(&format!("fees[{f}]")))
        {
            let _ = writeln!(o, "- {l}");
        }
    }
    let _ = writeln!(
        o,
        "- eval seeds {}–{} (n = {} per cell); tuning seeds 0–{} are never used here",
        inp.seeds[0],
        inp.seeds[inp.seeds.len() - 1],
        inp.seeds.len(),
        base.bench.n_tune - 1
    );
    let _ = writeln!(
        o,
        "- baseline for paired comparisons: {}{}",
        crate::agent::display_with_id(baseline),
        if baseline == "naive_tuned" {
            format!(
                " (half-spread {} ticks, frozen by `tune-naive`)",
                base.naive.tuned_half_spread
            )
        } else {
            String::new()
        }
    );
    let _ = writeln!(
        o,
        "- strategies: {}",
        inp.strategies
            .iter()
            .map(|s| crate::agent::display_with_id(s))
            .collect::<Vec<_>>()
            .join("; ")
    );
    let _ = writeln!(
        o,
        "- MM = market maker; LP = liquidity provider (passive background quoter); \
         bp = basis point (0.01%); A–S = Avellaneda–Stoikov; V = the hidden true value; \
         mid = the visible book's mid-price"
    );
    if !inp.skipped.is_empty() {
        let _ = writeln!(
            o,
            "- not implemented yet, skipped: {}",
            inp.skipped.join(", ")
        );
    }
    let _ = writeln!(
        o,
        "- cells are mean ± 95% confidence interval (t-distribution) over seeds; PnL in \
         tick·lots; PnL at V = spread + adverse selection + inventory − fees; markouts in \
         ticks per lot"
    );
    let ob = &base.obligation;
    let _ = writeln!(
        o,
        "- obligation (§7.1, MiFID II RTS 8 Art. 1): both sides ≥ {} lot, of comparable size \
         (min ≥ {}·max at the best own prices), own spread ≤ {} ticks, on ≥ {:.0}% of \
         steps after warmup and before flatten; **FAILING** = fewer than {:.0}% of a \
         regime's runs met it, whatever the PnL; kill-switch trips = runs where the kill \
         switch tripped",
        ob.min_size_lots,
        ob.min_size_ratio,
        ob.max_spread_ticks,
        100.0 * ob.min_presence,
        100.0 * ob.min_met_rate
    );

    let mut mcols: Vec<Column> = metrics()
        .into_iter()
        .map(|(n, p, f)| {
            (
                n.to_string(),
                p,
                Box::new(f) as Box<dyn Fn(&RunResult) -> f64>,
            )
        })
        .collect();
    if let Some(i) = horizons
        .iter()
        .position(|&h| h == base.toxicity.markout_horizon_steps)
    {
        mcols.insert(
            8,
            (
                format!("markout after {} steps (vs mid)", horizons[i]),
                2,
                Box::new(move |r: &RunResult| r.markout_mid[i]),
            ),
        );
        mcols.insert(
            9,
            (
                format!("markout after {} steps (vs V)", horizons[i]),
                2,
                Box::new(move |r: &RunResult| r.markout_v[i]),
            ),
        );
    }

    let sections: [(&str, bool); 2] = [
        ("Tuning regimes", false),
        ("Held-out regime (reported separately)", true),
    ];
    for fee in inp.fee_cases {
        let _ = writeln!(o, "\n## Fee case `{fee}`");
        for (title, heldout) in sections {
            let regimes: Vec<&RunConfig> = inp
                .configs
                .iter()
                .filter(|c| c.regime.heldout == heldout)
                .collect();
            if regimes.is_empty() {
                continue;
            }
            let _ = writeln!(o, "\n### {title}\n");
            let _ = write!(
                o,
                "| regime | strategy | obligation met | kill-switch trips |"
            );
            for (n, _, _) in &mcols {
                let _ = write!(o, " {n} |");
            }
            let _ = write!(o, "\n|---|---|---|---|");
            for _ in &mcols {
                let _ = write!(o, "---|");
            }
            o.push('\n');
            for c in &regimes {
                for st in inp.strategies {
                    let g: Vec<&RunResult> = rows
                        .iter()
                        .filter(|r| {
                            r.id.fee_case == *fee
                                && r.id.regime == c.regime.name
                                && r.id.strategy == *st
                        })
                        .collect();
                    let met = met_rate(&g);
                    let flag = if met < ob.min_met_rate {
                        " **FAILING**"
                    } else {
                        ""
                    };
                    let kills = g.iter().filter(|r| r.kill_step.is_some()).count();
                    let _ = write!(
                        o,
                        "| {} | {}{flag} | {:.0}% | {kills} |",
                        c.regime.name,
                        crate::agent::display_name(st),
                        100.0 * met
                    );
                    for (n, p, f) in &mcols {
                        let ci = Ci::of(g.iter().map(|r| f(r)));
                        let cell = if n == GATE_COLUMN && ci.mean.is_nan() {
                            "n/a (no gate)".to_string()
                        } else {
                            ci.fmt(*p)
                        };
                        let _ = write!(o, " {cell} |");
                    }
                    o.push('\n');
                }
            }
            let mut bases: Vec<&String> = vec![baseline];
            bases.extend(
                base.bench
                    .also_paired_vs
                    .iter()
                    .filter(|b| *b != baseline && inp.strategies.contains(b)),
            );
            for base_st in bases {
                let others: Vec<&String> = inp
                    .strategies
                    .iter()
                    .filter(|s| {
                        *s != base_st && (base_st == baseline || s.starts_with(base_st.as_str()))
                    })
                    .collect();
                if others.is_empty() {
                    continue;
                }
                let _ = writeln!(
                    o,
                    "\nPaired vs {bn} (same seed): Δ = strategy − {bn}; t = paired \
                     t-statistic; win rate = share of seeds where the strategy did better; \
                     Δ adverse-selection cost = change in the adverse-selection PnL component \
                     (positive = a smaller loss)\n\n\
                     | regime | strategy | Δ PnL at V | t | win rate | Δ PnL at mid | t | win rate | Δ adverse-selection cost | t | Δ presence (percentage points) |\n\
                     |---|---|---|---|---|---|---|---|---|---|---|",
                    bn = crate::agent::display_name(base_st)
                );
                for c in &regimes {
                    let series = |st: &str, f: fn(&RunResult) -> f64| -> Vec<(u64, f64)> {
                        rows.iter()
                            .filter(|r| {
                                r.id.fee_case == *fee
                                    && r.id.regime == c.regime.name
                                    && r.id.strategy == st
                            })
                            .map(|r| (r.id.seed, f(r)))
                            .collect()
                    };
                    for st in &others {
                        let g: Vec<&RunResult> = rows
                            .iter()
                            .filter(|r| {
                                r.id.fee_case == *fee
                                    && r.id.regime == c.regime.name
                                    && r.id.strategy == **st
                            })
                            .collect();
                        let label = if met_rate(&g) < ob.min_met_rate {
                            format!("{} **FAILING**", crate::agent::display_name(st))
                        } else {
                            crate::agent::display_name(st)
                        };
                        let pv = paired(&series(st, |r| r.pnl_v), &series(base_st, |r| r.pnl_v));
                        let pm = paired(
                            &series(st, |r| r.pnl_mark),
                            &series(base_st, |r| r.pnl_mark),
                        );
                        let pa = paired(
                            &series(st, |r| r.adverse_pnl),
                            &series(base_st, |r| r.adverse_pnl),
                        );
                        let pp = paired(
                            &series(st, |r| r.presence_pct),
                            &series(base_st, |r| r.presence_pct),
                        );
                        let _ = writeln!(
                            o,
                            "| {} | {label} | {} | {:+.2} | {:.0}% | {} | {:+.2} | {:.0}% | {} | {:+.2} | {} |",
                            c.regime.name,
                            pv.diff.fmt(0),
                            pv.t,
                            100.0 * pv.win_rate,
                            pm.diff.fmt(0),
                            pm.t,
                            100.0 * pm.win_rate,
                            pa.diff.fmt(0),
                            pa.t,
                            pp.diff.fmt(1)
                        );
                    }
                }
            }
        }
    }
    o
}

// ---------------------------------------------------------------------------
// tune-naive: grid search on TUNING seeds only
// ---------------------------------------------------------------------------

pub struct TuneResult {
    /// Global choice, lexicographic (M6 review): (i) the most tuning regimes
    /// where the obligation is met (met rate ≥ `obligation.min_met_rate`),
    /// then (ii) the highest PnL@V averaged over the tuning regimes.
    pub best: f64,
    /// Regimes where the chosen value meets the obligation, of the total.
    pub regimes_met: (usize, usize),
    pub table: String,
}

/// Grid-search one global parameter of `strategy` over `grid` on `configs`
/// (tuning regimes, never the held-out one) × `seeds` (tuning seeds), base
/// fees, with the lexicographic objective of [`TuneResult`]. `set` writes a
/// grid value into a config.
pub fn tune_global(
    configs: &[RunConfig],
    strategy: &str,
    param: &str,
    grid: &[f64],
    seeds: &[u64],
    threads: usize,
    set: impl Fn(&mut RunConfig, f64) + Sync,
) -> TuneResult {
    let r = tune_points(configs, strategy, param, grid, seeds, threads, |c, x| {
        set(c, *x)
    });
    TuneResult {
        best: grid[r.best],
        regimes_met: r.regimes_met,
        table: r.table,
    }
}

/// [`tune_global`] over arbitrary grid points (e.g. the toxicity layer's
/// (α, κ, pull_threshold) product grid). Returns the chosen point's index.
pub struct TunePoints {
    pub best: usize,
    pub regimes_met: (usize, usize),
    pub table: String,
}

pub fn tune_points<P: std::fmt::Display + Sync>(
    configs: &[RunConfig],
    strategy: &str,
    param: &str,
    grid: &[P],
    seeds: &[u64],
    threads: usize,
    set: impl Fn(&mut RunConfig, &P) + Sync,
) -> TunePoints {
    let mut jobs = Vec::new();
    for c in configs {
        assert!(!c.regime.heldout, "tuning must not see the held-out regime");
        for x in grid {
            let mut c = c.clone();
            set(&mut c, x);
            jobs.push(c);
        }
    }
    let min_met = configs[0].base.obligation.min_met_rate;
    // (PnL@V CI, obligation met rate) per (regime, grid point).
    let cells: Vec<(Ci, f64)> = par_map(&jobs, 1, |c| {
        let rows = par_map(seeds, threads, |&s| {
            run_one(c, strategy, s).expect("valid config")
        });
        let refs: Vec<&RunResult> = rows.iter().collect();
        (Ci::of(rows.iter().map(|r| r.pnl_v)), met_rate(&refs))
    });
    let at = |ri: usize, hi: usize| cells[ri * grid.len() + hi];
    let nr = configs.len();
    let n_met = |hi: usize| (0..nr).filter(|&ri| at(ri, hi).1 >= min_met).count();
    let pooled = |hi: usize| (0..nr).map(|ri| at(ri, hi).0.mean).sum::<f64>() / nr as f64;
    let argmax = |cands: Vec<usize>, f: &dyn Fn(usize) -> f64| {
        cands.into_iter().max_by(|&a, &b| f(a).total_cmp(&f(b)))
    };
    let all: Vec<usize> = (0..grid.len()).collect();
    let best = all
        .iter()
        .copied()
        .max_by(|&a, &b| {
            n_met(a)
                .cmp(&n_met(b))
                .then(pooled(a).total_cmp(&pooled(b)))
        })
        .expect("non-empty grid");

    let mut t = format!("| {param} |");
    for c in configs {
        let _ = write!(t, " {} |", c.regime.name);
    }
    t.push_str(" mean over regimes | regimes met |\n|---|");
    for _ in configs {
        t.push_str("---|");
    }
    t.push_str("---|---|\n");
    for (hi, x) in grid.iter().enumerate() {
        let chosen = if hi == best { " **(chosen)**" } else { "" };
        let _ = write!(t, "| {x}{chosen} |");
        for ri in 0..nr {
            let (ci, met) = at(ri, hi);
            let _ = write!(t, " {} (met {:.0}%) |", ci.fmt(0), 100.0 * met);
        }
        let _ = writeln!(t, " {:.0} | {}/{nr} |", pooled(hi), n_met(hi));
    }
    let _ = writeln!(t, "\nPer-regime optima (context only; not used):\n");
    let _ = writeln!(
        t,
        "| regime | best {param}, unconstrained | best {param}, obligation met in that regime |\n|---|---|---|"
    );
    for (ri, c) in configs.iter().enumerate() {
        let un = argmax(all.clone(), &|hi| at(ri, hi).0.mean);
        let con = argmax(
            all.iter()
                .copied()
                .filter(|&hi| at(ri, hi).1 >= min_met)
                .collect(),
            &|hi| at(ri, hi).0.mean,
        );
        let show = |x: Option<usize>| x.map_or("none".to_string(), |hi| grid[hi].to_string());
        let _ = writeln!(t, "| {} | {} | {} |", c.regime.name, show(un), show(con));
    }
    TunePoints {
        best,
        regimes_met: (n_met(best), nr),
        table: t,
    }
}

/// naive's half-spread (§5.1, M6 review).
pub fn tune_naive(
    configs: &[RunConfig],
    grid: &[f64],
    seeds: &[u64],
    threads: usize,
) -> TuneResult {
    tune_global(
        configs,
        "naive",
        "half-spread",
        grid,
        seeds,
        threads,
        |c, h| c.base.naive.half_spread = h,
    )
}

// ---------------------------------------------------------------------------
// Calibration (docs/CALIBRATION.md): environment statistics for naive at a
// fixed half-spread on tuning seeds. Never runs any other strategy.
// ---------------------------------------------------------------------------

pub fn calibration_header() -> String {
    "| regime | spread med | one-sided % | \\|mid−V\\| | naive share % | naive fills | informed taker % | momentum taker % | sniper taker % | sniper edge / net | MM sniped lots | stale % | naive PnL@V (t) | timeouts |\n\
     |---|---|---|---|---|---|---|---|---|---|---|---|---|---|"
        .into()
}

/// One calibration row: naive at its configured half-spread over `seeds`.
pub fn calibration_row(label: &str, cfg: &RunConfig, seeds: &[u64], threads: usize) -> String {
    let rows = par_map(seeds, threads, |&s| {
        run_one(cfg, "naive", s).expect("valid config")
    });
    let m = |f: &dyn Fn(&RunResult) -> f64| Ci::of(rows.iter().map(f)).mean;
    let pnl: Vec<f64> = rows.iter().map(|r| r.pnl_v).collect();
    let (pm, pse, pt) = mean_se_t(&pnl);
    let quoted = rows.iter().filter(|r| r.first_quote_step.is_some()).count();
    let timeouts = rows.iter().filter(|r| r.env.warmup_timeout).count();
    format!(
        "| {label} | {:.2} | {:.1} | {:.2} | {:.1} | {:.0} | {:.1} | {:.1} | {:.1} | {} | {:.1} | {:.1} | {:.0} ± {:.0} ({:+.1}) | {timeouts}{} |",
        m(&|r| r.env.spread_median),
        m(&|r| r.env.one_sided_pct),
        m(&|r| r.env.mid_v_abs),
        m(&|r| r.env.mm_share_pct),
        m(&|r| r.fills as f64),
        m(&|r| r.env.informed_taker_pct),
        m(&|r| r.env.momentum_taker_pct),
        m(&|r| r.env.sniper_taker_pct),
        {
            // Lot-weighted over runs (runs without sniper fills have no edge).
            let lots: f64 = rows.iter().map(|r| r.env.sniper_lots as f64).sum();
            if lots == 0.0 {
                "–".to_string()
            } else {
                let w = |f: &dyn Fn(&RunResult) -> f64| {
                    rows.iter()
                        .filter(|r| r.env.sniper_lots > 0)
                        .map(|r| f(r) * r.env.sniper_lots as f64)
                        .sum::<f64>()
                        / lots
                };
                format!(
                    "{:.2} / {:.2}",
                    w(&|r| r.env.sniper_edge),
                    w(&|r| r.env.sniper_net_edge)
                )
            }
        },
        m(&|r| r.env.mm_sniped_lots as f64),
        m(&|r| r.env.stale_pct),
        pm,
        pse,
        pt,
        if quoted == rows.len() { String::new() } else { format!(", quoted in {quoted}/{}", rows.len()) },
    )
}
