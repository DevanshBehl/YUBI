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
cargo run --release -- calibrate    # environment statistics, docs/CALIBRATION.md
```

`make run` writes `out/results.csv` (one row per run), `out/summary.md`
(mean ± 95% CI per metric, paired comparisons against `naive_tuned`, per fee
case, held-out regime separately) and `out/latency.csv` (decision latency;
wall-clock, so not part of the deterministic output).

### Obligation (§7.1)

Both sides ≥ 1 lot with own spread ≤ 6 ticks on ≥ **50%** of the steps after
warmup and before flatten; a strategy is FAILING in a regime when fewer than
95% of its runs meet that. The 50% is anchored to MiFID II RTS 8 (Delegated
Regulation (EU) 2017/578, Art. 1). The quoted wording and its caveats are in
spec §7.1 and docs/CALIBRATION.md.

### Baseline: `naive_tuned`

`tune-naive` grid-searches h ∈ {1.0, 1.5, …, 5.0} (quotes `floor(mid − h)`,
`ceil(mid + h)`) on tuning seeds 0–49, the four tuning regimes and base fees.
The objective is **lexicographic**: (i) the most tuning regimes where the
obligation is met in ≥ 95% of runs, then (ii) the highest mean PnL@V over
those regimes.

| h | calm | trending | volatile | toxic | mean | regimes met |
|---|---|---|---|---|---|---|
| 1 | 920 ± 182 | -6341 ± 627 | -3574 ± 717 | -3249 ± 624 | -3061 | 4/4 |
| 2 | 377 ± 143 | -2174 ± 1079 | -1588 ± 645 | -1965 ± 585 | -1338 | 4/4 |
| **2.5** | 150 ± 130 | -3 ± 958 | -1145 ± 723 | -1634 ± 548 | **-658** | **4/4** |
| 3–5 | | | | | -83 … 305 | 0/4 |

For h ≥ 3 the rounded own spread is 6–7 ticks, over the 6-tick limit about
half the time. **`naive_tuned` is frozen at h = 2.5**, which meets the
obligation in every tuning regime and in held-out. Per-regime optima (context
only): unconstrained 1 / 3 / 4.5 / 5; constrained 1 / 2.5 / 2.5 / 2.5.

### Avellaneda–Stoikov (`as`, M7)

Spec §5.2–5.4. Finite horizon to the start of the flatten window. Online σ
and (A, k) come from causal estimators (§5.3). Quotes are rounded floor/ceil
with a 1-tick minimum spread. **Compliance clamp:** a model spread wider than
6 ticks is clamped to 6, centred on the reservation price. This is a
deliberate choice of obligation over model optimality, and `clamp_pct`
reports how often it binds. γ is one global value chosen by `tune-as` on
tuning seeds with the same lexicographic objective. Every γ in the grid meets
the obligation in 4/4 regimes, so the PnL tie-break picks **γ = 0.0001**,
the smallest value on the grid; the per-regime optimum is at the grid edge in
calm and volatile:

| γ | calm | trending | volatile | toxic | mean |
|---|---|---|---|---|---|
| **0.0001** | 644 ± 73 | 198 ± 174 | -413 ± 253 | -1932 ± 266 | **-376** |
| 0.0003 | 577 ± 43 | 484 ± 96 | -1181 ± 381 | -1546 ± 193 | -416 |
| 0.001 | 391 ± 49 | 125 ± 111 | -2251 ± 535 | -1109 ± 163 | -711 |
| 0.003 | 120 ± 45 | -85 ± 106 | -2892 ± 525 | -879 ± 110 | -934 |
| 0.01 | -18 ± 54 | -212 ± 100 | -2354 ± 385 | -752 ± 68 | -834 |

Bench, eval seeds 1000–1099, base fees. PnL@V is mean ± 95% CI; Δ is paired
vs `naive_tuned`:

| regime | naive_tuned | naive | as | Δ as (t, win rate) | as clamp % |
|---|---|---|---|---|---|
| calm | 310 ± 73 | 415 ± 94 | 648 ± 38 | +337 ± 78 (t +8.6, 84%) | 2.3 |
| trending | 1082 ± 668 | -474 ± 776 | 203 ± 149 | **-879 ± 687 (t −2.5, 35%)** | 5.6 |
| volatile | -743 ± 511 | -1563 ± 496 | -208 ± 153 | +535 ± 476 (t +2.2, 55%) | 63.1 |
| toxic | -1964 ± 448 | -2508 ± 459 | -1860 ± 191 | +104 ± 424 (t +0.5, 44%) | 15.5 |
| heldout_flash | 179 ± 184 | 45 ± 210 | 136 ± 91 | -43 ± 204 (t −0.4, 48%) | 7.6 |

All three strategies meet the obligation in 100% of runs in every regime,
with no kill-switch trips. Against `naive_tuned`, A–S:
- **wins clearly in calm**;
- **wins modestly in volatile**;
- **loses in trending**: naive_tuned rides the drift with a large inventory
  (inventory PnL +657 against −494) at a much higher variance;
- is a **statistical tie in toxic and held-out**.

On risk, A–S has a lower inventory sd everywhere (calm 6.8 vs 8.1, toxic 9.2
vs 20.2, volatile 5.6 vs 20.6) and a smaller max drawdown in every regime.
With the 0.5 bp maker rebate the signs are unchanged except toxic, where A–S
moves to +347 ± 427 (t +1.6) and stays inconclusive. Held-out moves to
+206 ± 205 (t +2.0, borderline).

No further tuning was done after seeing these numbers.

The estimators run on own fills most of the time: the own source drives
89–96% of quoting steps, and the prior about 0–1%. Mean σ̂ is 1.01 in calm
(true σ = 1.0). In volatile the clamp binds on 63% of steps, so A–S there is
mostly "6-tick quotes centred on r".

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
and agent level) with A–S added to the determinism and soak tests.
