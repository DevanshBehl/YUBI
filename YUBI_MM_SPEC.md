# Yubi Challenge, Problem 3: Adversarial Market-Making Agent (Build Spec)

> **For Claude Code.** This is the build spec for a new Rust repo. It reuses the *design* of the Atlas matching engine (`wallet/services/matching`) but none of its infrastructure. Build it in the milestone order in §12. Anything marked **MUST** is an evaluation requirement. Don't deviate from it without asking. Keep a running `AI_LOG.md` (see §11).

---

## 0. What we're building and how it's graded

The deliverable is a deterministic, in-process market simulator: a limit-order-book exchange plus a population of trader agents. It also includes a market-making agent that quotes both sides profitably while defending against adverse selection, and a benchmark harness that proves it statistically.

Grading weights (from the brief):

| Criterion | Weight | What it means for this codebase |
|---|---|---|
| Correctness & invariants | 35% | Property tests on the engine, ledger, risk gate and strategy; no invariant ever violated under stress |
| Engineering rigour | 25% | Clean modules, pinned build, one-command run, documented |
| Quant depth | 20% | Avellaneda–Stoikov vs. a naive baseline across seeds and regimes, with confidence intervals and paired tests |
| Defence | 20% | Every parameter in config; every formula explainable |

The brief's **hard rules (MUST):**
- `make run` builds the image from scratch and runs end to end on sample data in **≤ 3 min**, *including* the build.
- Dependencies are strictly pinned: commit `Cargo.lock`, use `--locked` and a pinned toolchain.
- No hardcoded or overfitted logic. Results are reported on **held-out seeds and a held-out regime**.
- Repo layout: `README.md`, `SUBMISSION.md`, `Dockerfile`, `src/`, `tests/` at the root (folder name `yubi-challenge-<name>`).

---

## 1. Explicitly out of scope (do NOT port from Atlas)

Atlas has HTTP/axum, Ed25519 auth, the Redis Stream, the WAL/fsync journal, snapshots, failover/epochs, the lookup index and tokio. **None of it goes in.** It doesn't serve the grading and it would blow the 3-minute build. The engine is a library called synchronously by the simulator. **No `tokio`, `axum`, `redis` or crypto crates.**

Also out: stop, iceberg and GTD orders, multi-market support, and fees as a separate settlement service (fees are applied in the ledger, §6).

---

## 2. Crate layout

Single crate at the repo root.

```
Cargo.toml  Cargo.lock  rust-toolchain.toml  Makefile  Dockerfile
configs/
  base.toml                 # engine, ledger, risk, strategy defaults
  regimes/{calm,trending,volatile,toxic}.toml   # tuning regimes
  regimes/heldout_flash.toml                    # NEVER used for tuning
src/
  main.rs                   # CLI: run | bench | replay
  lib.rs
  config.rs                 # serde+toml, validated at load
  engine/{mod.rs, types.rs, book.rs}            # CLOB (§3)
  sim/{mod.rs, fundamental.rs, latency.rs, traders.rs, session.rs}  # (§4)
  agent/{mod.rs, naive.rs, avellaneda.rs, estimators.rs, toxicity.rs} # (§5)
  risk.rs                   # pre-trade gate + kill switch (§7)
  ledger.rs                 # cash/inventory/fees/PnL (§6)
  metrics.rs                # markouts, Sharpe, drawdown, CI, paired tests (§8)
  bench.rs                  # seeds × regimes × strategies runner (§8)
tests/
  engine_props.rs  ledger_props.rs  risk_props.rs  strategy_props.rs
  determinism.rs   adversarial.rs   golden.rs
benches/engine.rs           # criterion (dev-only)
```

**Dependencies (MUST stay this small):** `rand = "0.8"`, `rand_chacha = "0.3"`, `rand_distr = "0.4"`, `serde` (derive), `toml`. Dev-only: `proptest`, `criterion`. Use exact versions (`=x.y.z`) in `Cargo.toml`.

Use **ChaCha8Rng** everywhere. It is reproducible across platforms and versions, unlike `StdRng`. Use parallelism only via `std::thread::scope` in the bench runner, with no rayon.

---

## 3. Matching engine (port the Atlas design and fix its bugs)

### 3.1 Keep from Atlas (proven design)

- **Integer fixed-point only. No floats in `engine/` or `ledger.rs`.** Simplification: **price is `u64` ticks and qty is `u64` lots**, so tick and lot violations are impossible by construction. Strategy floats are rounded at the boundary (§5.4).
- The same structures:
  - Each side ladder is `BTreeMap<Price, Level>`.
  - Each `Level` is `{ queue: VecDeque<OrderId>, total_qty: u128 }`.
  - The book also keeps `orders: HashMap<OrderId, RestingOrder>` for lookup by id.
- **Price-time FIFO.** Trades execute at the **maker's price**. A partial fill keeps its queue position.
- **Order types:** Limit with GTC/IOC/FOK (FOK uses a dry run before any mutation), Market (bounded by a collar and never rests), and the **post-only** flag, which is rejected if it would cross. Keep post-only: the market maker quotes post-only by default.
- **STP**, account-based, with the taker's mode deciding the outcome. Default `CancelTaker`.
- **Events:** `Accepted{resting_qty}`, `Rejected{reason}`, `Fill`, `Cancelled`, `Expired`, plus `Reduced` and `StatusChanged` (§3.4). A placement emits zero or more `Fill`/`Cancelled` events, then exactly one disposition.
- `Engine::apply(SequencedCommand) -> Vec<Event>` is pure and deterministic: no clock, no randomness, no `HashMap` iteration in event paths.
- **Market status** (`SetStatus`): `PreOpen → PostOnly → Open → Closed`. In `PreOpen` and `Closed`, placements are rejected with `MarketNotOpen` (cancels still work). In `PostOnly` every limit order is treated as post-only (a crossing one is rejected `PostOnlyWouldCross`) and market orders are rejected `MarketNotOpen`, so the book is seeded without trades. *(M1 review.)*
- Reject reasons: drop the tick, lot, notional and market-id ones that are now impossible. Keep `MarketNotOpen`, `QuantityNotPositive`, `PriceRequired`, `PriceNotAllowed`, `PostOnlyRequiresLimit`, `PostOnlyWouldCross`, `SelfTradePrevented`, `UnknownOrder`, `OutsideCollar` and `NoReferencePrice`.

### 3.2 Fix the Atlas bugs (each fix gets a regression test)

