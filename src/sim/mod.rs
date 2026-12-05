//! Deterministic discrete-time simulator (spec §4).
//!
//! Each step `t` runs, in order (§4.1):
//! 1. **fundamental**: `V_t` advances on its own RNG stream;
//! 2. **deliver** every action with `arrival_step == t`, by
//!    `(arrival_step, submit_seq)`; market-maker actions pass the risk gate
//!    first; events go to the ledger and to their owners;
//! 3. **observe and decide**: each participant, in an order shuffled by the
//!    shuffle stream, gets a [`MarketView`] (plus [`World`] for exogenous
//!    traders only) and its own events; its actions are queued for
//!    `t + latency`;
//! 4. **session control**: if the status for `t + 1` differs, `SetStatus`.
//!
//! RNG streams (§4.2): ChaCha8, one per participant plus one for the
//! fundamental and one for the shuffle, each seeded from a hash of
//! `(master_seed, stream_id)`. A participant's `stream_id` is
//! `(kind << 32) | index_within_kind`, so it does not shift when other kinds
//! or the market maker change: exogenous randomness is identical across
//! strategies for a seed (paired comparisons, §8).

pub mod fundamental;
pub mod latency;
pub mod session;
pub mod traders;

use crate::agent::{build_strategy, Action, Agent, BookLevel, MarketView, PublicTrade};
use crate::config::{RunConfig, CASH_SCALE};
use crate::engine::{
    AccountId, Command, Engine, EngineParams, Event, MarketStatus, OrderId, Price,
    SequencedCommand, Side,
};
use crate::ledger::{Fees, Ledger};
use crate::metrics::{EnvTracker, MmTracker, RunId, RunResult, Taker, Totals};
use crate::risk::{GateCtx, RiskGate};
use fundamental::Fundamental;
use latency::LatencyQueue;
use rand::seq::SliceRandom;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use session::{flatten_at, status_at, Warmup};
use traders::{
    InformedTrader, LiquidityProvider, MomentumTrader, NoiseTrader, Sniper, Trader, World,
};

// ---------------------------------------------------------------------------
// RNG streams
// ---------------------------------------------------------------------------

/// Stream kinds. Never renumber: it would change every seeded result.
pub mod stream {
    pub const FUNDAMENTAL: u64 = 1 << 32;
    pub const SHUFFLE: u64 = 2 << 32;
    pub const LIQUIDITY_PROVIDER: u64 = 10;
    pub const NOISE: u64 = 11;
    pub const INFORMED: u64 = 12;
    pub const MOMENTUM: u64 = 13;
    pub const SNIPER: u64 = 14;
    /// Competing market makers (`Simulation::add_competitor`; no RNG stream).
    pub const COMPETITOR: u64 = 15;
    /// Traders added with `Simulation::add_trader` (no RNG stream).
    pub const EXTERNAL: u64 = 99;

    pub fn participant(kind: u64, index: u64) -> u64 {
        (kind << 32) | index
    }
}

fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// `ChaCha8Rng::seed_from_u64(hash(master_seed, stream_id))`.
pub fn derive_rng(master_seed: u64, stream_id: u64) -> ChaCha8Rng {
    ChaCha8Rng::seed_from_u64(splitmix64(splitmix64(master_seed) ^ stream_id))
}

// ---------------------------------------------------------------------------
// Participants
// ---------------------------------------------------------------------------

enum Who {
    Mm(Box<dyn Agent>),
    Trader(Box<dyn Trader>),
}

struct Participant {
    who: Who,
    /// Stream kind (`stream::*`), or 0 for the MM.
    kind: u64,
    account: AccountId,
    latency: u64,
    /// Own events since the last `on_step`.
    inbox: Vec<Event>,
}

/// The market maker is always participant 0 (account 1).
const MM: usize = 0;

fn account_of(index: usize) -> AccountId {
    AccountId(index as u32 + 1)
}

fn index_of(account: AccountId) -> Option<usize> {
    (account.0 as usize).checked_sub(1)
}

