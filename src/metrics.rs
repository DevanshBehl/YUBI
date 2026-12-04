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

    fn max_drawdown(series: &[f64]) -> f64 {
        let (mut peak, mut dd) = (f64::NEG_INFINITY, 0.0f64);
        for &x in series {
            peak = peak.max(x);
            dd = dd.max(peak - x);
        }
        dd
    }

    pub fn finish(&self, id: RunId, horizons: &[u64], max_inv: i64, totals: Totals) -> RunResult {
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
            fills: self.fills.len() as u64,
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
            public_trades: totals.public_trades,
            v_close: totals.v_close,
        }
    }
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
    pub fills: u64,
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
    pub public_trades: u64,
    pub v_close: f64,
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
        "strategy,regime,seed,fee_case,pnl_v,pnl_mark,fees,fills,maker_qty,taker_qty,close_inv,\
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
    h
}

impl RunResult {
    pub fn csv_row(&self) -> String {
        let r = self;
        let mut s = format!(
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            r.id.strategy,
            r.id.regime,
            r.id.seed,
            r.id.fee_case,
            f(r.pnl_v),
            f(r.pnl_mark),
            f(r.fees),
            r.fills,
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
        s
    }
}