| Atlas bug | Fix here |
|---|---|
| **B1/B2**: order-id reuse corrupts the book via stale tombstones | **The engine assigns `OrderId(u64)`, strictly increasing and never reused.** Clients get it back in `Accepted`. There are no string ids, so this also fixes the String-clone cost. Add a test that tombstone ids can never match a live order. |
| B7: amend is cancel+new, drops TIF and post-only, and isn't atomic | Two explicit ops. **`ReduceQty{order_id, new_qty}`** decreases quantity in place and **keeps priority**. It matters for MM queue position. **`Replace{order_id, price, qty}`** = cancel+new, keeps TIF and post-only, and **validates the new order before cancelling**. If the replacement is invalid, the original survives. |
| B8: limit orders bypass the collar when there's no reference | The reference price is seeded from config `initial_reference` (ticks), so there is always one. |
| B10: `fill_id` scans `events` (O(F²)) | Per-command fill counter. |
| B11: tombstones never compacted | Compact a level when tombstones exceed 50% of its queue and 32 entries. Test that matching results are identical with compaction forced on or off. |
| B12: `saturating_sub` hides accounting bugs | `checked_sub(..).expect("invariant: ...")`. Fail loudly. |
| `invariants_hold` only runs as a `debug_assert` | Expose `book.check_invariants() -> Result<(), InvariantViolation>`. The simulator calls it **every step** when `sim.check_invariants = true` (default true in tests and bench, measured cost reported). |
| B9: maker's `stp_mode` stored but unread | Don't store it on the resting order. Document that the taker's mode decides. |

### 3.3 Engine invariants (property-tested, port and extend the Atlas proptests)

The generator MUST include `ReduceQty`, `Replace`, `SetStatus` and invalid ops. All of the following must hold:
- the book is never crossed after a command;
- a level's `total_qty` equals the sum of its live orders' remaining quantity;
- no empty levels;
- the index and the ladders agree;
- FIFO by `rested_at_seq`;
- per-order quantity is conserved (placed = filled + cancelled/expired + resting);
- no fill outside either side's limit;
- post-only never takes;
- FOK is all-or-nothing;
- `ReduceQty` keeps queue position;
- a rejected `Replace` leaves the original untouched;
- every command emits at least one event;
- determinism: same commands give byte-identical events.

### 3.4 Engine decisions made at M2 (not fixed above; amended at the M2 review)

- **Dispositions.** `Rejected` means the request was invalid, or `CancelTaker` met the account's own order before any fill; nothing changed and **no id is consumed**, so ids are dense as well as increasing. `Expired` means a valid order's remainder was neither filled nor rested: IOC/market remainder (`Unfilled`), FOK dry-run failure (`FokUnfillable`), or STP after a fill or an own-maker cancel (`SelfTradePrevented`). A remainder stopped by STP never rests, because the own order at the touch would cross it.
- **Request ids** *(M2 review)*. `Place` (in `OrderRequest`) and `Replace` carry a client-assigned `request_id: u64`. The engine does not interpret it; it is echoed on the request's single disposition: `Accepted`, `Expired`, or `Rejected` (including the STP first-contact reject). `Rejected` replying to `Cancel`/`ReduceQty` has `request_id: None`. Property: every `Place`/`Replace` gets **exactly one** disposition carrying its `request_id`.
- **`ReduceQty`** *(M2 review)* emits a non-terminal `Reduced { order_id, removed_qty, new_qty }`. The order keeps resting with its queue position. `new_qty == 0` is `Rejected(QuantityNotPositive)`: use `Cancel` to remove an order. `new_qty ≥ current` is `Rejected(QuantityNotReduced)`. Per-order conservation: `placed = filled + cancelled + expired + reduced + resting`.
- **Terminal events** *(M2 review)*. `Cancelled`, `Expired` and an order's last fill end its `order_id`, and a disposition ends a `request_id`. After that, no event references the id again (`Accepted`, `Fill`, `Cancelled`, `Expired`, `Reduced`). The only exception is a `Rejected` that echoes it in reply to a later command (e.g. `UnknownOrder`). This is property-tested.
- **`Replace`** keeps side, post-only and GTC (resting orders are always GTC). It validates the new order fully, **including an STP first-contact check**, before cancelling. **Self-trade on `Replace` is always `CancelTaker`** *(confirmed at the M2 review)*: the maker's STP mode is not stored (B9), so the replacement has no mode of its own to inherit.
- **Market orders**: `Gtc`/`Ioc` both mean immediate-or-cancel, `Fok` means fill-or-kill. The sweep bound `reference ± collar` is fixed at arrival.
- **Status** *(M2 review)*: entering `Closed` cancels every resting order with `Cancelled { reason: SessionClosed }`, in a deterministic ladder order: **all asks, then all bids, each side best price first, FIFO within a level**. It walks the ordered `BTreeMap`s, with no `HashMap` iteration. Cancels and `ReduceQty` are accepted in every status.
- **`SetStatus`** emits `StatusChanged`, so every command emits at least one event.
- **Sequencing**: `apply` panics if `seq` is not strictly increasing. That is a simulator bug, not a market event.
- **Unreachable reasons kept for the API**: `NoReferencePrice` (the reference is seeded, B8).

---

## 4. Simulator

### 4.1 Time and step order (deterministic)

Discrete steps. One step = `dt` seconds (config, default 0.1). In each step `t`:
1. **Fundamental update.** `V_t` follows arithmetic Brownian motion with a regime drift `μ` and volatility `σ`, plus compound-Poisson jumps (rate `λ_j`, size ~ N(0, `σ_j`)), in tick units (f64). The fundamental is hidden from the MM.
2. **Deliver actions** whose `arrival_step == t`, ordered by `(arrival_step, submit_seq)`. Each goes to the risk gate (if it belongs to the MM), then `engine.apply`, and the events are routed to their owners and the ledger.
3. **Observe and decide.** Each participant receives a `MarketView`: the top N levels, the trades this step, its own open orders and inventory, and the step counter. It returns `Vec<Action>`, scheduled at `t + latency_i`. Participant order within the step is shuffled by the simulator's RNG stream.
4. **Session control.** Status goes `PreOpen (0..post_only_step) → PostOnly (..open_step) → Open (..close_step) → Closed` via `SetStatus` at the configured steps (defaults 10 / 310 / 3310). LPs seed the book during `PostOnly`. At `close − flatten_window` the MM enters flatten mode. At close, all resting orders are cancelled, and leftover inventory is marked at `V_close` and reported separately.
5. **MM warmup** *(M1 review)*. Counted from `open_step`. The MM only observes (its estimators update, it sends no orders) until **both** `sim.warmup_steps` (default 300) have passed **and** `sim.warmup_min_trades` (default 30) public trades have been observed, whichever comes later. All MM metrics (§8) start at its first quote. **Timeout** *(M4 review)*: if `sim.warmup_max_steps` (default 600) pass first, warmup ends anyway, the MM starts on its priors, and the run records `warmup_timeout = 1` in `results.csv` (the bench prints the count).

**Implementation notes (M4).** Status changes happen in step 4 of step `t` when `status_at(t+1)` differs, so the status in force during step `t` is `status_at(t)`. Actions still queued at close are never delivered. Events reach participants with the counterparty's account and order id **redacted** (`AccountId(0)`, `OrderId(0)`): an agent learns that it traded, not with whom, so fills cannot reveal the informed trader. Market-maker actions dropped during warmup are counted (`warmup_dropped`). The engine and `ledger.check_conservation()` run every step when `sim.check_invariants`, and the full ledger reconciliation runs at close. Stream ids are `(kind << 32) | index_within_kind`, so a participant's stream does not shift when other kinds or the market maker change.