/// Build the population from config: the MM, then every trader kind with
/// `count > 0`. Kinds not implemented yet are refused with an error.
fn population(
    cfg: &RunConfig,
    strategy: Box<dyn Agent>,
    seed: u64,
) -> Result<Vec<Participant>, String> {
    let t = &cfg.regime.traders;
    let dt = cfg.base.sim.dt;
    let mut ps = vec![Participant {
        who: Who::Mm(strategy),
        kind: 0,
        account: account_of(MM),
        latency: cfg.base.sim.mm_latency,
        inbox: Vec::new(),
    }];
    let mut add =
        |kind: u64, count: u32, latency: u64, make: &dyn Fn(ChaCha8Rng) -> Box<dyn Trader>| {
            for i in 0..count as u64 {
                let rng = derive_rng(seed, stream::participant(kind, i));
                let n = ps.len();
                ps.push(Participant {
                    who: Who::Trader(make(rng)),
                    kind,
                    account: account_of(n),
                    latency,
                    inbox: Vec::new(),
                });
            }
        };
    let lp = &t.liquidity_provider;
    add(stream::LIQUIDITY_PROVIDER, lp.count, lp.latency, &|r| {
        Box::new(LiquidityProvider::new(lp, r))
    });
    let nz = &t.noise;
    add(stream::NOISE, nz.count, nz.latency, &|r| {
        Box::new(NoiseTrader::new(nz, dt, r))
    });
    let inf = &t.informed;
    add(stream::INFORMED, inf.count, inf.latency, &|r| {
        Box::new(InformedTrader::new(inf, r))
    });
    let mo = &t.momentum;
    add(stream::MOMENTUM, mo.count, mo.latency, &|_| {
        Box::new(MomentumTrader::new(mo, dt))
    });
    let sn = &t.sniper;
    add(stream::SNIPER, sn.count, sn.latency, &|_| {
        Box::new(Sniper::new(sn))
    });
    Ok(ps)
}

// ---------------------------------------------------------------------------
// Mark policy and views
// ---------------------------------------------------------------------------

/// §6 mark policy, ×2: `bid + ask` if both sides exist, else `2·last_trade`,
/// else `2·initial_reference`.
pub fn mark_mid_x2(engine: &Engine, last_trade: Option<Price>, initial_reference: Price) -> u64 {
    match (engine.book().best_bid(), engine.book().best_ask()) {
        (Some(b), Some(a)) => b + a,
        _ => 2 * last_trade.unwrap_or(initial_reference),
    }
}

/// Market-wide part of a view, built once per step.
#[derive(Clone)]
struct PublicState {
    step: u64,
    status: MarketStatus,
    bids: Vec<BookLevel>,
    asks: Vec<BookLevel>,
    trades: Vec<PublicTrade>,
    last_trade: Option<Price>,
    mark_mid_x2: u64,
}

/// Build a participant's view. Takes no fundamental: the type system keeps
/// `V` out of every `MarketView` (see `tests/market_view.rs`).
pub fn market_view(
    cfg: &RunConfig,
    engine: &Engine,
    ledger: &Ledger,
    account: AccountId,
    public: &PublicStateRef,
    can_quote: bool,
) -> MarketView {
    let p = &public.0;
    let fees = ledger.fees();
    MarketView {
        step: p.step,
        dt: cfg.base.sim.dt,
        close_step: cfg.base.sim.close_step,
        status: p.status,
        bids: p.bids.clone(),
        asks: p.asks.clone(),
        trades: p.trades.clone(),
        last_trade: p.last_trade,
        mark_mid_x2: p.mark_mid_x2,
        maker_fee_tenth_bps: fees.maker_tenth_bps,
        taker_fee_tenth_bps: fees.taker_tenth_bps,
        own_orders: engine.book().orders_of(account),
        inventory: ledger.account(account).inventory,
        can_quote,
        flatten: flatten_at(&cfg.base.sim, p.step),
        // Set by the simulator for the MM only.
        kill_switch: false,
    }
}

