Submission Header: Problem 3 – Adversarial Market-Making Agent
Candidate Name: Devansh Behl
Institution & Roll Identifier: Vellore Institute of Technology, Chennai | [ROLL NUMBER]
GitHub Repository Link: https://github.com/DevanshBehl/yubi-challenge-devansh-behl
Target Commit Hash: [TARGET COMMIT HASH]

## 1. Problem Definition

**Summary.** The submitted market maker (MM) is A–S + toxicity + governor (`as_tox_gov`). Avellaneda–Stoikov (A–S) quoting controls inventory risk. A toxicity layer cuts adverse selection in toxic flow and generalises to the unseen flash crash. A governor guarantees MiFID II RTS 8-style (EU market-making rules) compliance by construction. Every selection used pre-declared rules on tuning seeds; post-eval changes are disclosed (`docs/DISCLOSURES.md`). Terms are defined in the [README glossary](README.md#glossary).

- **Task:** quote a limit-order book profitably against informed traders, snipers and momentum traders: two-sided, ≤ 6 ticks wide, comparable size, ≥ 50% of steps.
- **Score:** profit and loss (PnL) marked at the hidden true value V ("PnL at V").

## 2. Solution Approach with usecase

1. `make run` runs 1,500 seeded sessions (5 regimes × 3 strategies × 100 seeds) and writes summary tables, a CSV and `report.html`.
2. `run --record` / `replay` reproduce any session event by event.

**Trade-offs:** synthetic V over realism (exact PnL); paired seeds (tight confidence intervals); pulling costs presence, so the governor caps it.

## 3. User Interface Design wherever applicable

TOML config → one command → summary table and `report.html` (inline charts, no scripts; see `docs/report.html`). The jump below is chosen by a pre-declared rule: first ≥ 5σ jump after warmup, toxic, seed 1000.

![Anatomy of a jump](docs/img/jump.svg)

## 4. System Architecture & Technical Approach

- **Simulator:** price-time priority on integer ticks; seeded random stream per participant; fixed latency; risk gate, kill switch.
- **Agent:** A–S reservation price and spread, with online σ, A and k.
  - **Toxicity layer:** clipped z-scores of order-flow imbalance, flow and own markout widen or pull the threatened side.
  - **Governor:** pulls only while present / (measured + in-flight) ≥ 0.6.
- **Hot path:** allocation-light Rust behind the `Agent` trait.

## 5. Invariants, Concurrency & Edge Conditions

**Invariants (tested):** no crossed book; cash and inventory conserved; atomic Replace; exact integer fees; V invisible to agents; bit-identical across thread counts; governor presence floor.

**Adversarial tests:** sniper, momentum ignition, flash crash, self-trade prevention (STP), risk-gate bypass, replay tampering.

## 6. Empirical Benchmarks & Performance Metrics

**Environment:** 5,000-step sessions (0.1 s steps); eval seeds 1000–1099, tuning 0–49; maker fee 0, taker 2 basis points; four tuning regimes plus held-out `heldout_flash`.

**Results:** paired Δ PnL at V (t-statistic) against Naive MM (tuned baseline) (`naive_tuned`) and A–S (`as`).

| regime | vs Naive MM (tuned) | vs A–S | obligation met |
|---|---|---|---|
| calm | +42 (0.9) | −242 (−11.0) | 100% |
| trending | −381 (−1.1) | −111 (−2.0) | 100% |
| volatile | +1479 (5.1) | +1215 (8.1) | 100% |
| toxic | +1788 (7.3) | +1173 (13.2) | 100% |
| held-out | +144 (1.3) | +127 (2.6) | 100% |

**Performance:**
- Decision latency: median 0.33 µs, 99th percentile 0.58 µs (2 virtual CPUs).
- Continuous integration (fresh ubuntu-latest runner): cold `make run` 49 s including image pulls (gate 180 s); tests 2 min 17 s.

**Limitations:**
- Synthetic data only.
- Loses to A–S in calm and trending.
- Selection rule amended after eval (disclosed).
- Toxicity weight α at its grid edge.
- Designed as the only MM. In a late shared-market check, compliance held and it still beat Naive MM everywhere and A–S in volatile, toxic and held-out (toxic +1359, t 13.4), but its own PnL fell in 4 of 5 regimes (toxic −604, t −10.4).

## 7. Trade-Off Analysis & Scalability Limits

**Trade-offs:** per-step simulation over event time (deterministic, coarser); fixed weights over logistic regression (which lost under the rule).

**Bottlenecks at 10× scale:**
- The simulator, not the agent: 5,310 decisions take ≈ 2 ms per session. Fix: shard sessions across machines; results are bit-identical per seed.
- One `results.csv` writer. Fix: per-shard columnar output.

**Production low-latency path:** zero-allocation hot path, pinned cores, busy-polling, kernel bypass.

## 8. AI Assistance Audit Log (Mandatory)

**Tools:** Claude Code (Claude Opus 5.5) for implementation; Claude (chat) for design review.

**#3, Replace atomicity.**
- **Flaw:** the AI's property suite accepted "original cancelled, new order rejected"; a planted mutant (STP check removed) passed all four property tests.
- **Fix:** after the cancel, the new order must not be rejected; the mutant now fails five tests.

**#10, z-score collapse.**
- **Flaw:** the own-markout z-score variance decayed to zero between fills, so the score saturated; pulling stopped fills and froze it, latching the kill switch at 0% presence.
- **Fix:** z-score per fill, clip at ±3, and feed the kill switch a 30 s exponentially weighted average. Applied before tuning.

**Other entries** (`AI_LOG.md`): #1, 2, 4–9, 11–13.