**Latency is the adverse-selection mechanism (MUST):** `mm_latency ≥ sniper_latency`. This lets a jump in `V` be picked off from stale quotes before the MM can requote.

### 4.2 RNG streams

`master_seed`, then one ChaCha8 stream per participant plus one for the fundamental and one for the shuffle, each derived as `seed_from_u64(hash(master_seed, stream_id))`. Exogenous randomness is identical across strategies for the same seed, which enables **paired comparisons** (§8).

### 4.3 Trader population (all parameters in regime TOML)

| Agent | Behaviour | Role |
|---|---|---|
| `LiquidityProvider` ×K | Rests post-only limits at `V̂ ± Exp(offset_mean)` ticks, where `V̂ = V + N(0, v_noise)` per order; never moves a resting order, only cancels with probability `p_cancel` per step, so its quotes go stale; latency ≥ `sim.mm_latency` (validated) *(calibration, M4 review)* | Background depth; competes with the MM |
| `NoiseTrader` | Poisson(`λ_noise`) market/IOC orders, random side, size ~ Geometric | Uninformed flow the MM profits from |

Parameters are calibrated against written targets in `docs/CALIBRATION.md` (tuning seeds only, naive only).
| `InformedTrader` | Sees `V + N(0, σ_signal)`; takes the touch when the edge beats θ **plus the taker fee per lot in ticks at that price** (M3 review): buys if `V̂ − ask > θ + fee(ask)`, sells if `bid − V̂ > θ + fee(bid)` | **Toxic flow** |
| `MomentumTrader` | Trades in the direction of the EWMA of recent mid returns when it exceeds a threshold | Trend-chasing flow |
| `Sniper` | Low latency; after a fundamental jump, IOCs any quote on the wrong side of the new `V`, **fee-aware like `InformedTrader`** (M3 review) | **Adversarial** stale-quote picker |

The population is built from the regime TOML: every kind with `count > 0`, plus the market maker.

*(M8)* As implemented:
- **`MomentumTrader`:** EWMA (half-life `halflife_s`) of the mark mid's per-step change. When `|ewma| > threshold` (ticks/step) and `cooldown_steps` have passed, it sends one IOC of `size` lots at the touch in the EWMA's direction. It never sees `V`.
- **`Sniper`:** sees `V`. On a step with `|V_t − V_{t−1}| > jump_threshold` it sweeps every visible level with edge `> min_edge + taker fee(price)` against `V` (asks below `V`, bids above), as one IOC per side, limited at the worst qualifying price and capped at `max_size` lots. Latency 1 against the MM's 2.
- **Shipped population:** one sniper in every regime; one momentum trader in trending, volatile and heldout_flash.
- **Calibration:** the momentum threshold (0.04) and toxic's informed θ (2.5) were calibrated in M8 (docs/CALIBRATION.md).
- **`Simulation::add_trader`** injects extra traders (tests and external scenarios).

