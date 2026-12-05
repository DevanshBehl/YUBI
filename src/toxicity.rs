//! Toxicity layer (spec §5.5, M9 design). Causal features from the MM's own
//! view and events, online z-scored, turned into a per-side threat score:
//!
//! * `as_tox`: `score_side = clamp(mean(x_side), 0, 1)`, equal fixed weights;
//! * `as_tox_logreg`: `score_side = P(markout_h < 0 | x_side)` from an online
//!   SGD logistic regression trained on matured own fills.
//!
//! `x_ask = [+z_flow, +z_ofi, −z_markout_ask, +z_vol]`, `x_bid = [−z_flow,
//! −z_ofi, −z_markout_bid, +z_vol]`: aggressive buying threatens the ask.
//!
//! Everything here is a streaming state machine updated once per step with
//! that step's view and events, so every value at step `t` depends only on
//! inputs up to `t` (`tests/toxicity_props.rs` perturbs the future to check).

use crate::agent::MarketView;
use crate::config::ToxicityConfig;
use crate::engine::{AccountId, Event, MarketStatus, Price, Qty, Side};
use std::collections::VecDeque;

/// Number of features per side.
pub const N_FEATURES: usize = 4;

fn alpha(dt: f64, halflife: f64) -> f64 {
    1.0 - 0.5f64.powf(dt / halflife)
}

/// Online z-score: `z = (x − m)/s` with `m`, `s²` EWMAs of past values,
/// updated after `z` is computed; 0 during warmup; clipped to `±clip`.
#[derive(Debug, Clone)]
pub struct ZScore {
    a: f64,
    warmup: u64,
    clip: f64,
    n: u64,
    mean: f64,
    var: f64,
}

impl ZScore {
    pub fn new(a: f64, warmup: u64, clip: f64) -> Self {
        ZScore {
            a,
            warmup,
            clip,
            n: 0,
            mean: 0.0,
            var: 0.0,
        }
    }

    pub fn push(&mut self, x: f64) -> f64 {
        let z = if self.n >= self.warmup.max(1) {
            ((x - self.mean) / self.var.sqrt().max(1e-9)).clamp(-self.clip, self.clip)
        } else {
            0.0
        };
        if self.n == 0 {
            self.mean = x;
        } else {
            let d = x - self.mean;
            self.mean += self.a * d;
            self.var = (1.0 - self.a) * (self.var + self.a * d * d);
        }
        self.n += 1;
        z
    }
}

/// Which score the layer produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToxModel {
    /// Equal-weight mean of the threat-direction z-features.
    Score,
    /// Online logistic regression on the same features.
    Logreg,
}

/// Online SGD logistic regression `P(y = 1 | x) = σ(w·x + b)`.
#[derive(Debug, Clone)]
pub struct Logreg {
    lr: f64,
    l2: f64,
    pub w: [f64; N_FEATURES],
    pub b: f64,
    pub updates: u64,
}

impl Logreg {
    pub fn new(lr: f64, l2: f64) -> Self {
        Logreg {
            lr,
            l2,
            w: [0.0; N_FEATURES],
            b: 0.0,
            updates: 0,
        }
    }

    pub fn predict(&self, x: &[f64; N_FEATURES]) -> f64 {
        let s: f64 = self.b + self.w.iter().zip(x).map(|(w, x)| w * x).sum::<f64>();
        1.0 / (1.0 + (-s).exp())
    }

    pub fn update(&mut self, x: &[f64; N_FEATURES], y: bool) {
        let g = self.predict(x) - f64::from(u8::from(y));
        for (w, xi) in self.w.iter_mut().zip(x) {
            *w -= self.lr * (g * xi + self.l2 * *w);
        }
        self.b -= self.lr * g;
        self.updates += 1;
    }
}

/// Best price and size on one side, if any.
type Top = Option<(Price, u128)>;

/// A fill waiting for its markout to mature.
#[derive(Debug, Clone)]
struct PendingFill {
    due: u64,
    /// +1 the MM bought (bid side), −1 it sold (ask side).
    sign: f64,
    price: Price,
    /// The side's feature vector when the fill was seen (logreg input).
    x: [f64; N_FEATURES],
}