/// Opaque handle so `market_view` can be public without exposing internals.
pub struct PublicStateRef(PublicState);

fn public_state(
    cfg: &RunConfig,
    engine: &Engine,
    step: u64,
    trades: Vec<PublicTrade>,
    last_trade: Option<Price>,
) -> PublicState {
    let depth = cfg.base.sim.book_depth;
    let level = |(price, qty)| BookLevel { price, qty };
    PublicState {
        step,
        status: engine.status(),
        bids: engine
            .book()
            .depth(Side::Buy, depth)
            .into_iter()
            .map(level)
            .collect(),
        asks: engine
            .book()
            .depth(Side::Sell, depth)
            .into_iter()
            .map(level)
            .collect(),
        trades,
        last_trade,
        mark_mid_x2: mark_mid_x2(engine, last_trade, cfg.base.engine.initial_reference),
    }
}

/// Hide the counterparty in a fill routed to `me`: an agent learns that it
/// traded, not with whom (no informed-trader identity leak).
fn redact(e: &Event, me: AccountId) -> Event {
    let mut e = e.clone();
    if let Event::Fill {
        maker_account,
        taker_account,
        maker_order_id,
        taker_order_id,
        ..
    } = &mut e
    {
        if *maker_account != me {
            *maker_account = AccountId(0);
            *maker_order_id = OrderId(0);
        }
        if *taker_account != me {
            *taker_account = AccountId(0);
            *taker_order_id = OrderId(0);
        }
    }
    e
}

fn to_command(action: Action, account: AccountId) -> Command {
    match action {
        Action::Place(mut r) => {
            r.account = account;
            Command::Place(r)
        }
        Action::Cancel(order_id) => Command::Cancel { account, order_id },
        Action::ReduceQty(order_id, new_qty) => Command::ReduceQty {
            account,
            order_id,
            new_qty,
        },
        Action::Replace(order_id, price, qty, request_id) => Command::Replace {
            request_id,
            account,
            order_id,
            price,
            qty,
        },
    }
}

// ---------------------------------------------------------------------------
// The session
// ---------------------------------------------------------------------------

/// Everything one session produces.
pub struct SessionOutput {
    pub result: RunResult,
    /// MM decision latency: wall-clock, so kept out of `result`.
    pub latency: crate::metrics::LatencyStats,
    /// Number of commands applied.
    pub commands: usize,
    /// The command stream and event digest, if recording was on (§9).
    pub recording: Option<crate::replay::Recording>,
    pub v_path_len: usize,
    /// Per-step trace of the primary MM, if tracing was on (`report.html`).
    pub trace: Option<Vec<TraceStep>>,
    /// Lots traded by each competing MM (`add_competitor` order).
    pub competitor_qty: Vec<u64>,
    /// Each competing MM's own results (`add_competitor` order).
    pub competitors: Vec<CompetitorResult>,
}

/// A competing MM's results in a shared-market session.
#[derive(Debug, Clone, PartialEq)]
pub struct CompetitorResult {
    /// `Agent::name()`.
    pub strategy: String,
    /// Lots traded (maker + taker).
    pub qty: u64,
    /// Cash + inventory × V at close (ticks·lots).
    pub pnl_v: f64,
    /// Mean markout vs V per lot at each `sim.markout_horizons` entry.
    pub markout_v: Vec<f64>,
}

/// A competing MM's state during a session.
struct Competitor {
    /// Participant index.
    idx: usize,
    gate: RiskGate,
    qty: u64,
    /// `(step, bought, price, qty)`.
    fills: Vec<(u64, bool, u64, u64)>,
}

/// One step of the primary MM's trace (`Simulation::trace`), sampled after
/// deliveries, before decisions.
#[derive(Debug, Clone, PartialEq)]
pub struct TraceStep {
    pub step: u64,
    pub v: f64,
    pub mark_mid: f64,
    /// Best own resting bid / ask.
    pub bid: Option<Price>,
    pub ask: Option<Price>,
    pub inventory: i64,
    /// Cash + inventory·V (ticks·lots).
    pub pnl_v: f64,
    /// Own fills this step: `(bought, price, qty)`.
    pub fills: Vec<(bool, Price, u64)>,
}

