# SUBMISSION (draft)

The full write-up comes after milestone 10 (spec §12). This file collects
disclosures as they arise, so none is lost.

## Tuning disclosures

- **Tuning data:** every strategy parameter was chosen on tuning seeds 0–49
  and the four tuning regimes only. Eval seeds (1000–1099) and the held-out
  regime were never used to choose anything.
- **Objective:** both tuners are lexicographic. First maximise the number of
  tuning regimes where the §7.1 obligation is met in ≥ 95% of runs, then
  maximise mean PnL@V over the tuning regimes. Each tuner picks one global
  value, never a per-regime one.
- **`naive_tuned`:** h = 2.5, from the grid {1.0, 1.5, …, 5.0}.
- **A–S γ grid extended after a boundary hit.** The M7 grid {1e-4, 3e-4,
  1e-3, 3e-3, 1e-2} put the optimum at its lower edge (1e-4).
  - At the M7 review a rule was declared: extend the grid downward by
    decades on tuning seeds while the optimum is at the lower edge.
  - Applied once, it added 1e-5, which scored worse (−954 against −376 mean
    PnL@V). 1e-4 stood as an interior optimum.
  - The extension used tuning seeds only and was decided before any eval
    result for the extended grid was seen. It is automated in `tune-as`.
- **Re-tuning after the M8 environment change.** Both tuners were re-run
  with the same rule and seeds after the M8 changes (snipers, momentum
  traders, toxic θ). naive's h stayed at 2.5. A–S's γ moved from 1e-4 to
  **3e-4**. The difference is small relative to the CIs, but the pre-declared
  rule decides. No further tuning was done after the eval bench.
- **Environment calibration** (docs/CALIBRATION.md) ran naive only, on
  tuning seeds, against targets written before tuning. One M4 target (toxic
  informed share ≥ 20%) broke when snipers were added. It was restored by
  changing an environment parameter (θ 3.0 → 2.5), not by redefining the
  target.

## Toxicity layer (M9) disclosures

- **Design fixed before tuning.** The layer design, its equal weights and the
  27-point tuning grid were written into spec §5.5 before any tuning run.
  Three changes followed smoke runs on 3 sessions and came before the first
  tuning run; none is a tuned value:
  - per-fill z-scoring of the own-markout feature;
  - clipping every z at ±3;
  - the kill switch reading a 30 s EWMA of the score instead of the per-step
    score.
- **Tuning:** only α, κ and pull_threshold, on tuning seeds and the
  pre-declared grid. The result is α = 2, κ = 0.5, pull = 0.8.
  - **α is at its grid edge.** No extension rule was declared for this grid,
    so it was not extended.
  - The chosen point meets the obligation in the tuning regimes with
    96–100% of runs: a thin margin.
- **On eval seeds, `as_tox` FAILS the obligation in volatile** (93% of runs
  met, under the 95% bar), so it is reported FAILING there even though its
  PnL is the best in that regime. It was not re-tuned.
- **`as_tox_logreg` reuses `as_tox`'s α, κ and pull_threshold**, with a
  fixed learning rate and L2. Its score is a probability (mean ≈ 0.5), not a
  clamped z-mean. So α = 2 widens it by ≈ 1 tick on most steps, and
  pull_threshold = 0.8 almost never fires (0–1.7% of steps). Part of its
  edge over `as` is likely that near-constant widening rather than
  prediction. This was not separated out (it would need an "A–S + constant
  widening" control).

## Final agent selection rule (declared before any v2 run, M9 review)

- **Candidates:** every implemented MM strategy, namely `naive_tuned`,
  `naive`, `as`, `as_gamma0`, `as_widen`, `as_tox`, `as_tox_logreg`,
  `as_tox_v2` and `as_tox_logreg_v2`.
- **Data:** tuning seeds 0–49, the four tuning regimes (held-out excluded),
  base fees.
- **Rule:**
  1. Keep only strategies that meet the §7.1 obligation (≥ 95% of runs) in
     **all** four tuning regimes.
  2. Among them, pick the highest **mean over the four regimes of the paired
     ΔPnL@V against `naive_tuned`** (same seed). `naive_tuned` itself scores
     0.
- **Outcome:** that strategy becomes the submitted default agent
  (`bench.default_agent`, the `run` default) and goes into `make run`. Its
  eval and held-out numbers are reported as they come out, with no further
  changes. `yubi-mm select` implements the rule.
- **Result:** `yubi-mm select` (tuning seeds, 18.7 s) chose **`as_tox`
  (v1)**:
  - mean paired ΔPnL@V vs `naive_tuned` +752; runner-up `as_tox_logreg`
    +510;
  - met the obligation in all tuning regimes, but at only 96% of runs in
    volatile and toxic.
- **Eval, as it came out:** it **fails the obligation in volatile (93% of
  runs met)**. Held-out meets it at 97%. PnL vs `naive_tuned`: calm +15,
  trending −455, volatile +1919, toxic +1798, held-out +154.
- **Not changed after seeing this.** The rule ranks by PnL once the tuning
  obligation is met and has no safety margin, so it chose the agent with the
  thinnest compliance margin.