/// Raw and standardised features after the latest step.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Features {
    pub flow_imbalance: f64,
    pub ofi: f64,
    pub markout_bid: f64,
    pub markout_ask: f64,
    pub vol_ratio: f64,
    pub z_flow: f64,
    pub z_ofi: f64,
    pub z_markout_bid: f64,
    pub z_markout_ask: f64,
    pub z_vol: f64,
}

impl Features {
    /// Threat-direction vector for `side` (Buy = the MM's bid).
    pub fn threat(&self, side: Side) -> [f64; N_FEATURES] {
        match side {
            Side::Sell => [self.z_flow, self.z_ofi, -self.z_markout_ask, self.z_vol],
            Side::Buy => [-self.z_flow, -self.z_ofi, -self.z_markout_bid, self.z_vol],
        }
    }
}

#[derive(Debug, Clone)]
pub struct Toxicity {
    model: ToxModel,
    horizon: u64,
    a_feat: f64,
    a_short: f64,
    a_long: f64,
    fill_w: f64,
    // Raw EWMAs.
    signed_flow: f64,
    total_flow: f64,
    ofi: f64,
    var_short: f64,
    var_long: f64,
    markout: [Option<f64>; 2],
    /// v2 gate input: EWMA of the markout over all matured own fills.
    markout_all: Option<f64>,
    // Previous step's top of book and mid.
    prev_top: Option<(Top, Top)>,
    prev_mid: Option<f64>,
    // Per-step z-scorers: flow, ofi, vol. Per-fill: markout bid, ask.
    z: [ZScore; 3],
    z_markout: [ZScore; 2],
    /// Last markout z per side (it changes only when a fill matures).
    z_mk_last: [f64; 2],
    pending: VecDeque<PendingFill>,
    feats: Features,
    logreg: Logreg,
    steps: u64,
}

impl Toxicity {
    pub fn new(c: &ToxicityConfig, dt: f64, model: ToxModel) -> Self {
        let az = alpha(dt, c.z_halflife_s);
        let a_fill = 1.0 - 0.5f64.powf(1.0 / c.z_halflife_fills);
        Toxicity {
            model,
            horizon: c.markout_horizon_steps,
            a_feat: alpha(dt, c.feature_halflife_s),
            a_short: alpha(dt, c.vol_short_halflife_s),
            a_long: alpha(dt, c.vol_long_halflife_s),
            fill_w: c.markout_fill_weight,
            signed_flow: 0.0,
            total_flow: 0.0,
            ofi: 0.0,
            var_short: 0.0,
            var_long: 0.0,
            markout: [None; 2],
            markout_all: None,
            prev_top: None,
            prev_mid: None,
            z: std::array::from_fn(|_| ZScore::new(az, c.z_warmup_steps, c.z_clip)),
            z_markout: std::array::from_fn(|_| ZScore::new(a_fill, c.z_warmup_fills, c.z_clip)),
            z_mk_last: [0.0; 2],
            pending: VecDeque::new(),
            feats: Features::default(),
            logreg: Logreg::new(c.logreg_lr, c.logreg_l2),
            steps: 0,
        }
    }

    pub fn model(&self) -> ToxModel {
        self.model
    }

    pub fn features(&self) -> Features {
        self.feats
    }

    pub fn logreg(&self) -> &Logreg {
        &self.logreg
    }

