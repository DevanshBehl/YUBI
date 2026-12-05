# AI_LOG

Every time AI-generated code turned out wrong: what it generated, the symptom,
the diagnosis and the fix (spec §11).

## 1. Dockerfile let rustup act on `rust-toolchain.toml` inside the build (M1)

- **Generated:** the builder stage did `COPY ... rust-toolchain.toml` and then
  `cargo build --release --locked` on the pinned `rust:1.98.0-slim-trixie` image.
- **Symptom:** the first cold `make run` took 66 s. The build log showed
  `info: syncing channel updates for 1.98.0` and `info: downloading component clippy`
  before any crate was fetched.
- **Diagnosis:** the image already has 1.98.0, but the toolchain file asks for the
  `clippy` and `rustfmt` components, so rustup downloaded them on every cold build.
  That cost about 15 s that the release binary never uses, out of a 3-minute budget.
- **Fix:** `ENV RUSTUP_TOOLCHAIN=1.98.0` makes cargo use the image's toolchain
  directly. A `RUN` guard compares `rust-toolchain.toml`'s channel with
  `rustc --version` and fails the build on mismatch, so the two pins can't drift.
  Cold `make run` went from 66 s to 34 s. The guard was checked by feeding it a
  1.97.0 channel, and it fails as intended.

## 2. Dockerfile pulled an unpinned BuildKit frontend (M1 review)

- **Generated:** the Dockerfile began with `# syntax=docker/dockerfile:1`.
- **Symptom:** re-timing the cold build for the M1 review (base images removed,
  builder cache pruned), the log showed `resolve image config for
  docker-image://docker.io/docker/dockerfile:1` and a 14 MB image fetch before
  anything else: 25.7 s of a 60 s no-cache `make run`.
- **Diagnosis:** the directive makes BuildKit pull a frontend image by a floating
  tag, so the build depended on an image that was neither pinned nor needed. The
  Dockerfile uses no syntax beyond what Docker's built-in frontend parses. This
  broke the "everything pinned" rule and added a network round-trip to every
  cold build.
- **Fix:** removed the directive. The no-cache `make run` went from 60 s to
  22 s, and the build log no longer mentions `dockerfile:1`.

## 3. Engine property suite did not encode `Replace` atomicity (M2)

- **Generated:** the per-command checker for `Replace` accepted any event list
  that started with `Cancelled { reason: Replaced }` and ended in a valid
  placement disposition, and `Rejected` counts as one.
- **Symptom:** mutation testing. Deleting the engine's STP first-contact check
  in `replace` (so the original is cancelled and the new order is then rejected
  for self-trade) left all four property tests green. Only the hand-written
  `b7_replace_stp_is_checked_before_cancelling` unit test failed.
- **Diagnosis:** "a rejected Replace leaves the original untouched" was only
  checked when the *first* event was `Rejected`. The B7 failure mode is
  different: the original is cancelled and *then* the new order is rejected.
  The property never forbade that sequence.
- **Fix:** after `Cancelled { Replaced }`, the property now requires that the
  new order's disposition is not `Rejected`. The same mutant now fails five
  tests, including `invariants_hold_under_random_streams`. Of the other planted
  mutants, fill-at-taker-price and LIFO queueing were already caught. A third
  (FOK overcounting) survives, but it is equivalent: the dry run stops once
  `fillable >= qty`, so it cannot change the result.

## 4. Ledger charged the maker fee on both legs of a self-fill (M3)

- **Generated:** `apply_fill` picked each leg's fee with
  `if id == maker { maker_fee } else { taker_fee }`, applied once to the buyer
  and once to the seller.
- **Symptom:** found reading the code before the first test run. With
  `maker == taker`, both legs match `id == maker`, so the account is charged the
  maker fee twice and never the taker fee.
- **Diagnosis:** the closure assumed the two parties differ. The engine's STP
  makes self-fills impossible, but the ledger is a public API and the assumption
  was silent.
- **Fix:** `apply_fill` asserts `maker != taker` ("no self-fills (engine STP)"),
  and a `should_panic` test covers it. The same pass found that
  `check_invariants` (a full fill-log reconciliation, O(fills × accounts)) would
  make a session quadratic if run every step, so an O(accounts)
  `check_conservation` was split out for per-step use.

## 5. Calibration sanity test was vacuous (M4)

