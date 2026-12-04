//! Exogenous trader population (spec §4.3). Unlike an [`crate::agent::Agent`],
//! a trader also sees a [`World`] (the fundamental `V`), and owns its own
//! ChaCha8 stream (§4.2).
//!
//! Implemented at M4: `LiquidityProvider`, `NoiseTrader`, `InformedTrader`.
//! `MomentumTrader` and `Sniper` arrive in M8.

use crate::agent::{Action, MarketView};
use crate::config::{InformedConfig, LiquidityProviderConfig, NoiseConfig};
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