    /// One step: this step's view and the MM's own events. Open only.
    pub fn observe(&mut self, view: &MarketView, own_events: &[Event]) {
        if view.status != MarketStatus::Open {
            return;
        }
        self.steps += 1;
        let mid = view.mark_mid();
        let a = self.a_feat;

        // 1. Signed taker flow.
        let (mut signed, mut total) = (0.0, 0.0);
        for t in &view.trades {
            let q = t.qty as f64;
            total += q;
            signed += if t.taker_side == Side::Buy { q } else { -q };
        }
        self.signed_flow += a * (signed - self.signed_flow);
        self.total_flow += a * (total - self.total_flow);
        let imbalance = if self.total_flow > 1e-12 {
            (self.signed_flow / self.total_flow).clamp(-1.0, 1.0)
        } else {
            0.0
        };

        // 2. Top-of-book OFI (Cont, Kukanov & Stoikov 2014), in lots.
        let top = |l: &[crate::agent::BookLevel]| l.first().map(|l| (l.price, l.qty));
        let (bid, ask) = (top(&view.bids), top(&view.asks));
        let e = match self.prev_top {
            Some((pb, pa)) => ofi_event(pb, bid, true) - ofi_event(pa, ask, false),
            None => 0.0,
        };
        self.prev_top = Some((bid, ask));
        self.ofi += a * (e - self.ofi);

        // 4. Volatility ratio.
        if let Some(m0) = self.prev_mid {
            let r2 = (mid - m0).powi(2);
            self.var_short += self.a_short * (r2 - self.var_short);
            self.var_long += self.a_long * (r2 - self.var_long);
        }
        self.prev_mid = Some(mid);
        let vol_ratio = if self.var_long > 1e-12 {
            (self.var_short / self.var_long).sqrt() - 1.0
        } else {
            0.0
        };

        // 3. Own markouts maturing now (against mid; the MM never sees V).
        while self.pending.front().is_some_and(|p| p.due <= view.step) {
            let p = self.pending.pop_front().expect("checked");
            let m = p.sign * (mid - p.price as f64);
            let i = usize::from(p.sign < 0.0); // 0 bid (bought), 1 ask (sold)
            let w = self.fill_w;
            let level = match self.markout[i] {
                Some(prev) => prev + w * (m - prev),
                None => m,
            };
            self.markout[i] = Some(level);
            self.markout_all = Some(match self.markout_all {
                Some(prev) => prev + w * (m - prev),
                None => m,
            });
            // z per fill event: the level is piecewise constant between
            // fills, so a per-step variance would collapse (M9 finding).
            self.z_mk_last[i] = self.z_markout[i].push(level);
            if self.model == ToxModel::Logreg {
                self.logreg.update(&p.x, m < 0.0);
            }
        }

        // z-scores, from past values only.
        let mk = |i: usize| self.markout[i].unwrap_or(0.0);
        let (mb, ma) = (mk(0), mk(1));
        self.feats = Features {
            flow_imbalance: imbalance,
            ofi: self.ofi,
            markout_bid: mb,
            markout_ask: ma,
            vol_ratio,
            z_flow: self.z[0].push(imbalance),
            z_ofi: self.z[1].push(self.ofi),
            z_markout_bid: self.z_mk_last[0],
            z_markout_ask: self.z_mk_last[1],
            z_vol: self.z[2].push(vol_ratio),
        };

        // New own fills: their markout matures at step + h, with the
        // features known now.
        for ev in own_events {
            if let Event::Fill {
                maker_account,
                taker_side,
                price,
                ..
            } = ev
            {
                let mm_was_maker = *maker_account != AccountId(0);
                let mm_side = if mm_was_maker {
                    taker_side.opposite()
                } else {
                    *taker_side
                };
                self.pending.push_back(PendingFill {
                    due: view.step + self.horizon,
                    sign: if mm_side == Side::Buy { 1.0 } else { -1.0 },
                    price: *price,
                    x: self.feats.threat(mm_side),
                });
            }
        }
    }

    /// v2 gate input (§5.5): EWMA of the own-fill markout at h against the
    /// mid, ticks per lot, over all matured own fills (both sides). `None`
    /// before the first fill has matured.
    pub fn gate_markout(&self) -> Option<f64> {
        self.markout_all
    }

    /// Threat score in [0, 1] for `side` (Buy = the MM's bid).
    pub fn score(&self, side: Side) -> f64 {
        let x = self.feats.threat(side);
        match self.model {
            ToxModel::Score => (x.iter().sum::<f64>() / N_FEATURES as f64).clamp(0.0, 1.0),
            ToxModel::Logreg => self.logreg.predict(&x),
        }
    }
}

/// v2 absolute toxicity gate (§5.5): open while realised adverse selection
/// per fill exceeds `c ×` the own half-spread (Glosten–Milgrom).
pub fn gate_open(markout: Option<f64>, c: f64, own_half_spread: f64) -> bool {
    markout.is_some_and(|g| g < -c * own_half_spread)
}

/// v2 compliance governor (§5.5): the agent's own running §7.1 presence.
/// Pulls are allowed only while `present / (measured + latency) ≥ floor`,
/// counting the orders still in flight as absent (pessimistic).
#[derive(Debug, Clone, PartialEq)]
pub struct Governor {
    pub present: u64,
    pub measured: u64,
    latency: u64,
    floor: f64,
}

impl Governor {
    /// `floor = min_presence + margin`.
    pub fn new(latency: u64, floor: f64) -> Self {
        Governor {
            present: 0,
            measured: 0,
            latency,
            floor,
        }
    }

