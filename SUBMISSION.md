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