- **Generated:** `only_informed_flow_naive_loses_on_average` removed the noise
  traders from `calm` and asserted mean naive PnL@V < 0 over 20 seeds. Its
  guard against a vacuous pass was `fills > 0` (mean fills per run).
- **Symptom:** the first run failed with mean PnL exactly `0.0 ± 0.0` and 0.1
  fills per run. The message read as "informed-only flow is profitable".
- **Diagnosis:** the MM had not traded at all. Without noise flow the market
  prints about 17 public trades per session, so the agreed warmup rule (300
  steps **and** 30 public trades) never cleared, and the MM quoted in only 2 of
  20 runs. The guard was too weak to say so: 0.1 > 0. The failure looked like
  miscalibration, but it was an interaction between the warmup rule and a thin
  market.
- **Fix:** both sanity tests now require that the MM quoted in every run and
  averaged at least one fill. The informed-only test switches off only the
  warmup's trade-count condition, with a comment. The simulator's parameters
  were not changed. Result: −33.3 ± 22.4 per run (t = −1.48), 1.9 fills per
  run. The warmup interaction is reported for a decision.

## 6. Risk gate let messages through its own limits (M6)

- **Generated:** the full §7 gate in `src/risk.rs`, with unit tests that
  passed.
- **Symptom:** the first runs of the model-based property test
  `gate_keeps_every_risk_invariant` (`tests/risk_props.rs`) shrank to three
  real gate bugs, one after another:
  1. a `Replace` naming an **unknown** order returned `Ok` *before* the
     message-rate check, so an agent could send unlimited messages per step;
  2. after the kill switch tripped, reducing IOCs **skipped the rate limit**,
     because the rate check was guarded by `killed.is_none()`;
  3. after a kill, a reducing IOC with **qty 0** was accepted: the kill branch
     returned `Ok` before the quantity check.
- **Diagnosis:** all three are early-`return Ok` paths that skipped checks
  written further down. The unit tests only covered one check at a time.
- **Fix:** the rate check now comes first for every Place/Replace. The kill
  branch only ever *rejects*, and a reducing IOC falls through every other
  check. Each case now has a unit-test regression. Two other shrunk failures
  were mistakes in my test model, not the gate: it treated an unknown-id
  Replace as risk-adding, and it required a no-op Replace in flatten mode to
  strictly reduce. Mutation check afterwards: 8 of 8 planted gate bugs and
  the "no cancel-all on trip" simulator bug are caught.

## 7. Strategy property suite missed the A–S horizon (M7)

- **What happened:** the first `tests/strategy_props.rs` passed, and then I
  planted 7 mutants. Six were caught: skew sign, σ dropped from δ, rounding
  instead of floor, no pull-in after a touch shift, an off-centre clamp, and
  the clamp flag ignored. **`τ` measured to the session end instead of to the
  flatten-window start survived.** The formula properties take `τ` as an
  input, so nothing checked how the agent computes it.
- **Fix:** `horizon_ends_at_the_flatten_window`. With q = 20 and a large γ,
  quotes one step before flatten must centre on the mid, and quotes 1,000
  steps earlier must skew well below it. The surviving mutant now fails.


## 8. A–S spread lost precision at small γ (M7 review)

- **What I generated:** `δ = γσ²τ + (2/γ)·ln(1 + γ/k)` written as
  `(2.0 / gamma) * (1.0 + gamma / k).ln()`.
- **Symptom:** the new `gamma0_is_the_small_gamma_limit` property (γ = 1e-12
  must match the γ → 0 limit 2/k) failed. It gave δ = 4.0923 against 4.0921
  at k = 0.49: forming `1 + x` throws away most of `x`'s digits before the
  log.
- **Impact on shipped results:** negligible. At γ = 1e-4 the error is about
  1e-12 relative.
- **Fix:** `(gamma / k).ln_1p()`. The property now holds, and `as_gamma0` is
  implemented as the exact limit.

## 9. A mutation-testing harness that tested nothing (M8)

- **What I generated:** a zsh loop that plants a mutant, runs `cargo test
  $tests` and greps for `panicked`.
- **Symptom:** all 9 mutants "survived", including ones that a direct run
  showed were caught.
- **Diagnosis:** zsh does not word-split an unquoted `$tests`, so cargo got
  `--lib traders` as one argument and exited with a usage error. No test ran,
  nothing panicked, and the harness reported every mutant as surviving.
- **Fix:** `${=tests}`. The harness now also counts `test result` lines, so
  "ran nothing" can no longer pass as "survived". With the fix, 10/10 M8
  mutants were caught, after one test was strengthened (the sniper fee
  statistic: gross − net must equal the taker fee).
