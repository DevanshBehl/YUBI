//! Exogenous trader population (spec §4.3). Unlike an [`crate::agent::Agent`],
//! a trader also sees a [`World`] (the fundamental `V`), and owns its own
//! ChaCha8 stream (§4.2).
//!
//! `LiquidityProvider`, `NoiseTrader`, `InformedTrader` (M4);
//! `MomentumTrader` and `Sniper` (M8).

use crate::agent::{Action, MarketView};
use crate::config::{
    InformedConfig, LiquidityProviderConfig, MomentumConfig, NoiseConfig, SniperConfig,
};
use crate::engine::{
    AccountId, Event, MarketStatus, OrderId, OrderRequest, Price, Qty, RequestId, Side, TimeInForce,
};
use rand::Rng;
use rand_chacha::ChaCha8Rng;
use rand_distr::{Distribution, Exp, Geometric, Normal, Poisson};

/// Private information available to exogenous traders only.
#[derive(Debug, Clone, Copy)]
pub struct World {
    /// Fundamental value (ticks).
    pub v: f64,
    /// Noise-trader buy probability this step (the flash burst overrides it).
    pub noise_buy_prob: f64,
}

pub trait Trader {
    fn kind(&self) -> &'static str;
    fn on_step(&mut self, view: &MarketView, world: &World, own_events: &[Event]) -> Vec<Action>;
}

/// `1 + Geometric(p)` lots.
fn size(rng: &mut ChaCha8Rng, g: &Geometric) -> Qty {
    1 + g.sample(rng)
}

/// Tracks a trader's in-flight requests and cancels across latency.
#[derive(Debug, Default)]
struct InFlight {
    next: RequestId,
    places: Vec<RequestId>,
    cancels: Vec<OrderId>,
}

impl InFlight {
    fn update(&mut self, events: &[Event]) {
        for e in events {
            match e {
                Event::Accepted { request_id, .. } | Event::Expired { request_id, .. } => {
                    self.places.retain(|r| r != request_id)
                }
                Event::Rejected {
                    request_id: Some(r),
                    ..
                } => self.places.retain(|x| x != r),
                Event::Rejected {
                    request_id: None,
                    order_id: Some(id),
                    ..
                }
                | Event::Cancelled { order_id: id, .. } => self.cancels.retain(|c| c != id),
                _ => {}
            }
        }
    }
    fn request(&mut self) -> RequestId {
        self.next += 1;
        self.places.push(self.next);
        self.next
    }
}

// ---------------------------------------------------------------------------

/// Rests post-only limits at `V̂ ± Exp(offset_mean)` with `V̂ = V + N(0,
/// v_noise)` per order; each resting order is cancelled with probability
/// `p_cancel` per step and is never moved, so LP quotes go stale when `V`
/// moves. Active in PostOnly and Open.
pub struct LiquidityProvider {
    rng: ChaCha8Rng,
    p_cancel: f64,
    max_resting: usize,
    orders: Option<Poisson<f64>>,
    offset: Exp<f64>,
    v_noise: Option<Normal<f64>>,
    size: Geometric,
    inflight: InFlight,
}

impl LiquidityProvider {
    pub fn new(c: &LiquidityProviderConfig, rng: ChaCha8Rng) -> Self {
        LiquidityProvider {
            rng,
            p_cancel: c.p_cancel,
            max_resting: c.max_resting as usize,
            orders: (c.orders_per_step > 0.0)
                .then(|| Poisson::new(c.orders_per_step).expect("validated")),
            offset: Exp::new(1.0 / c.offset_mean).expect("validated"),
            v_noise: (c.v_noise > 0.0).then(|| Normal::new(0.0, c.v_noise).expect("validated")),
            size: Geometric::new(c.size_p).expect("validated"),
            inflight: InFlight::default(),
        }
    }
}

