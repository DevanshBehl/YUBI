//! Per-run market-maker metrics (spec §8; Sharpe, CIs and paired tests come
//! with the bench harness in M5).
//!
//! Marking (spec §6, M3 review): every PnL and markout is reported twice:
//! * **@V**: against the hidden fundamental, the "true" PnL. Only the
//!   simulator's metrics see it, never the agent;
//! * **@mark**: against `mark_mid` = mid if both sides exist, else last trade,
//!   else the initial reference.
//!
//! Metrics start at the MM's first quote (§4.1 step 5). Leftover inventory at
//! close is marked at `V_close` in `pnl_v` and at the closing mark in
//! `pnl_mark`; `close_inv` reports it separately.
//!
//! **PnL decomposition (exact).** For each fill (sign `s` = +1 bought, −1
//! sold, `q` lots, price `p`, at step `f`; `m_f` the mark mid after that
//! step's deliveries; `h` = `toxicity.markout_horizon_steps`; `V_T` = `V` at
//! close):
//!
//! ```text
//! spread    = Σ s·q·(m_f − p)              what the quote earned vs mid
//! adverse   = Σ s·q·(V_{f+h} − m_f)        where V went within h (< 0: toxic)
//! inventory = Σ s·q·(V_T − V_{f+h})        holding the position afterwards
//! pnl_v     = spread + adverse + inventory − fees
//! ```
//!
//! (`V_{f+h}` is capped at `V_T`.) The identity holds because
//! `pnl_v = cash + inv·V_T = Σ s·q·(V_T − p) − fees`.
//!
//! **Sharpe** is on per-step changes of MTM@V over the active window (first
//! quote to close): `mean/sd · √n`, i.e. scaled to one session, not annualised.
//!
//! **Decision latency** (`Instant` around each `on_step`) is collected
//! separately and never enters `results.csv`, which stays deterministic.

use std::fmt::Write as _;

#[derive(Debug, Clone, Copy)]
struct FillRec {
    step: u64,
    /// +1 MM bought, −1 MM sold.
    sign: f64,
    price: f64,
    qty: u64,
}

/// Collected by the simulator while a session runs.
#[derive(Debug, Default)]
pub struct MmTracker {
    pub first_quote: Option<u64>,
    fills: Vec<FillRec>,
    /// Per step, after deliveries: fundamental, mark ×2, MM inventory, MTMs.
    v: Vec<f64>,
    mark_x2: Vec<u64>,
    inv: Vec<i64>,
    mtm_v: Vec<f64>,
    mtm_mark: Vec<f64>,
    pub quotes: u64,
    pub messages: u64,
    pub gate_rejects: u64,
    pub engine_rejects: u64,
    pub warmup_dropped: u64,
    /// Wall-clock ns per `on_step` call of the MM (not deterministic).
    pub decision_ns: Vec<u64>,
    /// Obligation (§7.1): measured steps, steps present, own-spread sum and
    /// count over steps with both sides.
    obl_steps: u64,
    obl_present: u64,
    obl_spread_sum: u64,
    obl_spread_n: u64,
    /// Steps with an in-limit spread that failed only the comparable-size rule.
    obl_size_fail: u64,
    /// Two-sided steps whose spread exceeded the obligation limit.
    obl_spread_fail: u64,
    /// Kill switch `(step, reason)`, if it tripped.
    pub kill: Option<(u64, &'static str)>,
}

/// Decision-latency percentiles for one run (ns).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LatencyStats {
    pub calls: u64,
    pub p50_ns: u64,
    pub p99_ns: u64,
    pub max_ns: u64,
}

impl LatencyStats {
    pub fn from_samples(xs: &[u64]) -> Self {
        if xs.is_empty() {
            return Self::default();
        }
        let mut v = xs.to_vec();
        v.sort_unstable();
        let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
        LatencyStats {
            calls: v.len() as u64,
            p50_ns: q(0.5),
            p99_ns: q(0.99),
            max_ns: v[v.len() - 1],
        }
    }
}