- **Lesson:** a check that cannot fail is not a check, and that includes
  checks on tests.

## 10. Toxicity score saturated and latched the kill switch (M9)

- **What I generated:** every toxicity feature z-scored per step with an
  online EWMA mean and variance, and `Agent::toxicity()` returning the
  per-step score.
- **Symptom:** in the first smoke run (toxic, seed 3), `as_tox` showed a
  score of 1.0, a toxicity kill switch trip at step 660, 1 fill and 0%
  presence. The same happened in volatile.
- **Diagnosis**, from a per-25-step feature trace:
  1. The own-markout level only changes when a fill matures. Per step, its
     z-score variance decayed toward 0 between fills, so the next markout
     gave an enormous z (unclipped). Pulling stopped fills and kept the
     level frozen, so it fed on itself.
  2. Even after clipping, the equal-weight score legitimately saturates in
     ordinary 5-second flow bursts. The M6 kill trigger (> 0.95 for 50
     steps) is too fast for a fast quoting signal.
- **Fix** (before any tuning run, recorded in spec §5.5):
  - the markout is z-scored per matured fill;
  - every z is clipped at ±3;
  - the kill switch reads a 30 s EWMA of the score.

  The `[risk]` threshold and step count are unchanged. New unit tests pin
  the threat direction and the markout sign, and 8/8 planted mutants of the
  layer are caught.

## 11. My governor unit test had wrong arithmetic; a mutant survived (M9 v2)

- **What I generated:** an assertion that 10 present out of 16 steps
  (counting in-flight latency) falls under the 0.6 floor. It doesn't:
  10/16 = 0.625. The code was right and the test was wrong, so I corrected
  the test, not the governor.
- **Mutation check:** the mutant "agent ignores the governor" survived. No
  test session ever pushed the frozen-config agent into the governor's
  range, because the gate rarely opens.
- **Fix:** I added a stress test (gate forced open, pull threshold 0). In it,
  v1 drops below 50% presence while v2 holds the floor. The mutant is now
  caught.
- **One of my six mutants was a no-op** (`let _ = 0;`), so it counted for
  nothing. Feature causality is still covered by the v1 mutant "markout uses
  fill-time mid", which is caught.

## 12. My replay tests checked the wrong things twice (M10)

- **Tamper test.** I tampered with an order's quantity and expected replay
  to report a divergence. It reported identical events.
  - **Diagnosis:** the line I picked was a post-only order rejected for
    crossing, and a `Rejected` event carries no quantity. So the event
    stream really was identical, and replay was right. The test's premise
    was wrong.
  - **Fix:** tamper with the account instead. Every Place ends in a
    disposition that echoes it. The limitation (replay checks events, not
    commands) is now written down in spec §9.
- **Golden stream.** The first hand-written stream I generated did not
  reach the paths it was meant to cover. I had computed the order ids
  wrongly, so ReduceQty, Replace and Cancel only produced `UnknownOrder`.
  - **Mutation check:** after I fixed that, the mutant "close cancels bids
    before asks" still survived, because an IOC sweep had removed every
    resting bid before the close.
  - **Fix:** rewrite the stream so every event type and every reason
    appears, add resting bids before the close, and review every line
    against §3. The close-order, fill-price and sequencing mutants are all
    caught.

## 13. My governor property test had a false non-vacuity guard (final round)

- **What happened.** A full test run in the final round failed
  `governor_keeps_presence_above_the_floor` on `assert!(pulls > 0)`. That
  assertion was added in M9 v2 to show the property was not vacuous. The
  governor's guarantee (presence ≥ floor) held in the failing case.
- **Diagnosis.** Proptest drew min_presence ≈ 0.80 and margin ≈ 0.20, a
  floor of ≈ 0.999. The governor allows the first pull only once
  present/(measured + latency) ≥ floor, which needs about
  floor·latency/(1 − floor) ≈ 2,000 present steps, longer than the
  generated run. So the governor was right not to pull. My guard assumed
  any floor below 1 leaves room for a pull, and the input range made that
  false for a small corner of cases. Earlier runs never drew it.
- **Fix.** The non-vacuity check now applies only for floor ≤ 0.9 (first
  pull possible within ≤ 45 steps). The failing case is kept in
  `tests/toxicity_props.proptest-regressions`. No change to the governor.