impl Trader for LiquidityProvider {
    fn kind(&self) -> &'static str {
        "liquidity_provider"
    }

    fn on_step(&mut self, view: &MarketView, w: &World, ev: &[Event]) -> Vec<Action> {
        self.inflight.update(ev);
        if !matches!(view.status, MarketStatus::PostOnly | MarketStatus::Open) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for o in &view.own_orders {
            if self.rng.gen_bool(self.p_cancel) && !self.inflight.cancels.contains(&o.id) {
                self.inflight.cancels.push(o.id);
                out.push(Action::Cancel(o.id));
            }
        }
        let n = self
            .orders
            .as_ref()
            .map_or(0, |p| p.sample(&mut self.rng) as u64);
        for _ in 0..n {
            let side = if self.rng.gen_bool(0.5) {
                Side::Buy
            } else {
                Side::Sell
            };
            let off: f64 = self.offset.sample(&mut self.rng);
            let v_hat = w.v + self.v_noise.map_or(0.0, |n| n.sample(&mut self.rng));
            let qty = size(&mut self.rng, &self.size);
            let resting =
                view.own_orders.len() - self.inflight.cancels.len().min(view.own_orders.len());
            if resting + self.inflight.places.len() >= self.max_resting {
                continue;
            }
            let price = match side {
                Side::Buy => (v_hat - off).floor().max(1.0) as Price,
                Side::Sell => (v_hat + off).ceil().max(1.0) as Price,
            };
            let r = self.inflight.request();
            out.push(Action::Place(
                OrderRequest::limit(AccountId(0), side, price, qty)
                    .post_only()
                    .req(r),
            ));
        }
        out
    }
}

// ---------------------------------------------------------------------------

/// Poisson(`rate·dt`) market orders per step, buy with `buy_prob` (or the
/// flash burst's probability), size `1 + Geometric(size_p)`. Uninformed.
pub struct NoiseTrader {
    rng: ChaCha8Rng,
    count: Option<Poisson<f64>>,
    size: Geometric,
    next: RequestId,
}

impl NoiseTrader {
    pub fn new(c: &NoiseConfig, dt: f64, rng: ChaCha8Rng) -> Self {
        NoiseTrader {
            rng,
            count: (c.rate > 0.0).then(|| Poisson::new(c.rate * dt).expect("validated")),
            size: Geometric::new(c.size_p).expect("validated"),
            next: 0,
        }
    }
}

