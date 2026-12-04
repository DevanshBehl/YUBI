# yubi-mm: adversarial market-making agent

Work in progress. Build spec: `YUBI_MM_SPEC.md`. Full README after milestone 10.

## Run

```
make run        # docker build (pinned images, --locked) + bench, results in ./out
make test       # cargo test --locked
make run-local  # same bench without Docker
make validate   # load and validate every config
cargo run --release -- tune-naive   # naive half-spread grid search (tuning seeds)
cargo run --release -- calibrate    # environment statistics, docs/CALIBRATION.md
```

`make run` writes `out/results.csv` (one row per run), `out/summary.md`
(mean ± 95% CI per metric, paired comparisons against `naive_tuned`, per fee
case, held-out regime separately) and `out/latency.csv` (decision latency;
wall-clock, so not part of the deterministic output).

### Baseline: `naive_tuned`

`tune-naive` grid-searches h ∈ {1..10} on tuning seeds 0–49, the four tuning
regimes and base fees. The objective is mean PnL@V over those regimes,
**subject to the §7.1 obligation** (met in ≥ 95% of runs in every tuning
regime). Result, after the M5 review:

| h | calm | trending | volatile | toxic | mean | feasible |
|---|---|---|---|---|---|---|
| 1 | 920 ± 182 (met 52%) | -6341 ± 627 (4%) | -3574 ± 717 (0%) | -3249 ± 624 (0%) | -3061 | no |
| 2 | 377 ± 143 (met 86%) | -2174 ± 1079 (84%) | -1588 ± 645 (12%) | -1965 ± 585 (28%) | -1338 | no |
| 3–10 | (met 0% everywhere) | | | | -83 … 647 | no |

**No half-spread meets the obligation in every tuning regime.** That is a
property of naive, not of the measurement:
- **spread:** for h ≥ 3 the rounded own spread is 6 or 7 ticks, over the
  6-tick limit about half the time;
- **refills:** after a fill, the replacement quote arrives `mm_latency`
  (2) steps later;
- **inventory:** naive has no inventory control, so in volatile and toxic it
  sits near the worst-case cap and the gate rejects one side (e.g. 509
  rejects in one toxic run).

Per-regime optima (context only, not used): unconstrained 1 / 3 / 10 / 10;
constrained: none in any regime. `naive_tuned` therefore stays at the
previously frozen h = 5 **pending a decision**, and the summary reports it
(and `naive`) as FAILING.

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
| **Fully cold `make run` (pull + build + run)** | **≈ 360–375 s** |

On this link the rust pull alone exceeds the 3-minute budget; build+run uses
about 12–19% of it. The rust pull has varied between 330 s and 427 s across
runs, depending on the link.

`cargo test --locked`: 75 tests, about 13 s warm (the dev profile uses
`opt-level = 1`; unoptimised, the 5,000-step sessions made it about 70 s),
plus 15 s to compile from an empty target directory. M6: 75 tests in about
15 s, including the invariant soak (5 regimes × 10 seeds, full checks every
step) and `risk_props` (512 model-checked op streams plus 24 adversarial
end-to-end sessions).
