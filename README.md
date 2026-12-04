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

`tune-naive` on tuning seeds 0–49, the four tuning regimes, base fees (PnL@V,
mean ± 95% CI):

| half-spread | calm | trending | volatile | toxic | mean over regimes |
|---|---|---|---|---|---|
| 1 | 920 ± 182 **(best)** | -6342 ± 627 | -3578 ± 717 | -3248 ± 624 | -3062 |
| 2 | 377 ± 143 | -2175 ± 1079 | -1590 ± 645 | -1965 ± 585 | -1338 |
| 3 | 177 ± 108 | 1569 ± 745 **(best)** | -715 ± 666 | -1364 ± 511 | -83 |
| 4 | 44 ± 44 | 897 ± 572 | 26 ± 610 | -503 ± 403 | 116 |
| 5 | 37 ± 19 | 1004 ± 426 | 357 ± 587 **(best)** | -236 ± 341 **(best)** | 290 |

Frozen: **one global half-spread, h = 5** (`naive.tuned_half_spread`). Two
caveats: it is at the edge of the grid, and it wins mostly by trading less
(about 3 fills per session in calm against 116 for h = 2). Per-regime
optima would be 1 / 3 / 5 / 5.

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
| **Fully cold `make run` (pull + build + run)** | **≈ 360–375 s** |

On this link the rust pull alone exceeds the 3-minute budget; build+run uses
about 12–19% of it. The rust pull has varied between 330 s and 427 s across
runs, depending on the link.

`cargo test --locked`: 67 tests, about 13 s warm (the dev profile uses
`opt-level = 1`; unoptimised, the 5,000-step sessions made it about 70 s),
plus 15 s to compile from an empty target directory.