impl Trader for NoiseTrader {
    fn kind(&self) -> &'static str {
        "noise"
    }

    fn on_step(&mut self, view: &MarketView, w: &World, _ev: &[Event]) -> Vec<Action> {
        // Draw every step, open or not, so the stream does not depend on status.
        let n = self
            .count
            .as_ref()
            .map_or(0, |p| p.sample(&mut self.rng) as u64);
        let mut out = Vec::new();
        for _ in 0..n {
            let side = if self.rng.gen_bool(w.noise_buy_prob) {
                Side::Buy
            } else {
                Side::Sell
            };
            let qty = size(&mut self.rng, &self.size);
            if view.status == MarketStatus::Open {
                self.next += 1;
                out.push(Action::Place(
                    OrderRequest::market(AccountId(0), side, qty).req(self.next),
                ));
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------

/// Sees `V + N(0, σ_signal)`. With probability `participation` per step it
/// takes the touch when the edge beats `θ` **plus the taker fee per lot in
/// ticks** at that price: buys at the ask if `V̂ − ask > θ + fee(ask)`, sells at
/// the bid if `bid − V̂ > θ + fee(bid)`. IOC at the touch price. Toxic flow.
pub struct InformedTrader {
    rng: ChaCha8Rng,
    signal: Normal<f64>,
    theta: f64,
    size: Qty,
    participation: f64,
    next: RequestId,
}

impl InformedTrader {
    pub fn new(c: &InformedConfig, rng: ChaCha8Rng) -> Self {
        InformedTrader {
            rng,
            signal: Normal::new(0.0, c.sigma_signal).expect("validated"),
            theta: c.theta,
            size: c.size,
            participation: c.participation,
            next: 0,
        }
    }

    /// The decision rule, separated for testing: `Some((side, price))`.
    pub fn decide(v_hat: f64, theta: f64, view: &MarketView) -> Option<(Side, Price)> {
        if let Some(a) = view.best_ask() {
            if v_hat - a as f64 > theta + view.taker_fee_ticks(a) {
                return Some((Side::Buy, a));
            }
        }
        if let Some(b) = view.best_bid() {
            if b as f64 - v_hat > theta + view.taker_fee_ticks(b) {
                return Some((Side::Sell, b));
            }
        }
        None
    }
}

impl Trader for InformedTrader {
    fn kind(&self) -> &'static str {
        "informed"
    }

    fn on_step(&mut self, view: &MarketView, w: &World, _ev: &[Event]) -> Vec<Action> {
        let act = self.rng.gen_bool(self.participation);
        let v_hat = w.v + self.signal.sample(&mut self.rng);
        if !act || view.status != MarketStatus::Open {
            return Vec::new();
        }
        match Self::decide(v_hat, self.theta, view) {
            Some((side, price)) => {
                self.next += 1;
                vec![Action::Place(
                    OrderRequest::limit(AccountId(0), side, price, self.size)
                        .tif(TimeInForce::Ioc)
                        .req(self.next),
                )]
            }
            None => Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------

/// Trend chaser (§4.3). Keeps an EWMA of the mark mid's per-step change
/// (ticks/step, half-life `halflife_s`); when `|ewma| > threshold` and at least
/// `cooldown_steps` have passed since its last order, it sends an IOC for
/// `size` lots at the touch in the EWMA's direction. Uninformed: it never
/// sees `V`, and it pays the taker fee like anyone else. Active in Open.
pub struct MomentumTrader {
    alpha: f64,
    threshold: f64,
    size: Qty,
    cooldown: u64,
    ewma: f64,
    last_mid: Option<f64>,
    last_trade_step: Option<u64>,
    next: RequestId,
}

impl MomentumTrader {
    pub fn new(c: &MomentumConfig, dt: f64) -> Self {
        MomentumTrader {
            alpha: 1.0 - 0.5f64.powf(dt / c.halflife_s),
            threshold: c.threshold,
            size: c.size,
            cooldown: c.cooldown_steps,
            ewma: 0.0,
            last_mid: None,
            last_trade_step: None,
            next: 0,
        }
    }

    pub fn signal(&self) -> f64 {
        self.ewma
    }
}

impl Trader for MomentumTrader {
    fn kind(&self) -> &'static str {
        "momentum"
    }

    fn on_step(&mut self, view: &MarketView, _w: &World, _ev: &[Event]) -> Vec<Action> {
        if view.status != MarketStatus::Open {
            self.last_mid = None;
            return Vec::new();
        }
        let mid = view.mark_mid();
        if let Some(m0) = self.last_mid {
            self.ewma += self.alpha * ((mid - m0) - self.ewma);
        }
        self.last_mid = Some(mid);
        let cooled = self
            .last_trade_step
            .is_none_or(|s| view.step >= s + self.cooldown);
        if !cooled || self.ewma.abs() <= self.threshold {
            return Vec::new();
        }
        let (side, price) = if self.ewma > 0.0 {
            (Side::Buy, view.best_ask())
        } else {
            (Side::Sell, view.best_bid())
        };
        let Some(price) = price else {
            return Vec::new();
        };
        self.last_trade_step = Some(view.step);
        self.next += 1;
        vec![Action::Place(
            OrderRequest::limit(AccountId(0), side, price, self.size)
                .tif(TimeInForce::Ioc)
                .req(self.next),
        )]
    }
}

// ---------------------------------------------------------------------------

/// Adversarial stale-quote picker (§4.3). Low latency (≤ the MM's,
/// validated). Sees `V`; on a step where `|V_t − V_{t−1}| > jump_threshold`
/// it lifts every visible ask with `V − ask > min_edge + fee(ask)` and hits
/// every visible bid with `bid − V > min_edge + fee(bid)` (**fee-aware**, like
/// `InformedTrader`, M3 review), as one IOC per side, limit at the
/// worst qualifying price, at most `max_size` lots. Active in Open.
pub struct Sniper {
    jump_threshold: f64,
    min_edge: f64,
    max_size: Qty,
    last_v: Option<f64>,
    next: RequestId,
}

impl Sniper {
    pub fn new(c: &SniperConfig) -> Self {
        Sniper {
            jump_threshold: c.jump_threshold,
            min_edge: c.min_edge,
            max_size: c.max_size,
            last_v: None,
            next: 0,
        }
    }

    /// The decision rule, separated for testing: `(side, limit, qty)` per
    /// side with a qualifying quote. Assumes a jump was detected.
    pub fn decide(
        v: f64,
        min_edge: f64,
        max_size: Qty,
        view: &MarketView,
    ) -> Vec<(Side, Price, Qty)> {
        let mut out = Vec::new();
        let mut sweep = |side: Side, levels: &[crate::agent::BookLevel]| {
            let (mut limit, mut qty) = (None, 0u128);
            for l in levels {
                let p = l.price as f64;
                let edge = match side {
                    Side::Buy => v - p,
                    Side::Sell => p - v,
                };
                // Levels are best-first, so edges only shrink from here.
                if edge <= min_edge + view.taker_fee_ticks(l.price) {
                    break;
                }
                limit = Some(l.price);
                qty += l.qty;
            }
            if let Some(px) = limit {
                out.push((side, px, qty.min(u128::from(max_size)) as Qty));
            }
        };
        sweep(Side::Buy, &view.asks);
        sweep(Side::Sell, &view.bids);
        out
    }
}

impl Trader for Sniper {
    fn kind(&self) -> &'static str {
        "sniper"
    }

    fn on_step(&mut self, view: &MarketView, w: &World, _ev: &[Event]) -> Vec<Action> {
        let jumped = self
            .last_v
            .is_some_and(|v0| (w.v - v0).abs() > self.jump_threshold);
        self.last_v = Some(w.v);
        if !jumped || view.status != MarketStatus::Open {
            return Vec::new();
        }
        Self::decide(w.v, self.min_edge, self.max_size, view)
            .into_iter()
            .map(|(side, price, qty)| {
                self.next += 1;
                Action::Place(
                    OrderRequest::limit(AccountId(0), side, price, qty)
                        .tif(TimeInForce::Ioc)
                        .req(self.next),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::BookLevel;

    fn view(bid: Price, ask: Price, taker_tenth_bps: i32) -> MarketView {
        MarketView {
            step: 0,
            dt: 0.1,
            close_step: 100,
            status: MarketStatus::Open,
            bids: vec![BookLevel { price: bid, qty: 5 }],
            asks: vec![BookLevel { price: ask, qty: 5 }],
            trades: vec![],
            last_trade: None,
            mark_mid_x2: bid + ask,
            maker_fee_tenth_bps: 0,
            taker_fee_tenth_bps: taker_tenth_bps,
            own_orders: vec![],
            inventory: 0,
            can_quote: false,
            flatten: false,
            kill_switch: false,
        }
    }

    #[test]
    fn sniper_is_fee_aware_and_sweeps_only_stale_levels() {
        // V jumped to 10_010. Asks 10_000 (5), 10_006 (4), 10_009 (3); taker
        // fee 2 bp ≈ 2.0 ticks/lot; min_edge 1 → needs V − ask > ~3.
        let mut v = view(9_990, 10_000, 20);
        v.asks = vec![
            BookLevel {
                price: 10_000,
                qty: 5,
            },
            BookLevel {
                price: 10_006,
                qty: 4,
            },
            BookLevel {
                price: 10_009,
                qty: 3,
            },
        ];
        assert_eq!(
            Sniper::decide(10_010.0, 1.0, 100, &v),
            vec![(Side::Buy, 10_006, 9)],
            "10_009 has edge 1 < min_edge + fee"
        );
        // max_size caps the sweep.
        assert_eq!(
            Sniper::decide(10_010.0, 1.0, 6, &v),
            vec![(Side::Buy, 10_006, 6)]
        );
        // Edge 4 at 10_006 vs 1 + 2.0012 fee: trades; with a 4 bp fee it does not.
        let mut v4 = v.clone();
        v4.taker_fee_tenth_bps = 40;
        assert_eq!(
            Sniper::decide(10_010.0, 1.0, 100, &v4),
            vec![(Side::Buy, 10_000, 5)]
        );
        // Without fees the 10_009 level would still need edge > min_edge.
        let mut v0 = v.clone();
        v0.taker_fee_tenth_bps = 0;
        assert_eq!(
            Sniper::decide(10_010.0, 1.0, 100, &v0),
            vec![(Side::Buy, 10_006, 9)]
        );
        // Down-jump: stale bids are hit.
        assert_eq!(
            Sniper::decide(9_980.0, 1.0, 100, &view(9_990, 10_000, 20)),
            vec![(Side::Sell, 9_990, 5)]
        );
        // No stale quote, nothing to do.
        assert!(Sniper::decide(9_995.0, 1.0, 100, &view(9_990, 10_000, 20)).is_empty());
    }

    #[test]
    fn sniper_acts_only_on_jumps() {
        let c = SniperConfig {
            count: 1,
            latency: 1,
            jump_threshold: 3.0,
            min_edge: 1.0,
            max_size: 10,
        };
        let mut s = Sniper::new(&c);
        let v = view(9_990, 10_000, 0);
        let w = |x: f64| World {
            v: x,
            noise_buy_prob: 0.5,
        };
        assert!(
            s.on_step(&v, &w(10_000.0), &[]).is_empty(),
            "first step: no reference"
        );
        // A 2.9-tick move is not a jump even though the ask is stale by 2.9.
        assert!(s.on_step(&v, &w(10_002.9), &[]).is_empty());
        // A 3.1-tick move with V 6 above the ask is.
        assert_eq!(s.on_step(&v, &w(10_006.0), &[]).len(), 1);
    }

    #[test]
    fn momentum_follows_the_ewma_with_a_cooldown() {
        let c = MomentumConfig {
            count: 1,
            latency: 1,
            halflife_s: 0.1, // α = ½ per 0.1 s step
            threshold: 0.3,
            size: 2,
            cooldown_steps: 3,
        };
        let mut m = MomentumTrader::new(&c, 0.1);
        let w = World {
            v: 0.0,
            noise_buy_prob: 0.5,
        };
        let mut sent = Vec::new();
        for step in 0..8u64 {
            // Mid rises one tick per step.
            let mut v = view(9_990 + step, 10_000 + step, 0);
            v.step = step;
            sent.push(m.on_step(&v, &w, &[]).len());
        }
        // ewma: 0, .5, .75, ...; first trade at step 1, then every 3 steps.
        assert_eq!(sent, vec![0, 1, 0, 0, 1, 0, 0, 1]);
        // Falling mid: sells at the bid.
        let mut m = MomentumTrader::new(&c, 0.1);
        let mut last = Vec::new();
        // ewma after step 1 is −1: it sells at once (step 2 is cooling down).
        for step in 0..2u64 {
            let mut v = view(9_990 - 2 * step, 10_000 - 2 * step, 0);
            v.step = step;
            last = m.on_step(&v, &w, &[]);
        }
        match &last[..] {
            [Action::Place(r)] => assert_eq!((r.side, r.price), (Side::Sell, Some(9_988))),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn informed_requires_edge_above_theta_plus_taker_fee() {
        // Ask 10_000, taker fee 2 bp = 2.0 ticks/lot, theta 3: needs V̂ − ask > 5.
        let v = view(9_990, 10_000, 20);
        assert_eq!(
            InformedTrader::decide(10_004.0, 3.0, &v),
            None,
            "edge 4 > θ but < θ + fee"
        );
        assert_eq!(
            InformedTrader::decide(10_005.0, 3.0, &v),
            None,
            "edge must be strictly greater"
        );
        assert_eq!(
            InformedTrader::decide(10_005.5, 3.0, &v),
            Some((Side::Buy, 10_000))
        );
        // Without fees the same 4-tick edge trades: the fee is what blocked it.
        assert_eq!(
            InformedTrader::decide(10_004.0, 3.0, &view(9_990, 10_000, 0)),
            Some((Side::Buy, 10_000))
        );
        // Sell side, symmetric: bid 9_990 needs V̂ < 9_990 − 3 − 1.998.
        assert_eq!(InformedTrader::decide(9_985.1, 3.0, &v), None);
        assert_eq!(
            InformedTrader::decide(9_984.9, 3.0, &v),
            Some((Side::Sell, 9_990))
        );
    }
}