impl MmTracker {
    pub fn fill(&mut self, step: u64, mm_bought: bool, price: u64, qty: u64) {
        self.fills.push(FillRec {
            step,
            sign: if mm_bought { 1.0 } else { -1.0 },
            price: price as f64,
            qty,
        });
    }

    pub fn sample(&mut self, v: f64, mark_x2: u64, inv: i64, mtm_v: f64, mtm_mark: f64) {
        self.v.push(v);
        self.mark_x2.push(mark_x2);
        self.inv.push(inv);
        self.mtm_v.push(mtm_v);
        self.mtm_mark.push(mtm_mark);
    }

    /// Mean markout per lot at horizon `h` (ticks, positive = the MM gained),
    /// over fills whose horizon matured before close. `ref_at(step)` is the
    /// reference price (V or mark mid) after that step's deliveries.
    fn markout(&self, h: u64, ref_at: impl Fn(usize) -> f64) -> f64 {
        let (mut num, mut lots) = (0.0, 0u64);
        for f in &self.fills {
            let t = (f.step + h) as usize;
            if t < self.v.len() {
                num += f.sign * (ref_at(t) - f.price) * f.qty as f64;
                lots += f.qty;
            }
        }
        if lots == 0 {
            f64::NAN
        } else {
            num / lots as f64
        }
    }

    /// Markout vs V per lot at each horizon for another account's fills
    /// `(step, bought, price, qty)`, on this session's V path (competing MMs).
    pub fn v_markouts(&self, fills: &[(u64, bool, u64, u64)], horizons: &[u64]) -> Vec<f64> {
        horizons
            .iter()
            .map(|&h| {
                let (mut num, mut lots) = (0.0, 0u64);
                for &(step, bought, price, qty) in fills {
                    let t = (step + h) as usize;
                    if t < self.v.len() {
                        let sign = if bought { 1.0 } else { -1.0 };
                        num += sign * (self.v[t] - price as f64) * qty as f64;
                        lots += qty;
                    }
                }
                if lots == 0 {
                    f64::NAN
                } else {
                    num / lots as f64
                }
            })
            .collect()
    }

    fn max_drawdown(series: &[f64]) -> f64 {
        let (mut peak, mut dd) = (f64::NEG_INFINITY, 0.0f64);
        for &x in series {
            peak = peak.max(x);
            dd = dd.max(peak - x);
        }
        dd
    }

    /// One obligation-measured step, given [`two_sided_quote`]'s result.
    pub fn presence(&mut self, quote: Option<TwoSided>, ob: &crate::config::ObligationConfig) {
        self.obl_steps += 1;
        if let Some(q) = quote {
            self.obl_spread_sum += q.spread;
            self.obl_spread_n += 1;
            if q.spread <= ob.max_spread_ticks {
                if q.comparable(ob.min_size_ratio) {
                    self.obl_present += 1;
                } else {
                    self.obl_size_fail += 1;
                }
            } else {
                self.obl_spread_fail += 1;
            }
        }
    }

    pub fn latency(&self) -> LatencyStats {
        LatencyStats::from_samples(&self.decision_ns)
    }

    /// `(spread, adverse, inventory)`, see the module docs.
    fn decompose(&self, h: u64, v_close: f64) -> (f64, f64, f64) {
        let (mut sp, mut ad, mut inv) = (0.0, 0.0, 0.0);
        for f in &self.fills {
            let q = f.sign * f.qty as f64;
            let t = f.step as usize;
            let m = self.mark_x2.get(t).map_or(f.price, |&x| x as f64 / 2.0);
            let vh = self.v.get(t + h as usize).copied().unwrap_or(v_close);
            sp += q * (m - f.price);
            ad += q * (vh - m);
            inv += q * (v_close - vh);
        }
        (sp, ad, inv)
    }