    /// One measured step (after warmup, before flatten).
    pub fn observe(&mut self, present: bool) {
        self.measured += 1;
        self.present += u64::from(present);
    }

    pub fn allows_pulls(&self) -> bool {
        self.present as f64 >= self.floor * (self.measured + self.latency) as f64
    }
}

/// One side's contribution to OFI: bid side `+q` when the bid improved or
/// held (`q` = new size), `−q_prev` when it fell or held; mirrored for asks
/// by the caller's sign. A missing side counts as size 0.
fn ofi_event(prev: Option<(Price, u128)>, now: Option<(Price, u128)>, bid: bool) -> f64 {
    let (pp, pq) = prev.map_or((None, 0.0), |(p, q)| (Some(p), q as f64));
    let (np, nq) = now.map_or((None, 0.0), |(p, q)| (Some(p), q as f64));
    let (Some(pp), Some(np)) = (pp, np) else {
        return nq - pq;
    };
    let better = if bid { np >= pp } else { np <= pp };
    let worse = if bid { np <= pp } else { np >= pp };
    f64::from(u8::from(better)) * nq - f64::from(u8::from(worse)) * pq
}

/// Per-side quote sizes (M9): `quote_size·(1 − β·score)`, rounded, then raised
/// so `min ≥ ceil(ratio·max)` (RTS 8 comparable size) and each side ≥
/// `min_lots`. Never above `quote_size`.
pub fn tox_sizes(
    quote_size: Qty,
    beta: f64,
    scores: [f64; 2],
    ratio: f64,
    min_lots: Qty,
) -> [Qty; 2] {
    let raw = scores.map(|s| {
        let x = (quote_size as f64 * (1.0 - beta * s.clamp(0.0, 1.0))).round() as Qty;
        x.clamp(min_lots.min(quote_size), quote_size)
    });
    let mx = raw[0].max(raw[1]);
    let floor = (ratio * mx as f64).ceil() as Qty;
    raw.map(|x| x.max(floor).min(quote_size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zscore_is_zero_in_warmup_then_standardises() {
        let mut z = ZScore::new(0.05, 10, 1e9);
        for i in 0..10 {
            assert_eq!(z.push(i as f64 % 2.0), 0.0);
        }
        for i in 0..2000 {
            z.push(if i % 2 == 0 { 1.0 } else { -1.0 });
        }
        // Mean ≈ 0, sd ≈ 1: a value of 3 is ≈ 3σ out.
        let v = z.push(3.0);
        assert!((v - 3.0).abs() < 0.2, "{v}");
    }

    #[test]
    fn ofi_signs() {
        // Bid size grows at the same price: buying pressure (+).
        assert_eq!(ofi_event(Some((100, 5)), Some((100, 8)), true), 3.0);
        // Bid improves: + new size.
        assert_eq!(ofi_event(Some((100, 5)), Some((101, 2)), true), 2.0);
        // Bid drops: − old size.
        assert_eq!(ofi_event(Some((100, 5)), Some((99, 7)), true), -5.0);
        // Ask improves (falls): + for the ask term, which the caller subtracts.
        assert_eq!(ofi_event(Some((102, 4)), Some((101, 3)), false), 3.0);
    }

    #[test]
    fn logreg_learns_a_separable_rule() {
        let mut m = Logreg::new(0.1, 0.0);
        for i in 0..5000 {
            let x0 = if i % 2 == 0 { 1.0 } else { -1.0 };
            m.update(&[x0, 0.0, 0.0, 0.0], x0 > 0.0);
        }
        assert!(m.predict(&[1.0, 0.0, 0.0, 0.0]) > 0.9);
        assert!(m.predict(&[-1.0, 0.0, 0.0, 0.0]) < 0.1);
    }

    fn cfg() -> ToxicityConfig {
        ToxicityConfig {
            feature_halflife_s: 1.0,
            markout_horizon_steps: 2,
            vol_short_halflife_s: 0.5,
            vol_long_halflife_s: 10.0,
            z_halflife_s: 20.0,
            z_warmup_steps: 20,
            markout_fill_weight: 0.5,
            z_halflife_fills: 5.0,
            z_warmup_fills: 3,
            z_clip: 3.0,
            kill_score_halflife_s: 30.0,
            alpha: 1.0,
            beta: 0.5,
            kappa: 0.5,
            pull_threshold: 0.8,
            cooldown_steps: 5,
            logreg_lr: 0.01,
            logreg_l2: 0.0,
            alpha_grid: vec![0.0],
            kappa_grid: vec![0.0],
            pull_grid: vec![1.0],
            gate_c: 1.0,
            governor_margin: 0.1,
        }
    }

    fn view(step: u64, mid: u64, buys: u64, sells: u64) -> MarketView {
        use crate::agent::{BookLevel, PublicTrade};
        let mut trades = Vec::new();
        for _ in 0..buys {
            trades.push(PublicTrade {
                price: mid + 1,
                qty: 1,
                taker_side: Side::Buy,
            });
        }
        for _ in 0..sells {
            trades.push(PublicTrade {
                price: mid - 1,
                qty: 1,
                taker_side: Side::Sell,
            });
        }
        MarketView {
            step,
            dt: 0.1,
            close_step: 1_000_000,
            status: MarketStatus::Open,
            bids: vec![BookLevel {
                price: mid - 1,
                qty: 5,
            }],
            asks: vec![BookLevel {
                price: mid + 1,
                qty: 5,
            }],
            trades,
            last_trade: None,
            mark_mid_x2: 2 * mid,
            maker_fee_tenth_bps: 0,
            taker_fee_tenth_bps: 0,
            own_orders: vec![],
            inventory: 0,
            can_quote: true,
            flatten: false,
            kill_switch: false,
        }
    }

    #[test]
    fn aggressive_buying_threatens_the_ask() {
        let mut t = Toxicity::new(&cfg(), 0.1, ToxModel::Score);
        // Balanced flow, then a burst of buying.
        for i in 0..300 {
            t.observe(&view(i, 10_000, 1, 1), &[]);
        }
        for i in 300..320 {
            t.observe(&view(i, 10_000, 4, 0), &[]);
        }
        let f = t.features();
        assert!(f.flow_imbalance > 0.5 && f.z_flow > 1.0, "{f:?}");
        assert!(t.score(Side::Sell) > t.score(Side::Buy), "{f:?}");
    }

    #[test]
    fn picked_off_fills_lower_that_sides_markout() {
        let mut t = Toxicity::new(&cfg(), 0.1, ToxModel::Logreg);
        let fill = |step: u64, bought: bool, price: u64| Event::Fill {
            fill_id: crate::engine::FillId { seq: step, n: 0 },
            maker_order_id: crate::engine::OrderId(step),
            maker_account: AccountId(1),
            taker_order_id: crate::engine::OrderId(0),
            taker_account: AccountId(0),
            taker_side: if bought { Side::Sell } else { Side::Buy },
            price,
            qty: 1,
        };
        // The MM buys at 9_999 and the mid then falls to 9_990: markout −9 on
        // the bid; it sells at 10_001 and the mid stays: +1 on the ask.
        t.observe(
            &view(0, 10_000, 0, 0),
            &[fill(0, true, 9_999), fill(0, false, 10_001)],
        );
        t.observe(&view(1, 10_000, 0, 0), &[]);
        t.observe(&view(2, 9_990, 0, 0), &[]);
        let f = t.features();
        // Bid filled at 9_999, mid 9_990 at maturity: −9. Ask at 10_001: +11.
        assert_eq!((f.markout_bid, f.markout_ask), (-9.0, 11.0));
        // The logreg saw one picked-off fill (y = 1) and one good one.
        assert_eq!(t.logreg().updates, 2);
    }

    #[test]
    fn sizes_respect_comparable_size() {
        assert_eq!(tox_sizes(5, 0.5, [0.0, 0.0], 0.5, 1), [5, 5]);
        // 5·(1 − 0.5) = 2.5 → 3 (round half away from zero), and 3 ≥ ⌈2.5⌉.
        assert_eq!(tox_sizes(5, 0.5, [0.0, 1.0], 0.5, 1), [5, 3]);
        // A harsher beta is floored by the rule: 5·0 = 0 → ⌈2.5⌉ = 3.
        assert_eq!(tox_sizes(5, 1.0, [1.0, 0.0], 0.5, 1), [3, 5]);
        // Both threatened: both shrink, still comparable.
        assert_eq!(tox_sizes(10, 1.0, [1.0, 0.9], 0.5, 1), [1, 1]);
    }
}