pub struct Simulation<'a> {
    cfg: &'a RunConfig,
    engine: Engine,
    ledger: Ledger,
    gate: RiskGate,
    fundamental: Fundamental,
    fund_rng: ChaCha8Rng,
    shuffle_rng: ChaCha8Rng,
    participants: Vec<Participant>,
    queue: LatencyQueue,
    warmup: Warmup,
    seq: u64,
    last_trade: Option<Price>,
    tracker: MmTracker,
    env: EnvTracker,
    /// The MM's active window (warmup over, market open) has started.
    active: bool,
    /// `V` this step (for the taker-edge statistics).
    cur_v: f64,
    recording: Option<crate::replay::Recording>,
    trace: Option<Vec<TraceStep>>,
    /// Fills of the primary MM in the current step (for the trace).
    step_fills: Vec<(bool, Price, u64)>,
    /// Competing MMs.
    competitors: Vec<Competitor>,
}

impl<'a> Simulation<'a> {
    pub fn new(cfg: &'a RunConfig, strategy: &str, seed: u64, fees: Fees) -> Result<Self, String> {
        let agent = build_strategy(strategy, &cfg.base)?;
        Self::with_agent(cfg, agent, seed, fees)
    }

    /// Run with any [`Agent`] (external agents plug in here).
    pub fn with_agent(
        cfg: &'a RunConfig,
        agent: Box<dyn Agent>,
        seed: u64,
        fees: Fees,
    ) -> Result<Self, String> {
        cfg.validate().map_err(|e| e.join("; "))?;
        let mut fund_rng = derive_rng(seed, stream::FUNDAMENTAL);
        let fundamental = Fundamental::new(cfg, &mut fund_rng);
        Ok(Simulation {
            cfg,
            engine: Engine::new(EngineParams::from_config(&cfg.base.engine)),
            ledger: Ledger::new(fees),
            gate: RiskGate::new(&cfg.base.risk),
            fundamental,
            fund_rng,
            shuffle_rng: derive_rng(seed, stream::SHUFFLE),
            participants: population(cfg, agent, seed)?,
            queue: LatencyQueue::default(),
            warmup: Warmup::new(&cfg.base.sim),
            seq: 0,
            last_trade: None,
            tracker: MmTracker::default(),
            env: EnvTracker::default(),
            active: false,
            cur_v: 0.0,
            recording: None,
            trace: None,
            step_fills: Vec::new(),
            competitors: Vec::new(),
        })
    }

    /// Record a per-step trace of the primary MM (`report.html`).
    pub fn trace(mut self) -> Self {
        self.trace = Some(Vec::new());
        self
    }

    /// Add a competing market maker (robustness check, bench-full only). It
    /// is a full MM: same latency and warmup as the primary, its own risk
    /// gate and kill switch from the same `[risk]` config, and it sees the
    /// same `MarketView` shape. Its results are not tracked except for its
    /// traded volume. Adding participants changes the shuffle permutation,
    /// so the run is not step-identical to the single-MM run of the seed (V
    /// and every trader's own RNG stream are).
    pub fn add_competitor(&mut self, agent: Box<dyn Agent>) {
        let n = self.participants.len();
        self.participants.push(Participant {
            who: Who::Mm(agent),
            kind: stream::COMPETITOR,
            account: account_of(n),
            latency: self.cfg.base.sim.mm_latency,
            inbox: Vec::new(),
        });
        self.competitors.push(Competitor {
            idx: n,
            gate: RiskGate::new(&self.cfg.base.risk),
            qty: 0,
            fills: Vec::new(),
        });
    }

    fn competitor(&self, i: usize) -> Option<usize> {
        self.competitors.iter().position(|c| c.idx == i)
    }

