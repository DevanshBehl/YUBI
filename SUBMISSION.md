## Submission Header

| Field | Details |
|---|---|
| **Problem** | Problem 3 – Adversarial Market-Making Agent |
| **Candidate Name** | Devansh Behl |
| **Institution** | Vellore Institute of Technology, Chennai |
| **Roll Number** | 23BCE1334 |
| **GitHub Repository** | [yubi-challenge-devansh-behl](https://github.com/DevanshBehl/yubi-challenge-devansh-behl) |
| **Target Commit Hash** | baade24ff4866d0af7cf4c7849dba28285c7de3a (code freeze) |

## 1. Problem Definition

A market maker (MM) earns the spread from uninformed flow, loses to informed flow (adverse selection) and carries inventory risk. It must still quote under a MiFID II RTS 8-style obligation (EU market-making rules): two-sided, ≤ 6 ticks wide, comparable size, ≥ 50% of steps.

**Summary.** Submitted agent: A–S + toxicity + governor (`as_tox_gov`). Avellaneda–Stoikov (A–S) controls inventory; a toxicity layer cuts adverse selection, generalising to an unseen flash crash; a governor guarantees the obligation. Pre-declared selection; post-eval changes disclosed (`docs/DISCLOSURES.md`). [Glossary](README.md#glossary).

## 2. Solution Approach with usecase

Each 0.1 s step: observe `MarketView` (never the true value V) → update σ, A, k → A–S reservation price and spread → toxicity layer widens, leans or pulls the threatened side → governor blocks pulls if presence < 60% → risk gate (worst-case inventory cap, kill switch) → post-only orders.

Operator: config → `make run` → report; `replay` any session.

**Trade-off:** pulling cuts adverse selection but costs presence; the governor caps it.

## 3. User Interface Design wherever applicable

`docs/report.html` (self-contained). Pre-declared jump (first ≥ 5σ after warmup, toxic, seed 1000):

![Anatomy of a jump](docs/img/jump.svg)

## 4. System Architecture & Technical Approach

**Formulation** (s mid, q inventory, τ time to flatten, γ risk aversion; r reservation price, δ total spread):
- r = s − qγσ²τ; δ = γσ²τ + (2/γ)·ln(1 + γ/k).
- Fills λ(δ) = A·e^(−kδ), estimated online from public trades, then own fills.
- Toxicity = clipped mean of z-scored features (flow imbalance, order-flow imbalance, own markout, volatility ratio).
- Governor: pulls allowed only while running presence ≥ 60%.
- Profit and loss (PnL) at V = spread + adverse + inventory − fees, exact.

**Structures:**
- BTreeMap price ladder + time-ordered queue per level: price-time priority, O(log L).
- u64 ticks/lots, integer cash: no float drift, exact fees.
- ChaCha8 stream per participant: paired comparisons.

## 5. Invariants, Concurrency & Edge Conditions

**Invariants (tested):** no crossed book; cash and inventory conserved; atomic Replace; exact fees; V hidden from agents; |inventory| ≤ 50 lots even if all open orders fill; presence floor.

**Concurrency:** single-threaded deterministic engine per session; parallel only across sessions (scoped threads, no shared state); byte-identical for any thread count.

**Adversarial tests:** one-sided flow, book sweep, 50σ jump, informed-only and sniper-only flow, zero liquidity, bad configs, replay tampering.

**Evidence:** 132 tests; 24 property tests (6,936 cases per run); mutation testing: 58 planted bugs, 56 caught, 2 uncatchable (equivalent, no-op).

## 6. Empirical Benchmarks & Performance Metrics

**Environment:** 5,000-step sessions; eval seeds 1000–1099, tuning 0–49; taker fee 2 basis points, maker 0; four regimes plus held-out `heldout_flash`; calibrated to written targets with the naive MM only, before A–S existed (`docs/CALIBRATION.md`). Baseline: Naive MM, half-spread 2.5 ticks tuned under the obligation (`naive_tuned`).

**Results:** paired Δ PnL at V in tick·lots (t). Obligation met in 100% of eval runs, every regime.

| regime | vs Naive MM (tuned) | vs A–S (`as`) |
|---|---|---|
| calm | +42 (0.9) | −242 (−11.0) |
| trending | −381 (−1.1) | −111 (−2.0) |
| volatile | +1479 (5.1) | +1215 (8.1) |
| toxic | +1788 (7.3) | +1173 (13.2) |
| held-out | +144 (1.3) | +127 (2.6) |

- Held-out Sharpe at V: 0.97 (A–S 0.71, naive 0.39).
- Shared market (late check): beats Naive MM everywhere (t 5.1–10.1), A–S in volatile (13.7), toxic (13.4), held-out (5.3).
- Decision latency: median 0.33 µs, p99 0.58 µs (2 vCPUs).
- Cold `make run`, fresh GitHub Actions runner: 50 s incl. image downloads (limit 180 s).

**Limitations:** synthetic data; loses to A–S in calm and trending; selection rule amended post-eval; toxicity weight α at grid edge; own PnL falls under competition (toxic −604).

## 7. Trade-Off Analysis & Scalability Limits

**Trade-offs:**
- Integer fixed-point over floats: exact, deterministic, but explicit scaling.
- BTreeMap ladder over a tick-indexed array: O(log L), sparse-friendly; production: O(1) array over a bounded band.

**Bottlenecks at 10×:** simulation, not the agent (5,310 decisions ≈ 2 ms/session): shard across machines; single CSV writer: per-shard columnar output.

**Production low-latency path:** zero-allocation hot path, pinned cores, busy-polling, kernel bypass.

## 8. AI Assistance Audit Log (Mandatory)

**Tools:** Claude Code (Claude Opus 5.5), implementation; Claude chat, design review.

**#3 Replace atomicity:** the AI's property suite accepted "original cancelled, then new order rejected"; a planted mutant passed.
Fix: forbid it; the mutant now fails five tests.

**#10 z-score collapse:** own-markout variance decayed between fills, saturating the score; the kill switch latched at 0% presence.
Fix: per-fill z-scores, clipped at ±3; kill input smoothed over 30 s.

**Other entries** (`AI_LOG.md`): #1, 2, 4–9, 11–13.