    fn sharpe(series: &[f64]) -> f64 {
        let d: Vec<f64> = series.windows(2).map(|w| w[1] - w[0]).collect();
        if d.len() < 2 {
            return f64::NAN;
        }
        let n = d.len() as f64;
        let m = d.iter().sum::<f64>() / n;
        let sd = (d.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
        if sd == 0.0 {
            f64::NAN
        } else {
            m / sd * n.sqrt()
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        &self,
        id: RunId,
        horizons: &[u64],
        decomp_h: u64,
        max_inv: i64,
        min_presence: f64,
        totals: Totals,
        env: EnvStats,
        agent: crate::agent::AgentReport,
    ) -> RunResult {
        let (spread_pnl, adverse_pnl, inventory_pnl) = self.decompose(decomp_h, totals.v_close);
        let presence = if self.obl_steps == 0 {
            0.0
        } else {
            self.obl_present as f64 / self.obl_steps as f64
        };
        let from = self.first_quote.map_or(self.v.len(), |s| s as usize);
        let inv = &self.inv[from.min(self.inv.len())..];
        let n = inv.len().max(1) as f64;
        let mean = inv.iter().map(|&q| q as f64).sum::<f64>() / n;
        let var = inv.iter().map(|&q| (q as f64 - mean).powi(2)).sum::<f64>() / n;
        let lo = from.min(self.mtm_v.len());
        RunResult {
            id,
            pnl_v: totals.pnl_v,
            pnl_mark: totals.pnl_mark,
            fees: totals.fees,
            spread_pnl,
            adverse_pnl,
            inventory_pnl,
            sharpe_v: Self::sharpe(&self.mtm_v[lo..]),
            fills: self.fills.len() as u64,
            fill_ratio: if self.quotes == 0 {
                f64::NAN
            } else {
                self.fills.len() as f64 / self.quotes as f64
            },
            maker_qty: totals.maker_qty,
            taker_qty: totals.taker_qty,
            close_inv: totals.close_inv,
            inv_mean: if inv.is_empty() { 0.0 } else { mean },
            inv_sd: if inv.is_empty() { 0.0 } else { var.sqrt() },
            inv_max_abs: inv.iter().map(|q| q.unsigned_abs()).max().unwrap_or(0),
            pct_at_cap: if inv.is_empty() {
                0.0
            } else {
                100.0 * inv.iter().filter(|q| q.abs() >= max_inv).count() as f64 / n
            },
            max_dd_v: Self::max_drawdown(&self.mtm_v[lo..]),
            max_dd_mark: Self::max_drawdown(&self.mtm_mark[lo..]),
            markout_mid: horizons
                .iter()
                .map(|&h| self.markout(h, |t| self.mark_x2[t] as f64 / 2.0))
                .collect(),
            markout_v: horizons
                .iter()
                .map(|&h| self.markout(h, |t| self.v[t]))
                .collect(),
            quotes: self.quotes,
            messages: self.messages,
            gate_rejects: self.gate_rejects,
            engine_rejects: self.engine_rejects,
            warmup_dropped: self.warmup_dropped,
            first_quote_step: self.first_quote,
            presence_pct: 100.0 * presence,
            quoted_spread: if self.obl_spread_n == 0 {
                f64::NAN
            } else {
                self.obl_spread_sum as f64 / self.obl_spread_n as f64
            },
            obligation_met: self.obl_steps > 0 && presence >= min_presence,
            size_fail_pct: if self.obl_steps == 0 {
                f64::NAN
            } else {
                100.0 * self.obl_size_fail as f64 / self.obl_steps as f64
            },
            spread_fail_pct: if self.obl_steps == 0 {
                f64::NAN
            } else {
                100.0 * self.obl_spread_fail as f64 / self.obl_steps as f64
            },
            kill_step: self.kill.map(|k| k.0),
            kill_reason: self.kill.map(|k| k.1),
            agent,
            public_trades: totals.public_trades,
            v_close: totals.v_close,
            env,
        }
    }
}

/// Environment diagnostics (docs/CALIBRATION.md), over the MM's active
/// window: from the end of warmup to close.
#[derive(Debug, Default)]
pub struct EnvTracker {
    spreads: Vec<u64>,
    steps: u64,
    one_sided: u64,
    mid_v_abs_sum: f64,
    stale: u64,
    public_lots: u64,
    mm_lots: u64,
    taker_lots: u64,
    informed_taker_lots: u64,
    momentum_taker_lots: u64,
    sniper_taker_lots: u64,
    /// Σ qty·(taker's edge at V before fees) over sniper fills.
    sniper_edge_sum: f64,
    sniper_fee_sum: f64,
    /// Sniper fills where the MM was the maker.
    mm_sniped_lots: u64,
}

/// Who took liquidity in a fill, for [`EnvTracker::trade`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taker {
    Mm,
    Informed,
    Momentum,
    Sniper,
    Other,
}

impl EnvTracker {
    /// One active step, after deliveries. `gap` is `θ + taker fee` in ticks.
    pub fn sample(&mut self, v: f64, bid: Option<u64>, ask: Option<u64>, gap: f64) {
        self.steps += 1;
        match (bid, ask) {
            (Some(b), Some(a)) => {
                self.spreads.push(a - b);
                self.mid_v_abs_sum += ((a + b) as f64 / 2.0 - v).abs();
            }
            _ => self.one_sided += 1,
        }
        let stale_ask = ask.is_some_and(|a| (a as f64) < v - gap);
        let stale_bid = bid.is_some_and(|b| b as f64 > v + gap);
        if stale_ask || stale_bid {
            self.stale += 1;
        }
    }

