Submission Header: Problem 3 – Adversarial Market-Making Agent
Candidate Name: Devansh Behl
Institution & Roll Identifier: Vellore Institute of Technology, Chennai | [ROLL NUMBER]
GitHub Repository Link: https://github.com/DevanshBehl/yubi-challenge-devansh-behl
Target Commit Hash: [TARGET COMMIT HASH]

## 1. Problem Definition

**Summary.** Avellaneda–Stoikov (A–S) controls inventory risk. A toxicity layer cuts adverse selection in toxic flow and carries over to the unseen flash crash. A compliance governor guarantees RTS 8-style quoting by construction. Every selection used pre-declared rules on tuning seeds; post-eval changes are disclosed (`docs/DISCLOSURES.md`).

- **Task:** quote both sides of a limit-order book against informed traders, snipers and momentum traders, profitably.
- **Constraint:** two-sided, ≤ 6 ticks wide, comparable size, on ≥ 50% of steps.
- **Score:** PnL marked at the hidden fundamental V (PnL@V).

## 2. Solution Approach with usecase

1. `make run` runs 1,500 seeded sessions (5 regimes × 3 strategies × 100 seeds).
2. It writes `out/summary.md`, `out/results.csv`, `out/report.html`.
3. `run --record` / `replay` reproduce any session event by event.

**Trade-offs:**
- Synthetic V over realism: PnL is measured exactly.
- Paired seeds: tight confidence intervals.
- Pulling costs presence; the governor caps it.

## 3. User Interface Design wherever applicable

TOML config → one command → summary table and `report.html` (inline SVG, no scripts). The jump below is chosen by a pre-declared rule: first ≥ 5σ jump after warmup, toxic, seed 1000.

![Anatomy of a jump](docs/img/jump.svg)

## 4. System Architecture & Technical Approach

- **Simulator:** price-time FIFO on integer ticks; a ChaCha8 stream per participant; fixed latency; risk gate and kill switch.
- **Agent:** A–S reservation price and spread, with online σ, A and k.
  - **Toxicity layer:** clipped z-scores of order-flow imbalance, flow and own markout widen or pull the threatened side.
  - **Governor:** allows a pull only while present / (measured + in-flight) ≥ 0.6.
- **Hot path:** allocation-light Rust; the agent's only boundary is the `Agent` trait.

## 5. Invariants, Concurrency & Edge Conditions

**Invariants (tested):** no crossed book; cash and inventory conserved; atomic Replace; exact integer fees; V invisible to the agent; bit-identical results across thread counts; the governor's presence floor (property test).

**Adversarial tests:** stale-quote sniper, momentum ignition, held-out flash crash, self-trade prevention, risk-gate bypass, replay tampering, golden event stream.

## 6. Empirical Benchmarks & Performance Metrics

**Environment:** 5,000-step sessions (dt 0.1 s); eval seeds 1000–1099, tuning 0–49; maker 0, taker 2 bp; regimes calm, trending, volatile, toxic, held-out `heldout_flash`.

**Results:** paired ΔPnL@V of `as_tox_gov` (t-statistic).

| regime | vs naive_tuned | vs as | obligation met |
|---|---|---|---|
| calm | +42 (0.9) | −242 (−11.0) | 100% |
| trending | −381 (−1.1) | −111 (−2.0) | 100% |
| volatile | +1479 (5.1) | +1215 (8.1) | 100% |
| toxic | +1788 (7.3) | +1173 (13.2) | 100% |
| held-out | +144 (1.3) | +127 (2.6) | 100% |

**Performance:**
- Decision latency: median 0.33 µs, p99 0.58 µs (2 vCPUs).
- CI, fresh ubuntu-latest runner: cold `make run` takes 49 s including image pulls (gate: 180 s); the tests take 2 min 17 s.

**Limitations:**
- Synthetic data only.
- Loses to A–S in calm and trending.
- The selection rule was amended after the eval results; it is disclosed.
- The toxicity weight α sits at the edge of its grid.
- The agent was designed as the only market maker. In a late check against two competitors, compliance held (100%) but PnL fell in 4 of 5 regimes (toxic −604, t −10.4).

## 7. Trade-Off Analysis & Scalability Limits

**Trade-offs:** per-step simulation over event time (deterministic, coarser); fixed weights over a learned model (logistic regression lost under the rule).

**Bottlenecks at 10× scale:**
- The simulator, not the agent: 5,310 decisions take about 2 ms of a session's wall time. Fix: shard sessions across machines; results are bit-identical per seed.
- A 10× `results.csv` on one writer. Fix: columnar per-shard output.

**Production path:** zero-allocation hot path, pinned cores, busy-polled market data, kernel-bypass networking, post-only cancel/replace.

## 8. AI Assistance Audit Log (Mandatory)

**Tools:** Claude Code (Claude Opus 5.5) for implementation; Claude (chat) for design review.

**#3, Replace atomicity.**
- **Flaw:** the AI's property suite accepted "original order cancelled, new order rejected".
- **Found by:** a planted mutant (STP check removed) passed all four property tests.
- **Fix:** after the cancel, the new order must not be rejected. The mutant now fails five tests.

**#10, z-score collapse.**
- **Flaw:** the per-step z-score variance of the own markout decayed to zero between fills, so the score saturated. Pulling stopped fills and froze the score: the kill switch latched with 0% presence.
- **Fix:** z-score per fill, clip at ±3, and feed the kill switch a 30 s EWMA. Applied before tuning.

**Other entries** (`AI_LOG.md`): #1, 2, 4–9, 11–13.
