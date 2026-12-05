# Strategy decision latency (M10)

Measured with `docker run --cpus=2 yubi-mm:local` (the default `make run`
bench) on an M1 Mac, Docker 29.2, 2026-12-05. `make run` writes the same table
to `out/latency.md` on every run, and per-run figures to `out/latency.csv`.

Reading:
- Every strategy decides in well under a microsecond at the median.
- **The toxicity layer adds about 0.04 µs per step to A–S** (median p50
  0.33 vs 0.29 µs); median p99 is the same (0.58 µs).
- The millisecond maxima are single outliers per run (OS scheduling on 2
  vCPUs shared by two bench threads), not the strategy's cost.
- A session's 5,310 decisions take about 2 ms of strategy time in total,
  against 24.6 s of bench time for 1,500 sessions: the simulator dominates,
  not the agents.


Wall-clock time of each `Agent::on_step` call (`std::time::Instant`, inside the simulator loop), base fee case, 1500 runs on 2 threads. Per-run percentiles, then summarised over runs: pooled percentiles are not recoverable from per-run ones. Not deterministic: machine-dependent.

| strategy | runs | calls | median p50 (µs) | median p99 (µs) | max p99 (µs) | max (µs) |
|---|---|---|---|---|---|---|
| A–S (Avellaneda–Stoikov) (`as`) | 500 | 2655000 | 0.29 | 0.58 | 2.54 | 1551.75 |
| A–S + toxicity + governor (submitted) (`as_tox_gov`) | 500 | 2655000 | 0.33 | 0.58 | 2.50 | 1273.96 |
| Naive MM (tuned baseline) (`naive_tuned`) | 500 | 2655000 | 0.04 | 0.12 | 0.58 | 98.17 |