    /// One fill in the active window. `edge_v`: the taker's gain per lot at
    /// the current `V`, before fees; `fee`: the taker fee per lot (ticks).
    pub fn trade(&mut self, qty: u64, mm_involved: bool, taker: Taker, edge_v: f64, fee: f64) {
        self.public_lots += qty;
        self.taker_lots += qty;
        if mm_involved {
            self.mm_lots += qty;
        }
        match taker {
            Taker::Informed => self.informed_taker_lots += qty,
            Taker::Momentum => self.momentum_taker_lots += qty,
            Taker::Sniper => {
                self.sniper_taker_lots += qty;
                self.sniper_edge_sum += qty as f64 * edge_v;
                self.sniper_fee_sum += qty as f64 * fee;
                if mm_involved {
                    self.mm_sniped_lots += qty;
                }
            }
            Taker::Mm | Taker::Other => {}
        }
    }

    pub fn finish(&mut self, warmup_timeout: bool) -> EnvStats {
        self.spreads.sort_unstable();
        let two_sided = self.spreads.len();
        let ratio = |a: u64, b: u64| {
            if b == 0 {
                f64::NAN
            } else {
                a as f64 / b as f64
            }
        };
        EnvStats {
            spread_median: if two_sided == 0 {
                f64::NAN
            } else {
                self.spreads[two_sided / 2] as f64
            },
            one_sided_pct: 100.0 * ratio(self.one_sided, self.steps),
            mid_v_abs: if two_sided == 0 {
                f64::NAN
            } else {
                self.mid_v_abs_sum / two_sided as f64
            },
            stale_pct: 100.0 * ratio(self.stale, self.steps),
            public_lots: self.public_lots,
            mm_share_pct: 100.0 * ratio(self.mm_lots, self.public_lots),
            informed_taker_pct: 100.0 * ratio(self.informed_taker_lots, self.taker_lots),
            momentum_taker_pct: 100.0 * ratio(self.momentum_taker_lots, self.taker_lots),
            sniper_taker_pct: 100.0 * ratio(self.sniper_taker_lots, self.taker_lots),
            sniper_edge: if self.sniper_taker_lots == 0 {
                f64::NAN
            } else {
                self.sniper_edge_sum / self.sniper_taker_lots as f64
            },
            sniper_net_edge: if self.sniper_taker_lots == 0 {
                f64::NAN
            } else {
                (self.sniper_edge_sum - self.sniper_fee_sum) / self.sniper_taker_lots as f64
            },
            sniper_lots: self.sniper_taker_lots,
            mm_sniped_lots: self.mm_sniped_lots,
            warmup_timeout,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EnvStats {
    pub spread_median: f64,
    pub one_sided_pct: f64,
    pub mid_v_abs: f64,
    pub stale_pct: f64,
    pub public_lots: u64,
    pub mm_share_pct: f64,
    pub informed_taker_pct: f64,
    pub momentum_taker_pct: f64,
    pub sniper_taker_pct: f64,
    /// Sniper's mean edge at V per lot at fill time, before / after its fee.
    pub sniper_edge: f64,
    pub sniper_net_edge: f64,
    pub sniper_lots: u64,
    /// Sniper lots taken from the MM's quotes.
    pub mm_sniped_lots: u64,
    /// Warmup ended on `sim.warmup_max_steps` before enough public trades.
    pub warmup_timeout: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RunId {
    pub strategy: String,
    pub regime: String,
    pub seed: u64,
    pub fee_case: String,
}

/// End-of-session numbers the simulator computes from the ledger and book.
#[derive(Debug, Clone, Copy)]
pub struct Totals {
    pub pnl_v: f64,
    pub pnl_mark: f64,
    pub fees: f64,
    pub maker_qty: u64,
    pub taker_qty: u64,
    pub close_inv: i64,
    pub public_trades: u64,
    pub v_close: f64,
}

/// One row of `results.csv`. PnL, fees, drawdowns: tick·lot. Markouts: ticks
/// per lot, positive = good for the MM.
#[derive(Debug, Clone, PartialEq)]
pub struct RunResult {
    pub id: RunId,
    pub pnl_v: f64,
    pub pnl_mark: f64,
    pub fees: f64,
    pub spread_pnl: f64,
    pub adverse_pnl: f64,
    pub inventory_pnl: f64,
    pub sharpe_v: f64,
    pub fills: u64,
    /// Fills per quote message (Place/Replace).
    pub fill_ratio: f64,
    pub maker_qty: u64,
    pub taker_qty: u64,
    pub close_inv: i64,
    pub inv_mean: f64,
    pub inv_sd: f64,
    pub inv_max_abs: u64,
    pub pct_at_cap: f64,
    pub max_dd_v: f64,
    pub max_dd_mark: f64,
    pub markout_mid: Vec<f64>,
    pub markout_v: Vec<f64>,
    pub quotes: u64,
    pub messages: u64,
    pub gate_rejects: u64,
    pub engine_rejects: u64,
    pub warmup_dropped: u64,
    pub first_quote_step: Option<u64>,
    /// §7.1: % of measured steps present; mean own spread when two-sided.
    pub presence_pct: f64,
    pub quoted_spread: f64,
    /// % of measured steps lost only to the comparable-size rule.
    pub size_fail_pct: f64,
    /// % of measured steps two-sided but wider than `obligation.max_spread_ticks`.
    pub spread_fail_pct: f64,
    pub obligation_met: bool,
    pub kill_step: Option<u64>,
    pub kill_reason: Option<&'static str>,
    /// Strategy diagnostics (A–S: clamp rate, estimator provenance, σ̂, k̂).
    pub agent: crate::agent::AgentReport,
    pub public_trades: u64,
    pub v_close: f64,
    pub env: EnvStats,
}

/// Fixed-precision float so the CSV is byte-stable across runs.
fn f(x: f64) -> String {
    if x.is_nan() {
        "NaN".into()
    } else {
        format!("{x:.6}")
    }
}

pub fn csv_header(horizons: &[u64]) -> String {
    let mut h = String::from(
        "strategy,regime,seed,fee_case,pnl_v,pnl_mark,fees,spread_pnl,adverse_pnl,inventory_pnl,\
         sharpe_v,fills,fill_ratio,maker_qty,taker_qty,close_inv,\
         inv_mean,inv_sd,inv_max_abs,pct_at_cap,max_dd_v,max_dd_mark",
    );
    for k in horizons {
        let _ = write!(h, ",markout_mid_h{k}");
    }
    for k in horizons {
        let _ = write!(h, ",markout_v_h{k}");
    }
    h.push_str(
        ",quotes,messages,gate_rejects,engine_rejects,warmup_dropped,first_quote_step,public_trades,v_close",
    );
    h.push_str(",presence_pct,quoted_spread,size_fail_pct,spread_fail_pct,obligation_met,kill_step,kill_reason");
    h.push_str(
        ",clamp_pct,src_prior_pct,src_public_pct,src_blend_pct,src_own_pct,sigma_hat,k_hat,a_hat,\
         pulled_pct,tox_score,gate_pct,governor_pct",
    );
    h.push_str(
        ",warmup_timeout,env_spread_median,env_one_sided_pct,env_mid_v_abs,env_stale_pct,\
         env_public_lots,env_mm_share_pct,env_informed_taker_pct,env_momentum_taker_pct,\
         env_sniper_taker_pct,env_sniper_edge,env_sniper_net_edge,env_sniper_lots,\
         env_mm_sniped_lots",
    );
    h
}

impl RunResult {
    pub fn csv_row(&self) -> String {
        let r = self;
        let mut s = format!(
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            r.id.strategy,
            r.id.regime,
            r.id.seed,
            r.id.fee_case,
            f(r.pnl_v),
            f(r.pnl_mark),
            f(r.fees),
            f(r.spread_pnl),
            f(r.adverse_pnl),
            f(r.inventory_pnl),
            f(r.sharpe_v),
            r.fills,
            f(r.fill_ratio),
            r.maker_qty,
            r.taker_qty,
            r.close_inv,
            f(r.inv_mean),
            f(r.inv_sd),
            r.inv_max_abs,
            f(r.pct_at_cap),
            f(r.max_dd_v),
            f(r.max_dd_mark),
        );
        for x in r.markout_mid.iter().chain(&r.markout_v) {
            let _ = write!(s, ",{}", f(*x));
        }
        let _ = write!(
            s,
            ",{},{},{},{},{},{},{},{}",
            r.quotes,
            r.messages,
            r.gate_rejects,
            r.engine_rejects,
            r.warmup_dropped,
            r.first_quote_step.map_or(String::new(), |x| x.to_string()),
            r.public_trades,
            f(r.v_close)
        );
        let _ = write!(
            s,
            ",{},{},{},{},{},{},{}",
            f(r.presence_pct),
            f(r.quoted_spread),
            f(r.size_fail_pct),
            f(r.spread_fail_pct),
            u8::from(r.obligation_met),
            r.kill_step.map_or(String::new(), |x| x.to_string()),
            r.kill_reason.unwrap_or("")
        );
        let g = &r.agent;
        let _ = write!(
            s,
            ",{},{},{},{},{},{},{},{},{},{},{},{}",
            f(g.clamp_pct),
            f(g.source_pct[0]),
            f(g.source_pct[1]),
            f(g.source_pct[2]),
            f(g.source_pct[3]),
            f(g.sigma_mean),
            f(g.k_mean),
            f(g.a_mean),
            f(g.pulled_pct),
            f(g.tox_score_mean),
            f(g.gate_pct),
            f(g.governor_pct)
        );
        let e = &r.env;
        let _ = write!(
            s,
            ",{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            u8::from(e.warmup_timeout),
            f(e.spread_median),
            f(e.one_sided_pct),
            f(e.mid_v_abs),
            f(e.stale_pct),
            e.public_lots,
            f(e.mm_share_pct),
            f(e.informed_taker_pct),
            f(e.momentum_taker_pct),
            f(e.sniper_taker_pct),
            f(e.sniper_edge),
            f(e.sniper_net_edge),
            e.sniper_lots,
            e.mm_sniped_lots
        );
        s
    }
}
/// The MM's two-sided quote as the §7.1 obligation sees it: on each side,
/// the best price among own orders of at least `min_size_lots`, and the total
/// own quantity at that price.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TwoSided {
    pub spread: u64,
    pub bid_qty: u64,
    pub ask_qty: u64,
}

impl TwoSided {
    /// RTS 8 comparable size: `min >= ratio · max`.
    pub fn comparable(&self, ratio: f64) -> bool {
        let (lo, hi) = (
            self.bid_qty.min(self.ask_qty),
            self.bid_qty.max(self.ask_qty),
        );
        lo as f64 >= ratio * hi as f64
    }
}

/// `None` if either side has no order of at least `min_size_lots`.
pub fn two_sided_quote(
    own: &[crate::engine::RestingOrder],
    min_size_lots: u64,
) -> Option<TwoSided> {
    use crate::engine::Side;
    let best = |side: Side| {
        let px = own
            .iter()
            .filter(|o| o.side == side && o.qty >= min_size_lots)
            .map(|o| o.price);
        let px = if side == Side::Buy {
            px.max()
        } else {
            px.min()
        }?;
        let qty = own
            .iter()
            .filter(|o| o.side == side && o.price == px)
            .map(|o| o.qty)
            .sum::<u64>();
        Some((px, qty))
    };
    let ((b, bq), (a, aq)) = (best(Side::Buy)?, best(Side::Sell)?);
    Some(TwoSided {
        spread: a.saturating_sub(b),
        bid_qty: bq,
        ask_qty: aq,
    })
}

#[cfg(test)]
mod obligation_tests {
    use super::*;
    use crate::engine::{AccountId, OrderId, RestingOrder, Side};

    fn o(id: u64, side: Side, price: u64, qty: u64) -> RestingOrder {
        RestingOrder {
            id: OrderId(id),
            account: AccountId(1),
            side,
            price,
            qty,
            post_only: true,
            rested_at_seq: id,
        }
    }

    #[test]
    fn comparable_size_is_min_over_max_at_best_price() {
        let q = two_sided_quote(&[o(1, Side::Buy, 99, 5), o(2, Side::Sell, 102, 3)], 1).unwrap();
        assert_eq!((q.spread, q.bid_qty, q.ask_qty), (3, 5, 3));
        assert!(q.comparable(0.5)); // 3 >= 2.5
        let q = two_sided_quote(&[o(1, Side::Buy, 99, 5), o(2, Side::Sell, 102, 2)], 1).unwrap();
        assert!(!q.comparable(0.5)); // 2 < 2.5
                                     // Exactly half passes.
        let q = two_sided_quote(&[o(1, Side::Buy, 99, 4), o(2, Side::Sell, 102, 2)], 1).unwrap();
        assert!(q.comparable(0.5));
        // Sizes are aggregated at the best price only.
        let q = two_sided_quote(
            &[
                o(1, Side::Buy, 99, 1),
                o(3, Side::Buy, 99, 1),
                o(4, Side::Buy, 98, 9),
                o(2, Side::Sell, 102, 4),
            ],
            1,
        )
        .unwrap();
        assert_eq!((q.bid_qty, q.ask_qty), (2, 4));
        // One side missing.
        assert_eq!(two_sided_quote(&[o(1, Side::Buy, 99, 5)], 1), None);
    }

    #[test]
    fn size_failures_count_against_presence() {
        let ob = crate::config::ObligationConfig {
            min_presence: 0.5,
            max_spread_ticks: 6,
            min_size_lots: 1,
            min_size_ratio: 0.5,
            min_met_rate: 0.95,
        };
        let mut t = MmTracker::default();
        let q = |b, a, sp| {
            Some(TwoSided {
                spread: sp,
                bid_qty: b,
                ask_qty: a,
            })
        };
        t.presence(q(5, 5, 4), &ob); // present
        t.presence(q(5, 1, 4), &ob); // size fail
        t.presence(q(5, 5, 7), &ob); // spread fail
        t.presence(None, &ob); // absent
        assert_eq!((t.obl_steps, t.obl_present, t.obl_size_fail), (4, 1, 1));
    }
}