    /// Record every engine command and digest every event (`run --record`,
    /// spec §9). Off by default: the bench does not pay for it.
    pub fn record(mut self) -> Self {
        self.recording = Some(crate::replay::Recording::default());
        self
    }

    /// Add an extra exogenous trader (tests and external scenarios: a huge
    /// market order, a scripted flow). It gets the next account, the given
    /// latency, and is treated as an uninformed taker in the statistics.
    pub fn add_trader(&mut self, trader: Box<dyn Trader>, latency: u64) {
        let n = self.participants.len();
        self.participants.push(Participant {
            who: Who::Trader(trader),
            kind: stream::EXTERNAL,
            account: account_of(n),
            latency: latency.max(1),
            inbox: Vec::new(),
        });
    }

    pub fn fundamental(&self) -> &Fundamental {
        &self.fundamental
    }

    fn apply(&mut self, cmd: Command) -> Vec<Event> {
        self.seq += 1;
        let sc = SequencedCommand { seq: self.seq, cmd };
        let ev = self.engine.apply(&sc);
        if let Some(r) = &mut self.recording {
            r.push(&sc, &ev);
        }
        self.ledger.apply_events(&ev);
        ev
    }

    /// Route events to owners (redacted) and the tape; record MM fills.
    fn route(&mut self, step: u64, ev: &[Event], tape: &mut Vec<PublicTrade>) {
        let mm = self.participants[MM].account;
        for e in ev {
            let mut owners: [Option<AccountId>; 2] = [None, None];
            match *e {
                Event::Fill {
                    maker_account,
                    taker_account,
                    taker_side,
                    price,
                    qty,
                    ..
                } => {
                    tape.push(PublicTrade {
                        price,
                        qty,
                        taker_side,
                    });
                    self.last_trade = Some(price);
                    owners = [Some(maker_account), Some(taker_account)];
                    let mm_in = maker_account == mm || taker_account == mm;
                    if mm_in {
                        let mm_bought = (taker_account == mm) == (taker_side == Side::Buy);
                        self.tracker.fill(step, mm_bought, price, qty);
                        if self.trace.is_some() {
                            self.step_fills.push((mm_bought, price, qty));
                        }
                    }
                    for c in &mut self.competitors {
                        let a = account_of(c.idx);
                        if maker_account == a || taker_account == a {
                            c.qty += qty;
                            let bought = (taker_account == a) == (taker_side == Side::Buy);
                            c.fills.push((step, bought, price, qty));
                        }
                    }
                    if self.active {
                        let taker = match index_of(taker_account)
                            .and_then(|i| self.participants.get(i))
                            .map(|p| p.kind)
                        {
                            _ if taker_account == mm => Taker::Mm,
                            Some(stream::INFORMED) => Taker::Informed,
                            Some(stream::MOMENTUM) => Taker::Momentum,
                            Some(stream::SNIPER) => Taker::Sniper,
                            _ => Taker::Other,
                        };
                        let edge = match taker_side {
                            Side::Buy => self.cur_v - price as f64,
                            Side::Sell => price as f64 - self.cur_v,
                        };
                        let fee =
                            self.ledger.fees().taker_tenth_bps as f64 * price as f64 / 100_000.0;
                        self.env.trade(qty, mm_in, taker, edge, fee);
                    }
                }
                Event::Accepted { account, .. }
                | Event::Cancelled { account, .. }
                | Event::Expired { account, .. }
                | Event::Reduced { account, .. } => owners[0] = Some(account),
                Event::Rejected { account, .. } => {
                    owners[0] = Some(account);
                    if account == mm {
                        self.tracker.engine_rejects += 1;
                    }
                }
                Event::StatusChanged { .. } => {}
            }
            for a in owners.into_iter().flatten() {
                if let Some(p) = index_of(a).and_then(|i| self.participants.get_mut(i)) {
                    p.inbox.push(redact(e, a));
                }
            }
        }
    }

