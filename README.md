# yubi-mm: adversarial market-making agent

Work in progress. Build spec: `YUBI_MM_SPEC.md`. Full README after milestone 10.

## Run

```
make run        # docker build (pinned images, --locked) + bench, results in ./out
make test       # cargo test --locked
make run-local  # same bench without Docker
make validate   # load and validate every config
cargo run --release -- tune-naive   # naive half-spread grid search (tuning seeds)
cargo run --release -- tune-as      # A–S global gamma search (tuning seeds)
cargo run --release -- tune-tox     # as_tox (alpha, kappa, pull_threshold) grid (tuning seeds)
make bench-full                     # + fee cases -> out-full/, docs/RESULTS_FEES.md
cargo run --release -- calibrate    # environment statistics, docs/CALIBRATION.md
```

`make run` writes `out/results.csv` (one row per run), `out/summary.md`
(mean ± 95% CI per metric, paired comparisons against `naive_tuned`, base
fees, held-out regime separately) and `out/latency.csv` (decision latency;
wall-clock, so not part of the deterministic output).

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

### Tuned parameters (tuning seeds 0–49 only, lexicographic: obligation first, then mean PnL@V)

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

PnL@V is mean ± 95% CI. Δ is paired against `naive_tuned` on the same seed.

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

**PnL decomposition** at V: spread + adverse + inventory − fees = PnL@V. h =
10 steps for adverse. Fees are 0 at base: a maker pays no fee.

| regime | strategy | spread | adverse | inventory | PnL@V |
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
under Δadverse is the change in the adverse-selection component; positive
means less adverse selection.

**Does toxicity add value over A–S?** Δ = strategy − `as`:

| regime | as_tox ΔPnL@V (t) | Δadverse | Δpresence (pp) | pulled % | as_tox_logreg ΔPnL@V (t) | Δadverse | Δpresence |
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

## Build timing (re-measured at the M2 review)

"Cold" means both pinned base images removed (`docker rmi` by image id) and
`docker builder prune -af`. The runtime stage is pinned to the exact
`debian:trixie-slim` the rust builder image was built FROM. Both have the same
single rootfs layer (`sha256:41d65051…`), so after the builder pull the runtime
pull fetches only a manifest and config.

**CI (`.github/workflows/ci.yml`, ubuntu-latest, fresh runner):** the last step
times a cold `make run` and fails above 180 s. *Pending: no CI run yet (the repo
has no remote); record the job-summary number here after the first push.*

**Local, M1 Mac, Docker 29.2 (12-CPU VM), link ≈ 0.5 MB/s, 2026-12-04:**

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
| **Fully cold `make run` (pull + build + run)** | **≈ 360–375 s** |

On this link the rust pull alone exceeds the 3-minute budget; build+run uses
about 12–19% of it. The rust pull has varied between 330 s and 427 s across
runs, depending on the link.

`cargo test --locked`: 75 tests, about 13 s warm (the dev profile uses
`opt-level = 1`; unoptimised, the 5,000-step sessions made it about 70 s),
plus 15 s to compile from an empty target directory. M6: 75 tests in about
15 s, including the invariant soak (5 regimes × 10 seeds, full checks every
step) and `risk_props` (512 model-checked op streams plus 24 adversarial
end-to-end sessions). M7: 88 tests in about 22 s, adding `strategy_props` (A–S
formula properties, rounding/clamp, estimator causality at the estimator
and agent level) with A–S added to the determinism and soak tests. M8: 104 tests in about 28 s,
adding `adversarial.rs` (§11 scenarios) and unit tests for the momentum
trader, the sniper, the comparable-size rule and the per-seed drift sign. M9: 115 tests in about 41 s, adding
`toxicity_props.rs` (feature, score and agent causality; exact obligation
accounting under pulls; comparable size) and toxicity strategies in the
determinism and soak tests.