Regimes: `calm`, `trending` (|μ| ≠ 0, **sign drawn per seed**, ±μ 50/50 from the fundamental stream, `random_drift_sign`, M7 review: a market-neutral evaluation must not depend on the drift's sign), `volatile` (high σ plus jumps) and `toxic` (high informed share). **`heldout_flash`** (a large jump cluster plus one-sided flow) is **never used for tuning**. Report it separately.

`heldout_flash` has **no fixed step numbers** *(M1 review)*. From the seed's fundamental stream: the direction (down with `down_prob` = 0.5, else up); the first jump's step, uniform over `[window_start_frac, window_end_frac]` of the tradable session (Open after warmup, before flatten; validated at load for every possible draw); `count − 1` further jumps at gaps ~ U[`gap_min_s`, `gap_max_s`]; each jump `d·|N(size_sigmas, size_sd_sigmas)|·σ·√dt` ticks, i.e. sized in multiples of the regime's per-step σ (default 5 jumps of ≈ 8σ). The one-sided noise burst starts at the first jump, goes in the crash direction with probability `burst_one_sided_prob`, and lasts `burst_duration_s`, so its timing and direction are seeded too.

### 4.4 Agent interface (MUST be public and stable, so external agents can plug in)

```rust
pub trait Agent {
    fn name(&self) -> &str;
    fn on_step(&mut self, view: &MarketView, own_events: &[Event]) -> Vec<Action>;
}
pub enum Action { Place(OrderRequest), Cancel(OrderId), ReduceQty(OrderId, Qty), Replace(OrderId, Price, Qty, RequestId) }
// OrderRequest carries the client-assigned request_id (§3.4).
```

`MarketView` (M3 review: **the market maker never sees `V`**) holds the step, `dt`, `close_step`, status, the top-N book levels, this step's public trades (price, qty, taker side; no accounts), the last trade, `mark_mid_x2` (§6), the public fee schedule, and the agent's own orders, inventory, `can_quote` (false in warmup) and `flatten`. It has no fundamental field, and `sim::market_view` takes no fundamental argument. Exogenous traders implement a separate internal `Trader` trait that also receives `World { v, noise_buy_prob }`. `tests/market_view.rs` pins the field list exhaustively and checks that views carry nothing of `V`.

---

## 5. Market-making strategies

All strategies implement `Agent`. Prices are handled internally as f64 ticks and rounded at the boundary (§5.4).

### 5.1 `NaiveMM` (baseline)

Symmetric quotes at `mid ± h` ticks, fixed size, requoted every step. No skew. It respects only the hard inventory cap, which comes from the risk gate.

### 5.2 `AvellanedaStoikov` (main)

Finite horizon with `τ = (T − t)·dt`, where **T is the start of the flatten window** *(M6 review)*: after it the MM only reduces (§4.1), and `τ = 0`:
- reservation price `r = s − q·γ·σ²·τ`
- total spread `δ = γ·σ²·τ + (2/γ)·ln(1 + γ/k)`
- `bid = r − δ/2`, `ask = r + δ/2`

`s` is the mark mid in ticks (§6), `q` is inventory in lots, `σ` is the price volatility in ticks per √second, `k` is the fill-intensity decay per tick, and `γ` is in 1/(tick·lot). Optional variant `glft` (infinite horizon, Guéant–Lehalle–Fernandez-Tapia closed form): **not implemented**; selecting it is a config error. **Verification:** the formulas match the standard statement of Avellaneda & Stoikov (2008), *Quantitative Finance* 8(3), and their limits are tested (`tests/strategy_props.rs`): `r = s` at `q = 0`; `r` strictly decreasing in `q`; `δ` increasing in `σ`; at `τ = 0`, `δ = (2/γ)ln(1 + γ/k)`, independent of `σ`. The paper's PDF could not be fetched from this environment to re-check equation numbers, so none are cited.

**Implementation choices (M7):**
- **Obligation clamp** (deliberate, M6 review; `avellaneda.obligation_clamp = true`): a rounded spread wider than `obligation.max_spread_ticks` becomes the `max_spread`-tick integer window whose centre is nearest `r`. After a touch shift (§5.4) the other side is pulled in, so the width never exceeds the limit. This trades model optimality for §7.1 compliance. The per-run share of quoting steps where it binds is `clamp_pct`.
- **γ:** one global value, chosen by `tune-as` over `avellaneda.gamma_grid` on the tuning regimes and tuning seeds with the same lexicographic objective as the naive baseline (§8). No per-regime γ.
  - **Pre-declared extension rule** *(M7 review)*: while the optimum is at the grid's lower edge, add the next decade down (γ_min/10) and search again, on tuning seeds only, at most 6 times.
  - **M7 history:** the M7 grid {1e-4 … 1e-2} hit its lower edge at 1e-4. The rule added 1e-5, and the optimum stayed at 1e-4, now interior.
  - **M8:** on the recalibrated environment the same rule picked **γ = 3e-4**, with no extension needed.
  - `tune-as` prints the implied skew `γ·σ²·τ` per lot at mid-session.
- **`as_gamma0`** *(M7 review)*: the `γ → 0` limit, `r = s` (no skew) and `δ = 2/k`. Same estimators, clamp and quoter. It isolates what the inventory skew is worth.
- `δ` uses `ln_1p(γ/k)`: `ln(1 + γ/k)` loses precision at small `γ/k`.
- Order handling is the shared `agent::quoting::Quoter` (§5.4). After a kill switch trip, A–S stops quoting (like naive).

### 5.3 Online estimators (`estimators.rs`, no lookahead, MUST be causal)

- **σ:** EWMA of `(Δmid)²/dt` with a configurable half-life. Floor at `σ_min`. *(M7)* The mid is the §6 mark mid, so bid–ask bounce and jumps are included in σ̂ (calm: σ̂ ≈ 1.01 against a true σ of 1.0; volatile: 4.1 against √(σ² + λ_j·σ_j²) ≈ 4.4). The estimators update from Open, warmup included.
- **k, A** *(changed at M1 review)*: `λ(δ) = A·e^(−kδ)` comes from two causal sources, blended.
  1. **Public-trade seed (from Open, during warmup and after).** For every public taker trade, measure the depth it reached relative to the **pre-trade mid**, in ticks (`δ = |worst fill price − mid_before|`). Bin δ by tick; with EWMA decay, the rate of trades reaching depth **≥ δ** per second gives `λ_pub(δ)`, and a weighted least-squares fit of `ln λ_pub(δ)` on δ gives `(A_pub, k_pub)`.
  2. **Own fills (once the MM quotes).** Bin the MM's own quote distance from mid by tick, track quoted time and fill counts per bin with EWMA decay, and fit `ln(rate)` on δ the same way to get `(A_own, k_own)`.
  - **Blend:** `w = min(1, own_fills / min_fills)`; `k = (1 − w)·k_pub + w·k_own`, and likewise for `ln A`.
  - **Fallback:** if a fit fails (fewer than two populated bins, a non-negative slope, or a non-finite result), that source is replaced by the config priors `(a_prior, k_prior)`. `k` is always clamped to `[k_min, k_max]`.
  - **Provenance:** each step records which source drove the estimate (`prior`, `public`, `blend`, `own`) and `w`; the run reports the share of quoting steps under each, for the report.
  - *(M7)* The view does not group fills by taker order, so for the public seed all of one step's trades on the same taker side count as one event, at their worst price, with `mid_before` = the previous step's mark mid. Own-fill exposure uses the MM's quotes resting *into* each step's deliveries, at distances from the same `mid_before`.

### 5.4 Rounding and quote sanity (MUST, these are invariants)

- `bid_ticks = floor(bid)` and `ask_ticks = ceil(ask)`, so rounding never quotes tighter than the model.
- Enforce `ask_ticks − bid_ticks ≥ min_spread_ticks (≥1)`.
- MM quotes are post-only. If a quote would cross, shift it one tick away from the touch instead of sending it.
- Quote size comes from config and is scaled by toxicity (§5.5).
- Requote only if the price changed or the size changed by more than a threshold (message-efficiency metric). Use `ReduceQty` when only the size dropped, to keep queue priority.

### 5.5 Toxicity layer (`toxicity.rs`, toggleable, on top of A–S)

Features, all causal EWMAs:
- **trade-flow imbalance:** signed taker volume over total volume;
- **top-of-book order-flow imbalance (OFI);**
- **realized markout of own fills** at horizon h: for each fill at price p and side ±, the markout is `±(mid_{t+h} − p)`; negative means it was picked off;
- **short-to-long volatility ratio.**

`score = clamp(wᵀ·z(features), 0, 1)` with weights from config. Actions:
- spread multiplier `1 + α·score`;
- size multiplier `1 − β·score`;
- shift the reservation price by `κ·imbalance·σ` (lean with the flow);
- **pull the threatened side** when `score > pull_threshold`, then re-enter after a cooldown.

**Optional `tox_model = "logreg"`:** online SGD logistic regression that predicts `P(markout_h < 0)` from the same features, replacing the linear score. Off by default, and benchmarked as an ablation.

#### M9 design *(M8 review; supersedes the paragraph above where they differ)*

**Features** (`toxicity.rs`). All are causal, updated once per Open step from the MM's view and own events. Each is an EWMA with half-life `feature_halflife_s` (5 s) unless stated, then **online z-scored**: `z = (x − m)/s`, where `m` and `s²` are EWMAs (half-life `z_halflife_s`, 60 s) of the feature's past values, updated *after* `z` is computed, `s` floored at 1e-9, and `z = 0` until `z_warmup_steps` steps have been seen.

| Feature | Raw value | Sign convention |
|---|---|---|
| flow imbalance | EWMA(signed taker lots) / EWMA(taker lots), in [−1, 1] | + = aggressive buying |
| OFI | EWMA of Cont–Kukanov–Stoikov top-of-book order-flow imbalance `e_t` (from the previous step's best bid/ask price and size) | + = buying pressure |
| own markout, per side | EWMA over matured own fills on that side (per-fill weight `markout_fill_weight`) of `±(mid_{t+h} − p)` per lot, h = `markout_horizon_steps` (10). Measured against the **mid**: the MM never sees `V` | − = picked off |
| vol ratio | `σ_short/σ_long − 1`, EWMAs of `(Δmid)²` at half-lives `vol_short_halflife_s` (2 s) and `vol_long_halflife_s` (60 s) | + = volatility rising |

**Threat side:** aggressive buying threatens the **ask** and aggressive selling threatens the **bid**. Per side, the threat-direction vector is:
- ask: `x_ask = [+z_flow, +z_ofi, −z_markout_ask, +z_vol]`;
- bid: `x_bid = [−z_flow, −z_ofi, −z_markout_bid, +z_vol]`.

**Score (`as_tox`):** `score_side = clamp(mean(x_side), 0, 1)`. **Equal, fixed weights. No weight tuning.**

**Score (`as_tox_logreg`):** `score_side = P(markout_h < 0 | x_side)`, from one online SGD logistic regression shared by both sides. It is trained on each own fill when its markout matures, using the `x_side` recorded at the fill. Learning rate `logreg_lr` and L2 `logreg_l2` are fixed in config, not tuned. It uses the same α, κ and `pull_threshold` as `as_tox`, chosen by the `as_tox` tuning below. A probability is not on the same scale as the z-score mean, and the report says so.

**Actions** (on top of A–S, γ frozen at 3e-4), per side with its own score:
- **widen** the threatened side by `α·score_side` ticks: model bid `r − δ/2 − α·score_bid`, model ask `r + δ/2 + α·score_ask`;
- **lean:** `r ← r + κ·imbalance·σ̂`, with the raw flow imbalance;
- **pull** a side when `score_side > pull_threshold`. It stays out for `cooldown_steps`, then re-enters, and is pulled again if the score is still high. Pulls count against presence (§7.1).
- **size:** `quote_size·(1 − β·score_side)`, rounded, β = 0.5 fixed. It is then raised so the RTS 8 comparable-size rule holds between the two sides (`min ≥ min_size_ratio·max`) and each side has ≥ `min_size_lots`. The threatened side can only shrink as far as the rule allows.
- **Obligation clamp:** as for A–S (§5.2), centred on the midpoint of the widened model quotes, so a clamped quote still moves away from the threat.
- **Flatten mode:** no pulls or widening; reducing side only, as for A–S.
- **Kill switch:** `Agent::toxicity()` is `max(score_bid, score_ask)`.

**Changes found in smoke runs, before any tuning run** (the grid below was already declared):
1. **Per-fill z-scoring of the own-markout feature** (`z_halflife_fills` 20, `z_warmup_fills` 10). The markout level only moves when a fill matures. A per-step z-score saw a piecewise-constant series whose variance collapsed toward 0 between fills, then turned the next markout into an arbitrarily large z. Pulling stops fills, which kept the level frozen, so the effect fed on itself.
2. **Every z is clipped to ±`z_clip` (3).**
3. **The kill switch reads a slow EWMA of the score** (`kill_score_halflife_s` = 30 s, 6 × the feature half-life), not the per-step score. With the M6 trigger (> 0.95 for 50 steps), ordinary 5-second flow bursts saturated the fast score and latched the kill switch in most toxic and volatile sessions (smoke seed 3: killed at step 660). The threshold and step count in `[risk]` are unchanged.

A structural property of the design, not a defect: **online z-scoring removes level information.** Each feature is measured against its own recent history, so the score fires about as often in a quiet market as in a toxic one (smoke: calm pulled 29% of steps, toxic 35%).

**Tuning (pre-declared before any run; tuning seeds 0–49, the four tuning regimes, base fees).** Only these three parameters, on this grid (27 points):
- `alpha` ∈ {0, 1, 2} ticks;
- `kappa` ∈ {0, 0.5, 1};
- `pull_threshold` ∈ {0.6, 0.8, 1.0}, where 1.0 means never pull, since `score ≤ 1` and the test is strict.

The objective is the same lexicographic one as the baselines (§8): most tuning regimes meeting the obligation, then the highest mean PnL@V. One global point is chosen and frozen in `[toxicity]`. There is no re-tuning after the eval bench, and no extension of this grid unless the optimum is on its edge. In that case the grid is reported as is and the boundary is disclosed, without extending it (unlike γ, no extension rule was declared for this layer).

**Frozen** (`tune-tox`, 27 points, 36.9 s): **α = 2, κ = 0.5, pull_threshold = 0.8**.
- The obligation is met in 4/4 tuning regimes, but with only 98 / 96 / 96% of runs in trending / volatile / toxic, just above the 95% bar.
- **α is at its grid edge (2), disclosed and not extended.**
- Mean PnL@V over the tuning regimes is +231, against −86 to −141 for the never-pull points.
- Every point with `pull_threshold = 0.6` fails the obligation everywhere.

**Reported:**
- `as_tox` and `as_tox_logreg` paired against `as` (does toxicity add value over A–S?) and against `naive_tuned`;
- the change in the **adverse-selection** component;
- the presence cost (`pulled_pct`: % of quoting steps with a side pulled);
- the held-out regime separately.

#### v2: one pre-declared round *(M9 review; written before any v2 run)*

**Diagnosis of v1.** The z-scores are relative to each feature's own recent history, so the layer fires as often in calm flow as in toxic flow (pulled 27% of steps in calm, 34% in toxic). That explains three results:
- the calm loss against `as` (−270, t −10.4);
- the 25–29 pp presence cost;
- the volatile FAIL (93% of runs met).

**v2 changes.** There is no re-tuning: α = 2, κ = 0.5, `pull_threshold` = 0.8 and γ = 3e-4 stay frozen. Each change below has one fixed constant, and none was searched.

1. **Absolute toxicity gate.**
   - `g` = EWMA of the own-fill markout at h = 10, against the mid, in ticks per lot. It runs over all matured own fills, both sides, with per-fill weight `markout_fill_weight` (0.2).
   - The layer's actions (widen, lean, size, pull) apply only while `g < −c × h_own`, where `h_own` is the current own half-spread: half of this step's plain A–S quote, after rounding and the obligation clamp.
   - `c = 1`, fixed (`toxicity.gate_c`). Glosten–Milgrom rationale: the layer acts only when realised adverse selection per fill exceeds the spread the MM earns per fill.
   - With the gate shut, or before any fill has matured, the agent quotes **plain A–S**.
2. **Compliance governor.**
   - The agent tracks its own running §7.1 presence from its view: measured steps are those with `can_quote` and not flatten, and a step is present by the same test the simulator uses (`metrics::two_sided_quote` with the spread and comparable-size rules).
   - Pulls are allowed only while `present / (measured + mm_latency) ≥ min_presence + 0.10` (60%). Counting the in-flight latency steps as absent makes the test pessimistic.
   - When pulls are not allowed, an active pull ends at once (the side re-enters), and the threatened side only widens.
   - `toxicity.governor_margin` = 0.10, fixed. Applies to `as_tox_v2` and `as_tox_logreg_v2`.
   - Guarantee, property-tested: if every step without a pull in effect is present, running presence never falls below `min_presence` (50%) because of pulls.
3. **Control `as_widen`:** A–S with both model quotes widened by a fixed 1 tick per side (`avellaneda.widen_ticks` = 1), then rounded and clamped like A–S. It separates `as_tox_logreg`'s prediction from plain widening.

**Names:** v1 stays as `as_tox` and `as_tox_logreg`, with its results kept in the docs. v2 is `as_tox_v2` and `as_tox_logreg_v2`.

**Report:** v1 against v2 for both, plus `as_widen`, on all regimes including held-out (eval seeds, paired against `as` and against `naive_tuned`), with Δadverse, presence and pulled %.

**Outcome (after the run; nothing changed):**
- The gate opens on 0.1–6.5% of quoting steps, so v2 ≈ A–S. Every regime meets the obligation at 100% of runs, and v1's toxic and volatile gains are gone.
- The governor blocked pulls on ≤ 0.04% of steps.
- Full table: README, "Toxicity layer v2".

**Post-eval ablation `as_tox_gov`** (disclosed in docs/DISCLOSURES.md):
- It is v1 with the v2 governor and no gate.
- It is the submitted agent under the amended selection rule.
- Eval: obligation met in 100% of runs in every regime.

---

## 6. Ledger (`ledger.rs`, integer-only)

*(Changed at M1 review: exact fees, no rounding.)*
- Each account holds `cash: i128`, `inventory: i64` (lots) and `fees_paid: i128`. **Cash and fees are in units of `1/CASH_SCALE` tick·lot, with `CASH_SCALE = 100_000`.**
- Fees are configured in bps as a **multiple of 0.1 bp** (validated at load) and stored as integer **tenth-bps** `f` (`i32`, negative = rebate). For a fill of notional `n = price·qty` tick·lot the fee is `n·f/100_000` tick·lot, which is **exactly `n·f` cash units: there is no rounding**. A buyer's cash changes by `−n·CASH_SCALE − n·f`, a seller's by `+n·CASH_SCALE − n·f`. All fees go to an `EXCHANGE` account.
- Defaults: maker 0 bp, taker 2 bp. The bench also runs a fee-sensitivity case with a 0.5 bp maker rebate (`bench.fee_cases`).
- Mark-to-market uses `2·mid` (integer half-ticks) so no fractions are needed: `mtm_x2 = 2·cash + inventory·mid_x2·CASH_SCALE`, in units of `1/(2·CASH_SCALE)` tick·lot.
- **Mark policy** *(M3 review)*: `mark_mid` = `(best_bid + best_ask)/2` if both sides exist, else the last trade price, else the initial reference. Every PnL is reported **twice**: **MTM@V**, against the simulator's hidden fundamental (the "true" PnL, computed only in metrics, never shown to the agent), and **MTM@mark**, against `mark_mid`.

**Ledger invariants (property-tested):**
- **Global conservation:** the sum of inventories over all accounts is 0, and the sum of cash over all accounts (including EXCHANGE) is 0 (everyone starts at 0).
- **Reconciliation:** each account's cash and inventory equal a recomputation from that account's fill log.
- Fees are never negative for takers.
- **Fees are recomputed exactly from the fill log** (`Σ n·f` per account equals `fees_paid`, and the EXCHANGE account's cash equals the sum of all fees).

**Ledger decisions made at M3:**
- `EXCHANGE = AccountId(u32::MAX)` is reserved and never trades. A self-fill (maker = taker) is an invariant violation: engine STP makes it impossible, and booking one would charge the maker fee on both legs.
- `mtm_x2(account, mid_x2)` takes `2·mid` from the caller, so the simulator decides what to do with a one-sided book. A float conversion exists only for reporting.
- Two checks. `check_conservation()` is O(accounts): Σ cash = 0, Σ inventory = 0, and EXCHANGE cash = running Σ fees. The simulator runs it every step. `check_invariants()` adds full reconciliation of every account against the fill log, O(fills × accounts), and runs at session end and in tests.
- All arithmetic is checked (`i128`/`i64`). An overflow panics, the B12 lesson.

---

## 7. Risk gate (`risk.rs`), applied to every MM action before the engine

The gate is the MM's own risk system: it sees the MM's orders and inventory, the mark mid and MTM@mark (§6), never `V`. Pre-trade checks on `Place`/`Replace`, in this order (the first failure is the logged, counted reject reason) *(M6)*:
1. **Message rate:** at most `max_msgs_per_step` messages delivered per step, in every state (unknown order ids and kill mode included). Every message counts, but a `Cancel` or `ReduceQty` is **never** rejected: refusing to pull a quote would add risk, not remove it.
2. **Kill switch:** once tripped, only an IOC/market order that reduces `|inventory|` without flipping it passes, and it still faces the checks below; a `Replace` never passes.
3. `1 ≤ qty ≤ max_order_qty`.
4. A limit `price` within `max_quote_distance` ticks of the mark mid.
5. **Flatten mode:** only orders on the reducing side whose worst case (open orders on that side included) stays on the same side of zero.
6. **Worst-case inventory:** `|inventory + open_buy_qty − open_sell_qty|` is not checked naively. Instead require **`inventory + open_buy_qty + new_buy ≤ max_inv`** and **`inventory − open_sell_qty − new_sell ≥ −max_inv`**, with a `Replace` excluding the order it replaces. The cap therefore holds even if every open order fills.
7. **No self-cross:** an order that can rest (GTC limit) must not cross the MM's own opposite orders.

**Kill switch:** evaluated once per step after deliveries, from the end of warmup. It trips when MTM@mark drawdown from its peak exceeds `max_drawdown`, or when the strategy's toxicity score (`Agent::toxicity()`, `None` for strategies without one) stays above `tox_halt_threshold` for `tox_halt_steps` consecutive steps. On trip the simulator cancels every MM order at once (not subject to latency). It is latched until session end, the MM's `MarketView.kill_switch` is set, and the run records `kill_step` and `kill_reason`.

**Risk invariants (`tests/risk_props.rs`, random and adversarial action streams):**
- `|inventory| ≤ max_inv` at every step;
- no order exceeds `max_order_qty`;
- after the kill switch trips, no order increases `|inventory|`, and nothing rests;
- MM resting orders are never crossed against each other (`own_bid < own_ask`);
- in flatten mode, only reducing orders are sent;
- at most `max_msgs_per_step` Place/Replace accepted per step.

Layer 1 checks the gate against a reference model under 512 random op streams. Layer 2 runs an adversarial agent through the real simulator with the full engine and ledger checks on every step. Coverage guards assert that every reject reason, a kill, and accepted orders in flatten and kill mode are all reached.

### 7.1 Market-maker obligations *(M5 review)*

These apply to **every** MM strategy (`[obligation]` in `base.toml`). A step counts as *present* when the MM has both sides resting, each with ≥ `min_size_lots` (1), **of comparable size** *(M7 review)*: `min(bid_size, ask_size) ≥ min_size_ratio · max(bid_size, ask_size)` with `min_size_ratio = 0.5`, where a side's size is the MM's total quantity at its best own price on that side; and its own spread (best own ask − best own bid) is ≤ `max_spread_ticks` (6, standing in for the venue's maximum bid-ask range). Presence is measured over the Open steps after warmup and **before flatten mode**: flatten is one-sided by design (§4.1), so it is excluded. Quote pulling by the toxicity layer and a kill switch trip are not excused; they count as absence. A run **meets** the obligation when presence ≥ `min_presence`.

**`min_presence = 0.50`** *(M6 review)* is anchored to EU MiFID II **RTS 8**, Commission Delegated Regulation (EU) 2017/578 (market making agreements and schemes), **Article 1**. An investment firm pursuing a market making strategy must sign a market making agreement where, during at least half of the trading days over a one-month period, it *"(a) post[s] firm, simultaneous two-way quotes of comparable size and competitive prices"* and *"(b) deal[s] on [its] own account in at least one financial instrument on one trading venue for at least 50 % of the daily trading hours of continuous trading at the respective trading venue, excluding opening and closing auctions"*. Verified at the M7 review against legislation.gov.uk (https://www.legislation.gov.uk/eur/2017/578) and the FCA Handbook (Delegated Reg. (EU) 2017/578, Art. 1). The same article defines the terms, and each maps onto one rule here:

| RTS 8 Art. 1 term | Meaning | Rule here |
|---|---|---|
| ≥ 50% of daily continuous-trading hours, excluding opening and closing auctions | time share | `min_presence = 0.50` of Open steps after warmup and before flatten (our "auctions": warmup and flatten) |
| "simultaneous two-way quotes" | bid and ask present at the same time | both sides resting at the same step |
| "comparable size" | sizes not diverging by more than 50% | `min_size_ratio = 0.5` |
| "competitive prices" | within the venue's maximum bid-ask range | `max_spread_ticks = 6` |

Caveat: this is an **analogy**, not a claim of legal equivalence. Our session is one continuous-trading period, so there is no monthly "half of the trading days" test, and the 6-tick range is our venue rule, not a real venue's.

Per run, `results.csv` reports `presence_pct`, `quoted_spread` (mean own spread when two-sided), `size_fail_pct` (% of measured steps lost only to the comparable-size rule), `obligation_met`, `kill_step` and `kill_reason`. The summary marks a strategy **FAILING** in any regime where fewer than `min_met_rate` (95%) of its runs met the obligation, regardless of PnL. `tune-naive` searches only half-spreads that meet the obligation in every tuning regime.

---

## 8. Metrics and benchmark harness

**Per run (`metrics.rs`):**
- final and MTM PnL; PnL split into spread capture minus adverse selection minus fees, plus inventory PnL. *Exact identity (M5):* `pnl_v = spread + adverse + inventory − fees`, with per fill (sign s, q lots, price p, step f, mark mid m_f, h = `toxicity.markout_horizon_steps`) `spread = s·q·(m_f − p)`, `adverse = s·q·(V_{f+h} − m_f)`, `inventory = s·q·(V_T − V_{f+h})`;
- Sharpe on per-step MTM@V changes over the active window, `mean/sd·√n`: a per-session Sharpe, not annualised;
- fill ratio = fills per quote message (Place/Replace);
- max drawdown;
- fill count and fill ratio;
- **mean markout at h ∈ {1, 10, 50} steps, against both `mark_mid` and `V`** *(M3 review)*: per lot, `±(ref_{t+h} − p)`, over fills whose horizon matured before close;
- PnL at close both **@V** (leftover inventory marked at `V_close`) and **@mark** (at the closing `mark_mid`), with `close_inv` reported separately;
- inventory mean, standard deviation and max |q|, and % of time at the cap;
- quotes and messages sent; kill-switch trips;
- **strategy decision latency p50/p99/max** from `std::time::Instant`. This is written to a separate file and is not part of deterministic output.

**`bench`:** `make run` runs `bench.strategies` = `[naive_tuned, as, as_tox_gov]` (M9 amendment: baseline, A–S, submitted agent) × regimes × seeds on the **base fee schedule only** *(M7 and M8 reviews)*. `make bench-full` (`bench --full`) adds `bench.full_strategies` = `[naive, as_gamma0, as_widen, as_tox, as_tox_logreg, as_tox_v2, as_tox_logreg_v2]` and each `bench.fee_cases` entry *(M1 review)*, and writes its summary to `docs/RESULTS_FEES.md`. Paired tables are against `bench.baseline` (`naive_tuned`) and against each `bench.also_paired_vs` entry (`as`, for the A–S variants), with ΔPnL, Δadverse (the adverse-selection component) and Δpresence. The summary header prints each schedule's fee per lot in ticks at the reference price, so the fee scale is visible next to the spreads. MM metrics start at the MM's first quote (§4.1).
- Seeds `0..N_tune` are used for any manual tuning. Report on **disjoint seeds** `1000..1000+N_eval`, plus `heldout_flash`.
- Parallelize runs with `std::thread::scope`, and collect results sorted by `(strategy, regime, seed)` so the output is deterministic.
- **Statistics:** mean ± 95% CI (t-distribution) per metric. **Paired** difference vs `bench.baseline` on the same seed, with a paired t-statistic and win rate (ties count ½).
- **Baseline** *(M4 review; objective M6 review)*: `naive_tuned`, the naive quoter with its half-spread grid-searched over `naive.tune_grid` ({1.0, 1.5, …, 5.0} ticks; fractional h quotes `floor(mid − h)`, `ceil(mid + h)`) by `tune-naive` on the **tuning** regimes and **tuning seeds** only, and frozen in `naive.tuned_half_spread`. One global value, chosen **lexicographically**: (i) the most tuning regimes where the §7.1 obligation is met (≥ 95% of runs), then (ii) the highest PnL@V averaged over the tuning regimes. Not per regime: a per-regime value would give the baseline regime knowledge no strategy has, and none exists for the held-out regime. If the baseline FAILS the obligation in a regime, it stays the baseline there, marked FAILING. The untuned `naive` (h = 2) is still reported. A–S's γ is chosen the same way (`tune-as`, §5.2).
- **Sizing** *(M4 review; fees M7 review)*: 100 eval seeds per regime (`1000..1100`), 50 tuning seeds, a 5,000-step (500 s) open session, base fees (fee cases in `bench-full`); the held-out regime is reported in its own section.
- **Outputs:** `out/results.csv` (one row per run), `out/summary.md` (the tables pasted into SUBMISSION.md), `out/latency.csv` and *(M10)* `out/latency.md` (per strategy: median p50, median and max p99, max; recorded in `docs/LATENCY.md`), plus a printed summary table on stdout.

**`out/report.html` (final round; jump rule declared here before any report code was written):**

**"Anatomy of a jump", selection rule (pre-declared, no cherry-picking):**
- **Run:** eval seed **1000** of the **toxic** regime, base fees.
- **Jump:** a step t where `|V_t − V_{t−1}| ≥ 5·σ·√dt`, with σ the regime's configured diffusion volatility (`fundamental.sigma`, 1.5 ticks/√s in toxic, so 5σ√dt ≈ 2.37 ticks).
- **"After warmup":** strategy-independent. The search starts at `Open + sim.warmup_max_steps` (step 310 + 600 = 910), the latest step at which any strategy's warmup can end. It stops before the flatten window.
- **Choice:** the **first** such step.
- **Window:** ±30 steps around it.
- **Series:** V, the mark mid, and the quotes (best own bid and ask) of `naive_tuned` and `as_tox_gov`, with each strategy's fills marked.
- **Same exogenous events:** both runs use seed 1000, so the V path and the exogenous traders' RNG streams are identical. Book state and fills differ, because each MM's own quotes change what the others trade against.

**Other report sections:**
- PnL@V and inventory paths of the same two runs;
- mean markout at h = 1, 10, 50 per strategy (eval seeds, against V);
- the paired results table with its held-out section;
- the obligation table.

**Readability (last polish round):** every human-readable output uses one display-name mapping (`agent::display_name`; IDs unchanged in configs, CLI and `results.csv`), metric headers in full words, inclusive seed/step ranges, a glossary, and wide tables in horizontal-scroll containers with the regime and strategy columns pinned. `make bench-full` adds the competing-MM section to the report and copies it to `docs/report.html`.

**Output format:** self-contained HTML with inline SVG, no JavaScript. The jump and results charts are also written to `out/img/{jump,results}.svg` and copied to `docs/img/` for the README.

**Competing market makers (final round; late robustness check, `make bench-full` only, eval seeds, no tuning):**
- **Setup:** the default agent shares the market with `bench.competitors` (`naive_tuned`, `as`). Each competitor is a full MM with its own account, risk gate, kill switch, `mm_latency` and warmup. Competitors use their own RNG stream (`stream::COMPETITOR`).
- **Pairing:** each competing session is paired with the default agent's single-MM session of the same seed.
- **Reported per regime:** ΔPnL@V (competing − single, t, win rate); the agent's share of MM volume (own / (own + competitors')); obligation met and presence; markout vs V at each horizon.
- **Head-to-head (last polish round):** inside the same shared-market runs, each MM's PnL at V (cash + inventory × V at close), share of MM volume and markouts vs V; and agent − each competitor, paired by seed (t, win rate). Reported as it came out.
- **Output:** `out-full/competition.md`, copied to `docs/RESULTS_COMPETITION.md`.
- **Scope:** nothing is selected or tuned on it. Single-MM runs are unchanged (byte-identical results).

**Time budget (MUST):** *(M4 review: 100 eval seeds; `make run` ≤ 60 s locally, pulls excluded)* default `make run` sizing was about 20 eval seeds × 5 regimes × 3 strategies, with steps per session sized so the full pipeline including the cold Docker build fits in **< 150 s on 2 vCPUs**. `make bench-full` runs a larger configuration (not used by the evaluator).

---

## 9. Determinism and replay

- Same config and seed must give a **byte-identical** `results.csv`, excluding the latency columns. Test this in `tests/determinism.rs` with two runs and compare hashes.
- **Invariant cadence** *(M5 review)*: `ledger.check_conservation()` runs every step. The full book check and the full ledger reconciliation run every `sim.invariant_every` (100) steps and at session end. `tests/invariant_soak.rs` runs every regime (held-out included) × 10 seeds with both full checks on every step.
- `--record` writes the command stream of one run to `out/run_<seed>.cmds` (one line of text per `SequencedCommand`). `replay` rebuilds the engine from that file and asserts identical events. This is a cheap equivalent of the Atlas WAL, kept for the defence.
- *Implemented at M10 (`src/replay.rs`):*
  - **File layout:** a magic line, a `# run …` description, a `# engine …` header with the engine parameters (so replay needs no config), one line per command, and a `# events count=… fnv1a64=…` trailer.
  - **What "identical events" means:** the same count and the same FNV-1a 64 digest of a canonical, build-stable text encoding of every event (`replay::encode_event`; not `Debug` or `DefaultHasher`, which are not stable).
  - **Safety:** replay refuses non-increasing sequence numbers and runs the full book invariant check at the end.
  - **Cost:** recording is opt-in, so the bench does not pay for it. Replaying a 31k-command session takes about 0.01 s.
  - **Commands:** `make replay-check` records and replays one session.
  - **Limitation:** a tampered field that no event echoes cannot be detected, because the check is on events, not commands. An example is the quantity of a post-only order rejected for crossing; its `Rejected` event has no qty. `tests/replay.rs` documents this.

---

## 10. Build and run

- `rust-toolchain.toml` pins an exact stable version. The Dockerfile uses the matching `rust:<same>-slim` image and runs `cargo build --release --locked`.
- Use a multi-stage Dockerfile, with the final stage `debian:<pinned>-slim` and the binary only. Use `cargo-chef` only if the cold build exceeds 60 s.
- `Makefile` targets:
  - `run`: `docker build` plus `docker run`, which runs bench with the default configs and mounts `./out`;
  - `test`: `cargo test --locked`;
  - `bench-full`;
  - `run-local`: no Docker.
- **Day-1 check:** time a cold `make run` and record the number in README.

---

## 11. Tests (summary) and AI log

| File | Covers |
|---|---|
| `engine_props.rs` | §3.3 plus the bug regressions from §3.2 |
| `ledger_props.rs` | §6 conservation and reconciliation |
| `risk_props.rs` | §7 invariants under random and adversarial action streams |
| `strategy_props.rs` | §5.4 rounding and sanity; A–S monotonicity (higher q gives a lower r; higher σ gives a wider δ); estimators are causal (perturbing future data doesn't change the current estimate) |
| `adversarial.rs` | Empty or one-sided book; zero liquidity; a huge market order; jump of ±50σ; 100% informed flow (MM loss bounded by the kill switch); sniper-only flow; session close with inventory; pathological configs rejected at load. *(M8)* "Zero liquidity" = no takers at all (a market with no LPs is refused at load); "50σ" = 50 × σ in ticks/√s (50 ticks in calm) |
| `determinism.rs` | §9 |
| `golden.rs` | Fixed command stream gives the checked-in events JSON. *M10: canonical text instead of JSON (`tests/golden/basic.{cmds,events}`, no JSON dependency). The hand-written stream reaches every event type and every cancel and expire reason, and was reviewed line by line* |
| `replay.rs` | *(M10)* §9: recorded sessions (all regimes, 4 strategies) replay to identical events; recording leaves the run unchanged and is deterministic; every command round-trips through the text format (proptest); tampering, dropped commands, reordering and missing headers are detected |

**`AI_LOG.md` (MUST be kept as you go):** whenever AI-generated code is wrong, add an entry with what it generated, the symptom, the diagnosis and the fix. SUBMISSION.md §8 requires at least one real instance.

---

## 12. Milestones (build in this order and keep `cargo test` green after each)

1. Skeleton, config loading and validation, Dockerfile, Makefile. **Time the cold build.**
2. Engine (§3) plus `engine_props.rs` and the bug regressions.
3. Ledger (§6) plus `ledger_props.rs`.
4. Simulator (§4) with LP, noise and informed traders, plus `NaiveMM`, a single run end to end and the determinism test.
5. Metrics and bench harness (§8), so the numbers for naive come out.
6. Risk gate (§7) plus `risk_props.rs`.
7. A–S with estimators (§5.2–5.4) plus `strategy_props.rs`.
8. Momentum trader, sniper, regimes and the held-out regime, plus `adversarial.rs`.
9. Toxicity layer (§5.5), then logreg as an ablation.
10. Replay (§9), latency report and final sizing for the 3-minute budget.

SUBMISSION.md and README come after milestone 10. They are not part of this spec.