    /// Update the kill switch; on a trip, cancel every MM order at once.
    fn kill_switch(&mut self, t: u64, tape: &mut Vec<PublicTrade>) {
        let account = self.participants[MM].account;
        let mark = mark_mid_x2(
            &self.engine,
            self.last_trade,
            self.cfg.base.engine.initial_reference,
        );
        let mtm = self.ledger.mtm_ticks(account, mark);
        let tox = match &self.participants[MM].who {
            Who::Mm(a) => a.toxicity(),
            Who::Trader(_) => None,
        };
        if self.gate.observe(t, mtm, tox).is_some() {
            for o in self.engine.book().orders_of(account) {
                let ev = self.apply(Command::Cancel {
                    account,
                    order_id: o.id,
                });
                self.route(t, &ev, tape);
            }
        }
    }

    /// Competitors' kill switches (same rule as the primary MM's).
    fn competitor_kill_switches(&mut self, t: u64, tape: &mut Vec<PublicTrade>) {
        let mark = mark_mid_x2(
            &self.engine,
            self.last_trade,
            self.cfg.base.engine.initial_reference,
        );
        for k in 0..self.competitors.len() {
            let i = self.competitors[k].idx;
            let account = self.participants[i].account;
            let mtm = self.ledger.mtm_ticks(account, mark);
            let tox = match &self.participants[i].who {
                Who::Mm(a) => a.toxicity(),
                Who::Trader(_) => None,
            };
            if self.competitors[k].gate.observe(t, mtm, tox).is_some() {
                for o in self.engine.book().orders_of(account) {
                    let ev = self.apply(Command::Cancel {
                        account,
                        order_id: o.id,
                    });
                    self.route(t, &ev, tape);
                }
            }
        }
    }

    /// Full book invariants and full ledger reconciliation (O(book + fills)).
    fn full_checks(&self, at: &str) {
        if let Err(e) = self.engine.check_invariants() {
            panic!("{at}: {e}");
        }
        if let Err(e) = self.ledger.check_invariants() {
            panic!("{at}: {e}");
        }
    }

    fn set_status(&mut self, status: MarketStatus, step: u64) {
        let ev = self.apply(Command::SetStatus(status));
        self.route(step, &ev, &mut Vec::new());
    }

