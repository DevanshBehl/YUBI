# yubi-mm: adversarial market-making agent

[![ci](https://github.com/DevanshBehl/yubi-challenge-devansh-behl/actions/workflows/ci.yml/badge.svg)](https://github.com/DevanshBehl/yubi-challenge-devansh-behl/actions/workflows/ci.yml)

A deterministic limit-order-book simulator with adversarial traders and a
market maker (MM) that has to quote both sides against them. The traders
are informed traders, a fee-aware sniper, momentum traders and a held-out
flash crash. The submitted agent is **A–S + toxicity + governor
(submitted)** (`as_tox_gov`): Avellaneda–Stoikov (A–S) quoting plus a
toxicity layer and a compliance governor. It is benchmarked against
**Naive MM (tuned baseline)** (`naive_tuned`) and **A–S
(Avellaneda–Stoikov)** (`as`) on eval seeds 1000–1099 and a held-out
regime. **One command:** `make run` builds the image from scratch and runs
the default bench in **49 s cold on a fresh GitHub Actions runner**
(ubuntu-latest, image pulls included; the job gates at 180 s; see
[Build timing](#build-timing)).

![Paired Δ PnL at true value V vs Naive MM (tuned baseline)](docs/img/results.svg)

![Anatomy of a jump](docs/img/jump.svg)

The jump is chosen by a rule declared in the spec before the chart existed:
eval seed 1000, toxic regime, the first ≥ 5σ jump after warmup.
- **Naive MM (tuned baseline)** enters the window long 38 lots and holds 41
  into the 10.5-tick drop. That inventory accounts for ≈ −432 of its −511
  over the window. It then buys a net 8 more lots on the way down, ending
  at +49.
- **The submitted agent** holds no inventory into the jump. It sells 4 lots
  into the drop and ends the window +6.

**Full report:** [`docs/report.html`](docs/report.html) is committed;
download it and open it locally, since GitHub shows HTML as source. It is
self-contained, with no scripts. It has these charts, whole-session PnL and
inventory paths, markout curves, the paired tables with the held-out
section, the obligation table and the competing-MM head-to-head. `make run`
writes the same page to `out/report.html`; only `make bench-full` adds the
competition section.

## Quick start

**Requirements:** Docker and `make` (nothing else; the Rust toolchain is pinned inside the image).

```bash
git clone https://github.com/DevanshBehl/yubi-challenge-devansh-behl.git
cd yubi-challenge-devansh-behl
make run
```

`make run` builds the image and runs the full benchmark: 3 strategies × 5 regimes × 100 seeds = 1,500 sessions. It takes about 50 s cold on a fresh GitHub Actions runner, including image downloads.

**Without `make`** (the commands `make run` executes):

```bash
docker build -t yubi-mm:local .
mkdir -p out
docker run --rm -v "$PWD/out:/app/out" yubi-mm:local
```

**Outputs** (in `out/`): `summary.md` (results tables), `results.csv` (one row per session), `report.html` and `img/*.svg` (charts; open in a browser), `latency.md` / `latency.csv` (decision latency; wall-clock, so not part of the deterministic output).

**Other commands:**

| Command | What it does |
|---|---|
| `make test` | Full test suite (unit, property, adversarial, determinism, golden) |
| `make bench-full` | All strategies, both fee schedules, competing-MM check (`out-full/`, `docs/RESULTS_FEES.md`, `docs/RESULTS_COMPETITION.md`, `docs/report.html`) |
| `make replay-check` | Record a session and replay it event-for-event |
| `make run-local` | Same as `make run` without Docker (needs the pinned Rust toolchain) |
| `make validate` | Load and validate every config |
| `cargo run --release -- tune-naive` / `tune-as` / `tune-tox` / `select` | Tuning grids and the final-agent rule (tuning seeds only; `docs/DISCLOSURES.md`) |
| `cargo run --release -- calibrate` | Environment statistics (`docs/CALIBRATION.md`) |

## Glossary

| term | meaning |
|---|---|
| **V** | the hidden true (fundamental) value, a random walk with jumps; agents never see it |
| **mid** | the midpoint of the visible best bid and ask ("market mid") |
| **markout** | a fill's gain per lot h steps later: (reference − fill price) × side; negative = picked off |
| **adverse selection** | losing to better-informed traders: fills just before the price moves against you |
| **inventory skew** | shifting both quotes away from the side you are already long or short |
| **γ** | A–S risk aversion: how strongly inventory skews the quotes |
| **k** | A–S order-arrival decay: how fast fill probability falls with distance from the mid |
| **obligation / presence** | quote both sides (≥ 1 lot, comparable size, ≤ 6 ticks wide) on ≥ 50% of steps; presence = % of steps that qualify |
| **governor** | allows a toxicity pull only while presence stays ≥ 60%, counting in-flight steps as absent |
| **tuning vs eval seeds** | parameters chosen on seeds 0–49 only; results reported on seeds 1000–1099 |
| **held-out regime** | `heldout_flash`, a flash crash never used for any choice |
| **paired t-stat** | t-statistic of the per-seed difference between two strategies on the same seed |
| **tick·lot** | PnL unit: one tick of price on one lot |

Abbreviations: MM = market maker; LP = liquidity provider (a passive
background quoter); bp = basis point (0.01%). Strategy IDs
(`naive_tuned`, `as`, `as_tox_gov`, …) are used in configs, CLI flags and
`results.csv`. The reports use the names above.

### Competing market makers (late robustness check)

Added in the final round, after the agent was selected, and run only in
`make bench-full` (`docs/RESULTS_COMPETITION.md`). The submitted agent
shares one market with Naive MM (tuned baseline) and A–S. Each is a full MM
with its own risk gate and kill switch. Eval seeds 1000–1099, base fees.

**Head-to-head inside the same shared-market runs** (Δ PnL at V, paired by
seed, with t-stat and win rate), plus the agent against its own single-MM
run:

| regime | submitted − Naive MM (tuned) | submitted − A–S | submitted's share of MM volume | submitted vs its single-MM run | obligation met |
|---|---|---|---|---|---|
| calm | +267 (t 10.1, 92%) | −189 (t −6.1, 24%) | 38% | −101 (t −4.9) | 100% |
| trending | +2508 (t 10.1, 88%) | −110 (t −1.5, 42%) | 39% | −373 (t −5.5) | 100% |
| volatile | +2972 (t 9.5, 81%) | +1526 (t 13.7, 93%) | 33% | +46 (t 0.3) | 100% |
| toxic | +1712 (t 7.7, 75%) | +1359 (t 13.4, 91%) | 34% | −604 (t −10.4) | 100% |
| **heldout_flash** | +345 (t 5.1, 70%) | +262 (t 5.3, 68%) | 36% | −109 (t −3.0) | 100% |

- **Head-to-head ranking survives competition.** In the shared market the
  submitted agent beats the naive MM in every regime. It beats A–S in
  volatile, toxic and held-out, and loses to it in calm (and in trending,
  not significantly). This is the same pattern as in single-MM runs.
- **Compliance survives:** every run still meets the obligation.
- **Absolute PnL does not.** It falls against the agent's own single-MM run
  in four of five regimes. In toxic, A–S takes 53% of MM volume at the
  touch while informed flow still reaches everyone. The agent's markout
  after 10 steps vs V worsens from −0.42 to −1.22.
- The agent was designed and tuned as the only MM in the book. This is a
  limitation, not a tuned result.

## Running this agent on an external exchange

The [`Agent`](src/agent/mod.rs) trait is the only boundary between the
strategy and the market:

```rust
pub trait Agent {
    fn on_step(&mut self, view: &MarketView, own_events: &[Event]) -> Vec<Action>;
    fn toxicity(&self) -> Option<f64>;   // read by the kill switch
}
```

Nothing in `as_tox_gov` touches the engine, the ledger, the fundamental V or
the simulator. An adapter for a real venue builds a `MarketView` and an
event list from the venue's feeds, and turns `Action`s into orders.

**`MarketView` from venue data:**

| field | source on a real venue |
|---|---|
| `bids`, `asks` (top `book_depth` levels) | L2 market-data feed |
| `trades` (price, qty, aggressor side) | public trade feed, aggressor flag |
| `mark_mid_x2`, `last_trade` | derived from the two above |
| `own_orders`, `inventory` | the adapter's order and position state, reconciled with the venue |
| `maker/taker_fee_tenth_bps` | the venue's fee schedule |
| `status`, `can_quote`, `flatten`, `kill_switch` | the session calendar and the adapter's own risk layer |

**`Action` → venue orders:**

| action | venue order |
|---|---|
| `Place` | post-only limit order (GTC) |
| `Cancel` | cancel by order id |
| `Replace` | cancel/replace (amend); on venues without it, a cancel then a new order |
| `ReduceQty` | amend down, keeping queue priority |

**`own_events`:** the venue's execution reports for the agent's own orders,
mapped to `Fill` / `Accepted` / `Cancelled` / `Rejected`. Fills must be
reported back: the toxicity markout and the inventory both depend on them.

**Must come from config** (`configs/base.toml`; none is hard-coded):
- tick size and lot size (prices and quantities are integer ticks and lots);
- the fee schedule;
- the session (open, close, flatten window, warmup);
- order latency `sim.mm_latency`, which sets the A–S horizon timing and the
  governor's in-flight allowance;
- the obligation (spread, size, presence);
- the risk limits.

**Assumptions an adapter must honour, or re-validate the agent:**
- The venue supports **post-only** orders and **cancel/replace**.
- **Own fills come back** before the next decision.
- Decisions are made on a **fixed step** (`dt` = 0.1 s here). The agent's
  half-lives are in seconds and converted with `dt`.
- The governor counts presence from `own_orders`, so that state must be
  exact.
- The mid comes from the visible book. The agent never needs V; markouts
  are measured against the mid.

## Method and results

### Obligation (§7.1)

Both sides must be quoted at the same step. Each side needs ≥ 1 lot, and the
two sizes must be comparable (min ≥ 0.5 × max at the best own prices). The
own spread must be ≤ 6 ticks. This must hold on ≥ **50%** of the steps after
warmup and before flatten. A strategy is FAILING in a regime when fewer than
95% of its runs meet it.

The rules are taken from MiFID II RTS 8 (Delegated Regulation (EU) 2017/578,
Art. 1). The mapping is in spec §7.1, as an analogy. In practice the
comparable-size rule costs 0.5–5% of steps and fails no strategy.

### Environment (M8)

- one fee-aware **sniper** in every regime;
- one **momentum** trader in trending, volatile and heldout_flash;
- trending's drift **sign is drawn per seed** (±μ, 50/50), so the evaluation
  doesn't depend on its direction.

Calibration, targets and the three parameter changes (momentum threshold
0.04, sniper jump threshold 3, toxic informed θ 2.5) are in
docs/CALIBRATION.md.

### Tuned parameters (tuning seeds 0–49 only, lexicographic: obligation first, then mean PnL at V)

| strategy | parameter | grid | frozen | note |
|---|---|---|---|---|
| `naive_tuned` | half-spread h | 1.0, 1.5, …, 5.0 | **2.5** | h ≥ 3 rounds to a 6–7-tick spread and fails the obligation everywhere; unchanged across M6–M8 |
| `as` | γ | 1e-5 … 1e-2 | **3e-4** | see below |
| `as_gamma0` | γ = 0 | – | – | the γ → 0 limit: spread 2/k, no inventory skew |

**γ history:**
- **M7:** the grid {1e-4 … 1e-2} hit its lower edge at 1e-4. The
  pre-declared rule (extend by decades, tuning seeds only) added 1e-5, which
  scored −954 against −376, so 1e-4 stood as an interior optimum.
- **M8:** re-running the same rule on the M8 environment picked 3e-4 (mean
  −397 against −497 for 1e-4).

**Implied skew** `γ·σ²·τ` at mid-session (τ = 245 s), per lot of inventory,
using the bench's mean σ̂:

| regime | σ̂ | skew per lot | per 5-lot quote |
|---|---|---|---|
| calm | 1.02 | 0.08 ticks | 0.38 ticks |
| trending | 1.41 | 0.15 ticks | 0.73 ticks |
| volatile | 4.63 | 1.58 ticks | 7.9 ticks |
| toxic | 1.89 | 0.26 ticks | 1.3 ticks |

### Results (M8, eval seeds 1000–1099, base fees)

`make run` reports base fees only. Fee sensitivity (0.5 bp maker rebate) is
in docs/RESULTS_FEES.md (`make bench-full`).

PnL at V is mean ± 95% CI. Δ is paired against `naive_tuned` on the same seed.

| regime | naive_tuned | naive | as | as_gamma0 | Δ as (t, win rate) | Δ as_gamma0 (t) |
|---|---|---|---|---|---|---|
| calm | 326 ± 91 | 468 ± 100 | 610 ± 29 | 624 ± 126 | +284 ± 92 (+6.1, 81%) | +298 (+4.2) |
| trending | 533 ± 686 | −1223 ± 757 | 263 ± 69 | −4302 ± 709 | −270 ± 688 (−0.8, 42%) | −4834 (−10.1) |
| volatile | −1117 ± 525 | −1754 ± 542 | −853 ± 173 | −1130 ± 621 | +264 ± 530 (+1.0, 51%) | −14 (−0.1) |
| toxic | −2196 ± 468 | −2584 ± 444 | −1581 ± 157 | −2539 ± 473 | **+615 ± 454 (+2.7, 56%)** | −343 (−2.3) |
| heldout_flash | 167 ± 210 | 95 ± 226 | 183 ± 68 | 34 ± 225 | +17 ± 222 (+0.2, 47%) | −133 (−1.3) |

All strategies meet the obligation in ≥ 99% of runs in every regime. The
kill switch never trips.

Read honestly:
- **A–S beats `naive_tuned` clearly only in calm (t +6.1) and toxic (t
  +2.7).**
- **Trending, volatile and held-out are statistical ties.** The trending
  loss from M7 (t −2.5) is now t −0.8.
- **Risk is where A–S consistently wins:** inventory sd 3.8–6.3 against
  8.5–20.8 for naive_tuned, with a lower PnL variance in every regime.
- **The inventory skew is what makes A–S work.** `as_gamma0` has the same
  estimators and spread model without the skew. It ties A–S in calm but
  loses 4,300 per session in trending and is no better than naive in
  volatile, toxic and held-out, with an inventory sd of 15–22.

**PnL decomposition** at V: spread + adverse + inventory − fees = PnL at V. h =
10 steps for adverse. Fees are 0 at base: a maker pays no fee.

| regime | strategy | spread | adverse | inventory | PnL at V |
|---|---|---|---|---|---|
| calm | naive_tuned | 227 | 29 | 69 | 326 |
| calm | as | 719 | −122 | 14 | 610 |
| calm | as_gamma0 | 646 | −36 | 13 | 624 |
| trending | naive_tuned | 345 | 54 | 134 | 533 |
| trending | as | 849 | −263 | −323 | 263 |
| trending | as_gamma0 | 785 | −121 | −4966 | −4302 |
| volatile | naive_tuned | 2135 | −3327 | 75 | −1117 |
| volatile | as | 1408 | −2261 | −0 | −853 |
| volatile | as_gamma0 | 2042 | −3307 | 135 | −1130 |
| toxic | naive_tuned | 779 | −2734 | −241 | −2196 |
| toxic | as | 1000 | −2635 | 54 | −1581 |
| toxic | as_gamma0 | 935 | −3178 | −296 | −2539 |
| heldout_flash | naive_tuned | 388 | −183 | −38 | 167 |
| heldout_flash | as | 847 | −591 | −73 | 183 |
| heldout_flash | as_gamma0 | 797 | −589 | −174 | 34 |

What the decomposition shows:
- **A–S** captures 2–3× naive_tuned's spread in calm and trending by quoting
  tighter (3.4–3.8 ticks against 5.4) and pays more adverse selection for it.
- **Volatile:** A–S's edge comes from adverse selection, because the clamp
  (binding 57% of the time) and the skew cut its exposure.
- **`as_gamma0`'s trending loss** is almost all inventory PnL.

### Toxicity layer (M9, spec §5.5)

`as_tox` is A–S (γ frozen at 3e-4) plus four causal, online-z-scored
features:
- signed taker-flow imbalance;
- top-of-book OFI;
- own-fill markout at h = 10 against the **mid**;
- short/long σ ratio.

Per side, the threat score is the clamped equal-weight mean in the threat
direction (aggressive buying threatens the ask). The layer:
- widens the threatened side by α·score ticks;
- leans r by κ·imbalance·σ̂;
- sizes within the RTS 8 comparable-size rule;
- pulls the threatened side above `pull_threshold`, for a 20-step cooldown.

`as_tox_logreg` replaces the score with an online SGD logistic regression
predicting P(markout₁₀ < 0).

**Tuning:** the 27-point grid (α ∈ {0, 1, 2}, κ ∈ {0, 0.5, 1}, pull ∈ {0.6,
0.8, never}) was declared in the spec before running and searched on tuning
seeds only. It chose **α = 2 (grid edge, disclosed), κ = 0.5, pull 0.8**,
which met the obligation in every tuning regime but only just (96–100% of
runs).

Eval seeds 1000–1099, base fees, paired on the same seed (from
`make bench-full`; `make run` has `naive_tuned`, `as` and `as_tox`). A cell
under Δ adverse-selection cost is the change in the adverse-selection component; positive
means less adverse selection.

**Does toxicity add value over A–S?** Δ = strategy − `as`:

| regime | as_tox Δ PnL at V (t) | Δ adverse-selection cost | Δpresence (pp) | % steps with a side pulled | as_tox_logreg Δ PnL at V (t) | Δ adverse-selection cost | Δpresence |
|---|---|---|---|---|---|---|---|
| calm | **−270 ± 51 (−10.4)** | −50 | −24.7 | 26.9 | **−330 ± 33 (−19.7)** | +125 | +4.2 |
| trending | **−186 ± 113 (−3.3)** | −89 | −24.0 | 26.5 | +93 ± 84 (+2.2) | +241 | +4.3 |
| volatile | +1655 ± 289 (+11.4), **FAILING** (93% met) | +2050 | −29.1 | 33.5 | +515 ± 259 (+3.9) | +1040 | −0.4 |
| toxic | **+1182 ± 171 (+13.7)** | +1587 | −28.7 | 33.7 | **+1050 ± 140 (+14.9)** | +1528 | +2.9 |
| heldout_flash | +137 ± 101 (+2.7) | +354 | −27.6 | 30.7 | +68 ± 71 (+1.9) | +463 | +4.5 |

Against `naive_tuned`:

| regime | as | as_tox | as_tox_logreg |
|---|---|---|---|
| calm | +284 (+6.1) | +15 (+0.3) | −46 (−1.0) |
| trending | −270 (−0.8) | −455 (−1.3) | −177 (−0.5) |
| volatile | +264 (+1.0) | +1919 (+6.7), FAILING | +779 (+2.8) |
| toxic | +615 (+2.7) | +1798 (+7.7) | +1665 (+7.3) |
| heldout_flash | +17 (+0.2) | +154 (+1.4) | +85 (+0.8) |

Read honestly:
- **Toxicity adds value where flow is toxic and costs where it isn't.** In
  toxic (and held-out, t +2.7) `as_tox` cuts adverse selection by 60% and
  beats `as` clearly. In calm and trending it loses money against `as`
  (t −10.4, −3.3).
- **Its presence cost is large:** about 25–29 points, from pulling 27–34% of
  steps. In volatile that pushes it under the obligation in 7% of runs, so
  it is **FAILING there despite the best PnL**.
- **The calm loss is structural, not bad luck.** Online z-scoring measures
  each feature against its own recent history, so the score fires about as
  often in a quiet market as in a toxic one (pulled 27% in calm, 34% in
  toxic).
- **`as_tox_logreg` barely pulls** (0–1.7%). Its probability score averages
  ≈ 0.5, so α = 2 widens it by about a tick on most steps. Its gains in
  volatile and toxic, and its loss in calm, look like those of a wider A–S
  rather than of selective prediction. That reading is a hypothesis this
  bench does not separate (it would need an A–S + constant-widening
  control).
- Nothing was re-tuned after these numbers.

### Toxicity layer v2: one pre-declared round (M9 review)

The v1 results above are kept as they were. The v2 diagnosis and changes were
written into spec §5.5 before any v2 run:
- **Absolute gate:** the layer acts only while the own-fill markout EWMA is
  below −1 × the own half-spread.
- **Compliance governor:** pulls are allowed only while running presence is
  ≥ 60%, counting in-flight steps as absent.
- **Control `as_widen`:** A–S + 1 tick per side.

α, κ, pull_threshold and γ stayed frozen; nothing was re-tuned.

Eval seeds 1000–1099, base fees, paired on the same seed
(`make bench-full`):

| regime | strategy | met | Δ PnL at V vs `as` (t) | vs `naive_tuned` (t) | Δ adverse-selection cost vs `as` | presence % | % steps with a side pulled | % steps gate open |
|---|---|---|---|---|---|---|---|---|
| calm | as_widen | 100% | −328 (−17.4) | −44 (−1.0) | +128 | 98.2 | – | – |
| calm | as_tox (v1) | 100% | −270 (−10.4) | +15 (+0.3) | −50 | 68.9 | 26.9 | – |
| calm | as_tox_v2 | 100% | +15 (+1.5) | +299 (+6.6) | −2 | 93.5 | 0.1 | 0.1 |
| calm | as_tox_logreg (v1) | 100% | −330 (−19.7) | −46 (−1.0) | +125 | 97.9 | 0.0 | – |
| calm | as_tox_logreg_v2 | 100% | +3 (+0.3) | +288 (+6.2) | +1 | 93.6 | 0.0 | 0.3 |
| trending | as_widen | 100% | +4 (+0.1) | −266 (−0.8) | +227 | 97.2 | – | – |
| trending | as_tox (v1) | 100% | −186 (−3.3) | −455 (−1.3) | −89 | 68.7 | 26.5 | – |
| trending | as_tox_v2 | 100% | −30 (−0.9) | −299 (−0.9) | +2 | 92.2 | 0.4 | 0.6 |
| trending | as_tox_logreg (v1) | 100% | +93 (+2.2) | −177 (−0.5) | +241 | 97.0 | 0.0 | – |
| trending | as_tox_logreg_v2 | 100% | −9 (−0.3) | −279 (−0.8) | −1 | 92.6 | 0.0 | 0.5 |
| volatile | as_widen | 100% | +97 (+1.1) | +361 (+1.4) | +117 | 88.5 | – | – |
| volatile | as_tox (v1) | **93% FAILING** | +1655 (+11.4) | +1919 (+6.7) | +2050 | 58.1 | 33.5 | – |
| volatile | as_tox_v2 | 100% | +144 (+1.1) | +407 (+1.5) | +146 | 83.5 | 4.4 | 6.5 |
| volatile | as_tox_logreg (v1) | 100% | +515 (+3.9) | +779 (+2.8) | +1040 | 86.8 | 0.5 | – |
| volatile | as_tox_logreg_v2 | 100% | +153 (+1.7) | +417 (+1.5) | +288 | 86.9 | 0.1 | 4.4 |
| toxic | as_widen | 100% | +357 (+7.2) | +972 (+4.4) | +607 | 93.8 | – | – |
| toxic | as_tox (v1) | 99% | +1182 (+13.7) | +1798 (+7.7) | +1587 | 60.6 | 33.7 | – |
| toxic | as_tox_v2 | 100% | −15 (−0.3) | +601 (+2.6) | +3 | 85.9 | 4.0 | 5.0 |
| toxic | as_tox_logreg (v1) | 100% | +1050 (+14.9) | +1665 (+7.3) | +1528 | 92.2 | 1.7 | – |
| toxic | as_tox_logreg_v2 | 100% | +53 (+1.1) | +668 (+3.0) | +59 | 88.8 | 0.7 | 4.7 |
| **heldout_flash** | as_widen | 100% | −2 (−0.1) | +15 (+0.1) | +385 | 97.1 | – | – |
| **heldout_flash** | as_tox (v1) | 97% | +137 (+2.7) | +154 (+1.4) | +354 | 64.8 | 30.7 | – |
| **heldout_flash** | as_tox_v2 | 100% | +25 (+0.8) | +42 (+0.4) | +13 | 91.7 | 0.6 | 0.8 |
| **heldout_flash** | as_tox_logreg (v1) | 100% | +68 (+1.9) | +85 (+0.8) | +463 | 96.9 | 0.0 | – |
| **heldout_flash** | as_tox_logreg_v2 | 100% | +30 (+1.1) | +47 (+0.4) | +4 | 92.2 | 0.0 | 0.7 |

Read honestly:
- **The gate fixes v1's failure modes by mostly switching the layer off.**
  It opens on only 0.1–6.5% of quoting steps, even in toxic flow: the
  1 s markout against the mid rarely exceeds the ~2-tick own half-spread. So
  v2 behaves almost exactly like A–S:
  - calm, trending and held-out are within noise of `as` (|t| ≤ 1.5);
  - presence is back to 84–94%, with 100% of runs met everywhere;
  - **v1's large toxic and volatile gains are gone** (toxic −15 and +53 vs
    `as`).
  - c = 1 was fixed in advance and is not revisited here.
- **The governor never had to act at the frozen settings** (blocked on
  ≤ 0.04% of steps), because the gate rarely lets a pull start. Its
  guarantee is shown by the property test and by the stress test (gate
  forced open, pull threshold 0): there v1 drops below 50% presence and v2
  stays at or above it.
- **`as_widen` separates logreg's prediction from plain widening:**
  - **In calm,** `as_widen` loses −328 vs `as` and v1 `as_tox_logreg` loses
    −330. The logreg's calm loss is entirely what one tick of widening
    costs.
  - **In toxic,** `as_widen` gains +357 (t 7.2) but `as_tox_logreg` gains
    +1050, and its Δ adverse-selection cost is 2.5× larger (+1528 vs +607). Volatile shows
    the same pattern (+515 vs +97). So beyond widening, the logreg's
    side-specific widening, sizing and lean do add value where flow is
    toxic.
- **No version is good in every regime.** v1 wins big in toxic flow and
  loses in calm. v2 is A–S. `as_widen` trades calm for toxic.

### Submitted agent

The rule was declared (now in docs/DISCLOSURES.md) before any v2 run (tuning seeds,
obligation met in all tuning regimes, then the highest mean paired Δ PnL at V
vs `naive_tuned`). It selected **`as_tox` (v1)**: mean +752 on tuning seeds,
ahead of `as_tox_logreg` +510, `as_tox_logreg_v2` +156, `as` +124 and
`as_tox_v2` +119. Every candidate met the obligation in all four tuning
regimes, but `as_tox` only just (96% of runs in volatile and toxic).

It is now `bench.default_agent` (the `run` default) and is in `make run`.
Its eval numbers, as they came out:
- **vs `naive_tuned`:** calm +15 (t 0.3), trending −455 (−1.3), volatile
  +1919 (+6.7), toxic +1798 (+7.7), held-out +154 (+1.4).
- **Obligation:** it **FAILS volatile on eval seeds (93% of runs met, under
  the 95% bar)**. Held-out meets it at 97%.

The rule rewards mean PnL once the obligation is met on tuning seeds, and the
agent it chose has a thin compliance margin that does not hold out of
sample. The rule was not changed after seeing this.

### Amended selection and the submitted agent `as_tox_gov` (post-eval, disclosed)

**After** seeing the eval failure above, I made two changes. Both are
documented in docs/DISCLOSURES.md:
1. **New ablation, `as_tox_gov`:** v1 `as_tox` (no gate) plus the v2
   compliance governor. α, κ, pull_threshold and γ stay frozen.
2. **Stricter selection rule.** A strategy is eligible if:
   - it meets the obligation in ≥ 99% of tuning runs in every tuning regime;
     or
   - it has the governor and passes the spread/size test in ≥ 99% of those
     runs.

   The pre-declared fallback was `as`.

Re-running `yubi-mm select` on tuning seeds:
- `as_tox` v1 is now ineligible (96% in volatile and toxic).
- **`as_tox_gov` wins:** eligible under (a) with 100% of runs met in every
  tuning regime, mean Δ PnL at V +665 vs `naive_tuned`. The runner-up is
  `as_tox_logreg` at +510.

It is the default agent and is in `make run`. Its eval numbers, as they
came out (seeds 1000–1099, base fees, paired):

| regime | met | PnL at V | Δ vs `naive_tuned` (t, win) | Δ vs `as` (t, win) | Δ adverse-selection cost vs `as` | presence % (min run) | % steps with a side pulled | % steps governor blocked a pull |
|---|---|---|---|---|---|---|---|---|
| calm | 100% | 368 | +42 (+0.9, 55%) | −242 (−11.0, 15%) | −40 | 70.6 (61.6) | 25.3 | 2.1 |
| trending | 100% | 152 | −381 (−1.1, 44%) | −111 (−2.0, 42%) | −84 | 70.6 (61.1) | 24.5 | 2.0 |
| volatile | 100% | 362 | +1479 (+5.1, 70%) | +1215 (+8.1, 84%) | +1673 | 64.8 (60.0) | 25.1 | 6.2 |
| toxic | 100% | −408 | +1788 (+7.3, 75%) | +1173 (+13.2, 96%) | +1577 | 65.9 (60.0) | 28.2 | 4.4 |
| **heldout_flash** | 100% | 311 | +144 (+1.3, 47%) | +127 (+2.6, 58%) | +335 | 69.5 (59.9) | 25.9 | 3.3 |

Read honestly:
- **Compliance:** `as_tox_gov` keeps most of v1's gains where flow is toxic
  or volatile and meets the obligation in every eval run. The governor holds
  each run's presence at about 60% at the minimum, where v1 went as low as
  45%.
- **What it gives up:** most of v1's volatile edge (+1215 vs +1655 against
  `as`).
- **It still loses to `as` in calm** (−242, t −11) **and in trending**
  (−111, t −2.0). The governor caps presence but does not fix v1's
  calm-market over-firing.
- **Held-out:** +127 vs `as` (t 2.6), +144 vs `naive_tuned` (t 1.3, within
  noise).
- **Both the ablation and the amended rule came after the eval results were
  seen.** No further changes were made after these numbers.

## Replay and latency (M10)

```
make replay-check
# = yubi-mm run --regime toxic --seed 1000 --record --out out
#   yubi-mm replay out/run_1000.cmds
replay OK: 30992 commands -> 36606 events, fnv1a64=0ae76baefd4e899d (identical to the recording) in 0.01 s
```

- **`run --record`** writes `out/run_<seed>.cmds`: one text line per engine
  command, an engine-parameter header and an event count + digest trailer.
- **`replay`** rebuilds a fresh engine from the file alone and checks that
  the events are identical. The engine is a pure function of its commands
  (§3), so any divergence is a bug or a tampered file.
- **`tests/golden.rs`** pins the engine's exact output for a hand-written
  37-command stream that reaches every event type and every cancel and
  expire reason.
- **Decision latency** of every strategy is reported in `out/latency.md`.
  The 2-vCPU figures are in `docs/LATENCY.md`: the median decision takes
  0.04–0.33 µs, and median p99 is at most 0.58 µs.

## Build timing

**Primary figure: CI** (`.github/workflows/ci.yml`, GitHub Actions,
ubuntu-latest, fresh runner, verified cold: the log shows the base-image
layers downloading). Measured on the M10 commit:

| Step | Time |
|---|---|
| **cold `make run`** (pull pinned images + build from scratch + default bench) | **49 s** (gate: ≤ 180 s, passed) |
| `cargo test --locked` | 2 min 17 s |
| whole CI job (lint, test, cold `make run`) | 3 min 26 s |

The final round adds `out/report.html` to `make run`: two traced sessions
and the page, about 1 s locally. The CI figure is for M10 and will be
re-measured by the job on the final commit.

The pinned images are `rust:1.98.0-slim-trixie@sha256:17d1ba89…` and
`debian:trixie-20260824-slim@sha256:d7e12182…`, which is the exact
Debian base of the rust image and shares its single rootfs layer.

<details><summary>Footnote: local measurements on a ≈ 0.5 MB/s link (M1 Mac, Docker 29.2, 12-CPU VM)</summary>

"Cold" here means both pinned images removed and `docker builder prune -af`.
On this link the rust image pull alone (330–427 s) exceeds the 3-minute
budget. Everything after the pull fits easily: on 2 vCPUs, crates fetch 14 s,
compile 8–9 s and bench 24.6 s, about 50 s in total.

| Step | Time |
|---|---|
| `docker pull` rust:1.98.0-slim-trixie (pinned digest) | 330 s |
| `docker pull` debian:trixie-20260824-slim (pinned digest, after rust) | 9.6 s (was 48 s with an unrelated debian digest) |
| **Pull total** | **≈ 340 s** |
| `make run` with images present, no build cache (build + run), M4 | 21–34 s (two runs) |
| **`make run` with images present, no build cache, M5 bench (2,000 sessions)** | **36.8 s** (build 16.6 s, bench 12.6 s on 12 threads) |
| M5 bench alone with `docker run --cpus=2` | 47.7 s |
| **M6**: bench with full checks every 100 steps (`sim.invariant_every`), 12 threads | **6.6 s** (was 12.6 s) |
| **M6**: bench alone with `docker run --cpus=2` | **31.3 s** (was 47.7 s) |
| **M6**: `make run`, no build cache | 73–86 s (three runs): crates.io index ≈ 36 s + downloads ≈ 10 s on this link, compile ≈ 20 s, bench ≈ 6.5 s |
| **M7**: `make run`, no build cache, 3,000 sessions | 103 s: crates.io index ≈ 34 s + downloads/compile ≈ 46 s, bench 12.8 s on 12 threads (21–32 s when the laptop was loaded); bench alone on 2 vCPUs (`docker run --cpus=2`): **50.1 s** |
| **M8**: `make run`, no build cache, 2,000 sessions, base fees | 81 s: crates.io index and downloads ≈ 47 s, compile ≈ 12 s after that, bench 8.3 s on 12 threads; bench alone on 2 vCPUs: **34.2 s**. `make bench-full` (with fee cases, 4,000 sessions): 37 s on 12 threads |
| **M9**: `make run`, no build cache, 1,500 sessions (naive_tuned, as, as_tox), base fees | 37 s: crates.io ≈ 8 s, downloads/compile ≈ 14 s, bench 7.0 s on 12 threads; bench alone on 2 vCPUs: **26.6 s**. `make bench-full` (6 strategies × 2 fee cases, 6,000 sessions): 58.8 s on 12 threads |
| **M9 v2**: `make run` (naive_tuned, as, as_tox = default agent), 1,500 sessions | bench 6.5 s on 12 threads, **26.0 s on 2 vCPUs**; `make bench-full` (9 strategies × 2 fee cases, 9,000 sessions): 64.6 s on 12 threads |
| **M10 (final)**: `make run`, no build cache, images present (12-CPU VM) | **26.2 s** (bench 5.5 s on 12 threads) |
| **M10 (final), 2 vCPUs**: cold `cargo fetch` + release build in `docker run --cpus=2` of the pinned rust image (`RUSTUP_TOOLCHAIN` as in the Dockerfile) | crates fetch 14.3 s, compile 8.1–9.4 s (two runs) |
| **M10 (final), 2 vCPUs**: bench (`docker run --cpus=2`, 1,500 sessions) | **24.6 s**; results byte-identical to the 12-thread run |
| **M10 budget on 2 vCPUs, images present** | ≈ 14 + 9 + 2 (image export) + 25 ≈ **50 s of the 150 s budget** |
| **Fully cold `make run` (pull + build + run)** | **≈ 360–375 s** |

</details>

**Final: 132 tests** (`cargo test --locked`), adding `competition.rs` and
`report.rs`. CI ran the M10 commit's 126 tests in 2 min 17 s.

**Property tests:** 24, generating 6,936 cases per run:
- `engine_props` 4 × 256;
- `ledger_props` 5 × 256;
- `replay` 2 × 256;
- `risk_props` 512 op streams + 24 adversarial sessions;
- `strategy_props` 6 × 512 + 1 × 256;
- `toxicity_props` 4 × 64.

**Mutation testing:** 58 bugs planted by hand across nine rounds, M2–M10.
56 are caught; every one that first survived got a new or stronger test
(AI_LOG #3, #7, #9, #11, #12). The other 2 cannot be caught: an equivalent
mutant (FOK overcounting, M2) and a no-op (M9 v2).

| round | planted | caught |
|---|---|---|
| M2 engine | 4 | 3 + 1 equivalent |
| M3 engine follow-up | 3 | 3 |
| M3 ledger | 4 | 4 |
| M6 risk gate + simulator | 9 | 9 |
| M7 strategy | 7 | 7 |
| M8 traders and statistics | 10 | 10 |
| M9 toxicity | 8 | 8 |
| M9 v2 gate/governor | 6 | 5 + 1 no-op |
| M10 replay + golden | 7 | 7 |

History:
`cargo test --locked`: 75 tests, about 13 s warm (the dev profile uses
`opt-level = 1`; unoptimised, the 5,000-step sessions made it about 70 s),
plus 15 s to compile from an empty target directory. M6: 75 tests in about
15 s, including the invariant soak (5 regimes × 10 seeds, full checks every
step) and `risk_props` (512 model-checked op streams plus 24 adversarial
end-to-end sessions). M7: 88 tests in about 22 s, adding `strategy_props` (A–S
formula properties, rounding/clamp, estimator causality at the estimator
and agent level) with A–S added to the determinism and soak tests. M10: 126 tests in about 40 s, adding `replay.rs` and `golden.rs`. M8: 104 tests in about 28 s,
adding `adversarial.rs` (§11 scenarios) and unit tests for the momentum
trader, the sniper, the comparable-size rule and the per-seed drift sign. M9: 115 tests in about 41 s, adding
`toxicity_props.rs` (feature, score and agent causality; exact obligation
accounting under pulls; comparable size) and toxicity strategies in the
determinism and soak tests.