    /// Run the whole session.
    pub fn run(mut self, id: RunId) -> SessionOutput {
        let s = self.cfg.base.sim.clone();
        if status_at(&s, 0) != MarketStatus::PreOpen {
            self.set_status(status_at(&s, 0), 0);
        }
        for t in 0..s.close_step {
            // 1. Fundamental.
            let v = self.fundamental.step(t, &mut self.fund_rng);
            self.cur_v = v;

            // 2. Deliver.
            let mut tape = Vec::new();
            for (owner, action) in self.queue.due(t) {
                let account = self.participants[owner].account;
                if owner == MM {
                    self.tracker.messages += 1;
                    if matches!(action, Action::Place(_) | Action::Replace(..)) {
                        self.tracker.quotes += 1;
                    }
                    let own = self.engine.book().orders_of(account);
                    let ctx = GateCtx {
                        step: t,
                        inventory: self.ledger.account(account).inventory,
                        own: &own,
                        mark_mid_x2: mark_mid_x2(
                            &self.engine,
                            self.last_trade,
                            self.cfg.base.engine.initial_reference,
                        ),
                        flatten: flatten_at(&s, t),
                    };
                    if let Err(reason) = self.gate.check(&action, &ctx) {
                        // (primary MM)
                        self.tracker.gate_rejects += 1;
                        let (request_id, order_id) = match &action {
                            Action::Place(r) => (Some(r.request_id), None),
                            Action::Replace(id, _, _, r) => (Some(*r), Some(*id)),
                            Action::Cancel(id) | Action::ReduceQty(id, _) => (None, Some(*id)),
                        };
                        self.participants[MM].inbox.push(Event::Rejected {
                            request_id,
                            account,
                            order_id,
                            reason,
                        });
                        continue;
                    }
                }
                if let Some(k) = self.competitor(owner) {
                    let own = self.engine.book().orders_of(account);
                    let ctx = GateCtx {
                        step: t,
                        inventory: self.ledger.account(account).inventory,
                        own: &own,
                        mark_mid_x2: mark_mid_x2(
                            &self.engine,
                            self.last_trade,
                            self.cfg.base.engine.initial_reference,
                        ),
                        flatten: flatten_at(&s, t),
                    };
                    if let Err(reason) = self.competitors[k].gate.check(&action, &ctx) {
                        let (request_id, order_id) = match &action {
                            Action::Place(r) => (Some(r.request_id), None),
                            Action::Replace(id, _, _, r) => (Some(*r), Some(*id)),
                            Action::Cancel(id) | Action::ReduceQty(id, _) => (None, Some(*id)),
                        };
                        self.participants[owner].inbox.push(Event::Rejected {
                            request_id,
                            account,
                            order_id,
                            reason,
                        });
                        continue;
                    }
                }
                let ev = self.apply(to_command(action, account));
                self.route(t, &ev, &mut tape);
            }
            // Kill switch (§7): evaluated on MTM@mark once the MM is active.
            if self.active {
                self.kill_switch(t, &mut tape);
                if !self.competitors.is_empty() {
                    self.competitor_kill_switches(t, &mut tape);
                }
            }
            if let Err(e) = self.ledger.check_conservation() {
                panic!("step {t}: {e}");
            }
            if t % s.invariant_every == 0 {
                self.full_checks(&format!("step {t}"));
            }

            // 3. Observe and decide.
            let can_quote =
                self.warmup.observe(t, self.engine.status(), tape.len()) && t < s.close_step;
            self.active = can_quote;
            if can_quote {
                let book = self.engine.book();
                let fee = self.cfg.base.engine.initial_reference as f64
                    * self.ledger.fees().taker_tenth_bps as f64
                    / 100_000.0;
                self.env.sample(
                    v,
                    book.best_bid(),
                    book.best_ask(),
                    self.cfg.regime.traders.informed.theta + fee,
                );
            }
            let public = PublicStateRef(public_state(
                self.cfg,
                &self.engine,
                t,
                tape,
                self.last_trade,
            ));
            let mm_acct = self.participants[MM].account;
            let mark_x2 = public.0.mark_mid_x2;
            let inv = self.ledger.account(mm_acct).inventory;
            let cash = self.ledger.account(mm_acct).cash as f64 / CASH_SCALE as f64;
            self.tracker.sample(
                v,
                mark_x2,
                inv,
                cash + inv as f64 * v,
                self.ledger.mtm_ticks(mm_acct, mark_x2),
            );
            if let Some(tr) = &mut self.trace {
                let own = self.engine.book().orders_of(mm_acct);
                let best = |side: Side| own.iter().filter(move |o| o.side == side).map(|o| o.price);
                tr.push(TraceStep {
                    step: t,
                    v,
                    mark_mid: mark_x2 as f64 / 2.0,
                    bid: best(Side::Buy).max(),
                    ask: best(Side::Sell).min(),
                    inventory: inv,
                    pnl_v: cash + inv as f64 * v,
                    fills: std::mem::take(&mut self.step_fills),
                });
            }
            // Obligation presence (§7.1): active, not in flatten mode.
            if can_quote && !flatten_at(&s, t) {
                let ob = &self.cfg.base.obligation;
                let own = self.engine.book().orders_of(mm_acct);
                let quote = crate::metrics::two_sided_quote(&own, ob.min_size_lots);
                self.tracker.presence(quote, ob);
            }

            let world = World {
                v,
                noise_buy_prob: self
                    .fundamental
                    .noise_buy_prob(t, self.cfg.regime.traders.noise.buy_prob),
            };
            let mut order: Vec<usize> = (0..self.participants.len()).collect();
            order.shuffle(&mut self.shuffle_rng);
            for i in order {
                let account = self.participants[i].account;
                let is_mm = i == MM;
                let comp = self.competitor(i);
                let mut view = market_view(
                    self.cfg,
                    &self.engine,
                    &self.ledger,
                    account,
                    &public,
                    (is_mm || comp.is_some()) && can_quote,
                );
                view.kill_switch = match comp {
                    Some(k) => self.competitors[k].gate.killed().is_some(),
                    None => is_mm && self.gate.killed().is_some(),
                };
                let p = &mut self.participants[i];
                let inbox = std::mem::take(&mut p.inbox);
                let actions = match &mut p.who {
                    Who::Mm(agent) if is_mm => {
                        let clock = std::time::Instant::now();
                        let a = agent.on_step(&view, &inbox);
                        self.tracker
                            .decision_ns
                            .push(clock.elapsed().as_nanos() as u64);
                        a
                    }
                    Who::Mm(agent) => agent.on_step(&view, &inbox),
                    Who::Trader(tr) => tr.on_step(&view, &world, &inbox),
                };
                let latency = p.latency;
                if comp.is_some() && !can_quote {
                    continue;
                }
                if is_mm && !can_quote {
                    // Warmup: the MM observes only.
                    self.tracker.warmup_dropped += actions.len() as u64;
                    continue;
                }
                if is_mm
                    && self.tracker.first_quote.is_none()
                    && actions.iter().any(|a| matches!(a, Action::Place(_)))
                {
                    self.tracker.first_quote = Some(t);
                }
                for a in actions {
                    self.queue.submit(t + latency, i, a);
                }
            }

            // 4. Session control.
            let next = status_at(&s, t + 1);
            if next != self.engine.status() {
                self.set_status(next, t);
            }
        }

        // Close: inventory marked at V_close (pnl_v) and at the closing mark.
        self.full_checks("at close");
        let mm = self.ledger.account(self.participants[MM].account);
        let v_close = self.fundamental.value();
        let mark_close = mark_mid_x2(
            &self.engine,
            self.last_trade,
            self.cfg.base.engine.initial_reference,
        );
        let cash = mm.cash as f64 / CASH_SCALE as f64;
        let totals = Totals {
            pnl_v: cash + mm.inventory as f64 * v_close,
            pnl_mark: self
                .ledger
                .mtm_ticks(self.participants[MM].account, mark_close),
            fees: mm.fees_paid as f64 / CASH_SCALE as f64,
            maker_qty: mm.maker_qty,
            taker_qty: mm.taker_qty,
            close_inv: mm.inventory,
            public_trades: self.warmup.trades_seen(),
            v_close,
        };
        let env = self.env.finish(self.warmup.timed_out());
        self.tracker.kill = self.gate.killed().map(|(t, r)| (t, r.as_str()));
        let latency = self.tracker.latency();
        let agent_report = match &self.participants[MM].who {
            Who::Mm(a) => a.report(),
            Who::Trader(_) => crate::agent::AgentReport::default(),
        };
        let competitors: Vec<CompetitorResult> = self
            .competitors
            .iter()
            .map(|c| {
                let acct = self.ledger.account(self.participants[c.idx].account);
                CompetitorResult {
                    strategy: match &self.participants[c.idx].who {
                        Who::Mm(a) => a.name().to_string(),
                        Who::Trader(_) => String::new(),
                    },
                    qty: c.qty,
                    pnl_v: acct.cash as f64 / CASH_SCALE as f64 + acct.inventory as f64 * v_close,
                    markout_v: self.tracker.v_markouts(&c.fills, &s.markout_horizons),
                }
            })
            .collect();
        let result = self.tracker.finish(
            id,
            &s.markout_horizons,
            self.cfg.base.toxicity.markout_horizon_steps,
            self.cfg.base.risk.max_inv,
            self.cfg.base.obligation.min_presence,
            totals,
            env,
            agent_report,
        );
        SessionOutput {
            result,
            latency,
            commands: self.seq as usize,
            recording: self.recording.take(),
            v_path_len: s.close_step as usize,
            trace: self.trace.take(),
            competitor_qty: self.competitors.iter().map(|c| c.qty).collect(),
            competitors,
        }
    }
}
