# Environment calibration

The simulated market is the yardstick every strategy gets measured against. If
it is too easy (fat spreads, no adverse selection) any quoter looks good. If it
is too hard (no uninformed flow, perfect liquidity providers) nothing can make
money and comparisons are noise. This document fixes the targets **before**
tuning, explains why each one exists, and records what was achieved.

**Rules of the exercise**

- Only *environment* parameters are tuned: liquidity providers, flow rates and
  sizes, volatility, jumps, and session length. No strategy parameter is
  touched here (the naive half-spread used for measurement is fixed at `h = 1`).
- Only `naive` is ever run. No other strategy is looked at while calibrating, so
  the environment cannot be fitted to make one strategy win.
- Only **tuning seeds 0–49** are used. Eval seeds (1000+) are never looked at
  during calibration.
- `cargo run --release -- calibrate` reproduces every number below.

## Measurement

All statistics are measured over the MM's active window: from the end of
warmup to close, with naive quoting at `h = 1`. That is the market the MM
actually faces, including its own effect on the book. Per run, then averaged
over seeds 0–49:

| Statistic | Definition |
|---|---|
| touch spread | `best_ask − best_bid` (ticks), per step with both sides; the per-run **median** |
| one-sided | % of steps with a missing side |
| \|mid − V\| | mean over steps with both sides (ticks) |
| naive share | naive's traded lots / all traded lots |
| naive fills | MM fills per session |
| informed share | informed traders' taker lots / all taker lots |
| stale | % of steps where a quote sits on the wrong side of `V` by more than `θ + fee` (`best_ask < V − θ − fee` or `best_bid > V + θ + fee`): an informed trader's opportunity |
| naive PnL@V | mean ± standard error and t-statistic over seeds |

## Targets and rationale

### All regimes

- **The MM quotes in every run.** Warmup ends by `sim.warmup_max_steps`
  (600) at the latest, so a thin market cannot keep the MM out (M4 finding).
- **LPs do not perfectly track V.** Each LP sees `V` plus independent noise
  (`v_noise`), has order latency `≥ sim.mm_latency` (validated), and never
  moves a resting order: it only cancels at random (`p_cancel`) and places
  new orders. Resting LP quotes therefore go stale when `V` moves. Without
  this, LPs are a perfect shield: they absorb every mispricing before the MM
  can, and the MM's own adverse selection is understated.
- **Bench budget.** The `make run` bench takes ≤ 60 s locally (image pull
  excluded) with 100 eval seeds per regime. The open session is as long as
  that budget allows, since a longer session means more fills per run and
  tighter confidence intervals.

### calm: the baseline market

| Target | Why |
|---|---|
| median touch spread 1–3 ticks | A liquid instrument. Wider and every quoter earns a free spread; zero (locked) is impossible with post-only LPs. |
| mean \|mid − V\| 1–3 ticks | The book should be informative but not perfect: if mid ≈ V, informed flow has no edge; if far off, mid is useless as a mark. |
| naive (h = 1) share of public volume 15–40% | One MM among several LPs should be a significant but not dominant liquidity source. Below 15%, its PnL is noise; above 40%, it *is* the market and the book's shape is an artefact of its quotes. |
| naive fills ≥ 150 / session | Enough fills for markouts and fill-intensity estimates (`min_fills = 30`) to mean something within one session. |
| naive PnL@V clearly positive with no informed traders (t > 3 over seeds 0–49) | Uninformed flow pays the spread. If an MM cannot make money here, the simulator is broken. |

### toxic: adverse selection that matters

| Target | Why |
|---|---|
| informed ≥ 20% of taker volume | Toxicity has to be a large share of the flow, not a rounding error. |
| stale quotes regularly (gaps > θ + fee) | Informed traders are fee-aware (M3 review): they trade only when the gap beats θ plus the taker fee (5 ticks at the defaults). Jumps and volatility have to open such gaps often, otherwise "toxic" informed traders hardly trade (the M4 symptom: naive made +114 per run in toxic). |
| naive PnL@V clearly negative (and t < −3 with informed flow only, seeds 0–49) | A strategy that ignores toxicity must lose here. That is the gap `as_tox` has to close. |

### trending, volatile, heldout_flash

No numeric targets beyond the global ones. They keep their character (drift;
high σ and jumps; a seeded flash crash) and inherit the calibrated LP and flow
settings. Their achieved numbers are reported so drift between regimes is
visible.

### Momentum traders and snipers (M8; targets written before tuning)

Population (a design choice, not tuned): **one sniper in every regime**, since
fast stale-quote pickers exist in any electronic market and act only on jumps;
**one momentum trader in trending, volatile and heldout_flash**, the regimes
where there is a move to chase (none in calm or toxic, so those keep their
calibrated character). Tuned on tuning seeds 0–49 with naive h = 1 only:
`traders.momentum.threshold` and `traders.sniper.jump_threshold`; sizes,
latencies, cooldown and `min_edge` stay at the spec defaults unless a target
cannot be met.

| Target | Why |
|---|---|
| momentum: 3–15% of taker volume in trending | Trend-chasing flow should be visible but not replace noise flow. |
| momentum: trades in every momentum regime (share > 0) | Otherwise the trader is a no-op. |
| sniper: mean **net** edge at V (after its taker fee) > 0 per lot in every regime where it trades | It is fee-aware and adversarial: it must make money on what it takes. A negative edge means it is a noise trader. |
| sniper: 1–10% of taker volume in volatile and toxic; ≤ 2% in calm | It feeds on jumps, so it should be busy where jumps are and almost idle where they are rare. |
| sniper: takes MM quotes in toxic (mean MM lots sniped > 0) | The point is that the MM's 2-step latency vs the sniper's 1 step exposes it. |

The column definitions extend the Measurement table: momentum and sniper
share = their taker lots / all taker lots; sniper edge = mean over its fills of
`(V − price)` for buys, `(price − V)` for sells, at the fill's step, before /
after its taker fee; MM sniped = sniper lots whose maker was the MM.

## Sanity tests (`tests/sanity.rs`)

Over tuning seeds 0–49 with the shipped configs, and the MM quoting in every run:

- calm with `informed.count = 0`: naive PnL@V, t > 3;
- toxic with `noise.count = 0`: naive PnL@V, t < −3.

If a target cannot be met, the tests are not loosened: the failure is reported.

## Results

### What was changed (environment only)

| Parameter | Before | After | Regimes | Why |
|---|---|---|---|---|
| `sim.close_step` (Open length) | 3,000 steps (300 s) | 5,000 steps (500 s) | all | more fills per run; the bench still fits the budget (below) |
| `sim.warmup_max_steps` | none | 600 | all | warmup timeout: the MM always gets to quote |
| `liquidity_provider.latency` | 1 | 2 (= `mm_latency`, validated ≥) | all | LPs are no faster than the MM |
| `liquidity_provider.v_noise` | 0 (perfect V) | 2.0 ticks | all | LPs see V with noise; their quotes misprice and go stale |
| `noise.rate` | 0.5 /s per trader | 1.0 /s | all | naive's share and fills were below target |
| `fundamental.jump_rate` | 0.02 /s | 0.1 /s | toxic | gaps > θ + fee (5 ticks) must occur regularly |
| `fundamental.jump_sigma` | 5 ticks | 10 ticks | toxic | same |
| `informed.size` | 3 lots | 5 lots | toxic | informed ≥ 20% of taker volume |
| `jump_cluster.window_start_frac` | 0.2 | 0.25 | heldout_flash | validation: the crash must start after the latest possible warmup end (now 600 steps) |

Everything was chosen from two sweeps on seeds 0–49 with naive at `h = 1`:

1. calm: LP count {6, 10} × `offset_mean` {3, 5} × `v_noise` {1, 2} × noise rate {0.5, 1} × σ {0.5, 1};
2. toxic: jump rate {0.02, 0.05, 0.1} × jump σ {5, 10, 15} × σ {1.5, 2} × informed count, size and noise mix.

The smallest change that met every target was taken. Many calm settings gave
t > 20, but a market where the naive quoter is a money machine is too easy a
yardstick, so the pick sits nearer the bottom of the target ranges.

### Target vs achieved (naive at h = 1, seeds 0–49)

PnL is mean ± standard error over seeds (t in brackets). Reproduce with
`cargo run --release -- calibrate`.

| regime | spread med | one-sided % | \|mid−V\| | naive share % | naive fills | informed taker % | stale % | naive PnL@V (t) | timeouts |
|---|---|---|---|---|---|---|---|---|---|
| calm | 1.20 | 0.0 | 1.57 | 21.0 | 563 | 0.7 | 1.2 | 920 ± 91 (+10.2) | 0 |
| calm, no informed | 1.28 | 0.0 | 1.62 | 21.3 | 568 | 0.0 | 1.7 | 863 ± 83 (+10.5) | 0 |
| trending | 1.96 | 0.0 | 2.51 | 24.1 | 664 | 2.3 | 4.7 | -6342 ± 312 (-20.3) | 0 |
| volatile | 2.00 | 0.8 | 6.18 | 41.0 | 1231 | 13.1 | 35.6 | -3578 ± 357 (-10.0) | 0 |
| toxic | 2.00 | 0.0 | 2.64 | 26.0 | 788 | 22.5 | 4.9 | -3248 ± 310 (-10.5) | 0 |
| toxic, informed only | 1.00 | 0.0 | 2.96 | 27.2 | 146 | 100.0 | 5.8 | -5288 ± 300 (-17.6) | 1 |
| heldout_flash | 1.92 | 0.1 | 2.24 | 24.1 | 680 | 5.5 | 3.9 | -35 ± 153 (-0.2) | 0 |

| Target | Regime | Achieved | Met |
|---|---|---|---|
| median touch spread 1–3 ticks | calm | 1.20 | yes |
| mean \|mid − V\| 1–3 ticks | calm | 1.57 | yes |
| naive share of volume 15–40% | calm | 21.0% | yes |
| naive fills ≥ 150 / session | calm | 563 | yes |
| naive PnL@V t > 3, no informed | calm | +10.5 (h = 1); +4.5 at the shipped h = 2 (sanity test) | yes |
| informed ≥ 20% of taker volume | toxic | 22.5% | yes |
| stale quotes (gap > θ + fee) regularly | toxic | 4.9% of steps (a 10-tick-sd jump every ~10 s) | yes |
| naive PnL@V clearly negative | toxic | −3248 (t −10.5) | yes |
| naive PnL@V t < −3, informed only | toxic | −17.6 (h = 1); −11.7 at the shipped h = 2 (sanity test) | yes |
| MM quotes in every run | all | 350/350; 1 warmup timeout (toxic, informed only) | yes |
| LP latency ≥ MM latency | all | 2 = 2, validated at load | yes |

### M7 review: trending's drift sign is drawn per seed

`trending` had `μ = +0.5` ticks/s on every seed, so every trending run was an
up-trend. It now sets `random_drift_sign = true`, and each seed draws `±|μ|`
50/50 from its fundamental stream (drawn first, and only when the flag is on,
so no other regime's stream changes). On eval seeds 1000–1099: 41 up, 59
down. **Why:** a market-neutral evaluation must not depend on the drift's
sign. With a fixed sign, a strategy with a systematic long (or short) bias
would be rewarded for its bias and not for market making, and the bench could
not tell the two apart.

Before vs after on eval seeds (base fees, PnL@V mean ± 95% CI; everything else
equal, γ = 1e-4 then):

| | fixed +μ | ±μ per seed | ±μ: up-drift seeds / down-drift seeds |
|---|---|---|---|
| naive_tuned | 1082 ± 668 | 1029 ± 718 | +664 / +1282 |
| as | 203 ± 149 | 280 ± 152 | +250 / +301 |

The sign was not what drove naive_tuned's trending result: it makes money in
both directions.

### M8 recalibration: momentum traders and snipers

Measured with naive at `h = 1` on seeds 0–49, after the M8 changes (`cargo run
--release -- calibrate`):

| regime | spread med | one-sided % | \|mid−V\| | naive share % | naive fills | informed taker % | momentum taker % | sniper taker % | sniper edge / net | MM sniped lots | stale % | naive PnL@V (t) | timeouts |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| calm | 1.18 | 0.0 | 1.55 | 21.3 | 577 | 0.6 | 0.0 | 0.3 | 6.39 / 4.39 | 4.7 | 1.0 | 935 ± 89 (+10.5) | 0 |
| calm, no informed | 1.24 | 0.1 | 1.62 | 21.2 | 569 | 0.0 | 0.0 | 0.3 | 6.77 / 4.77 | 4.0 | 1.8 | 1018 ± 84 (+12.1) | 0 |
| trending | 1.98 | 0.0 | 2.31 | 22.6 | 661 | 1.8 | 5.0 | 0.3 | 6.94 / 4.93 | 4.3 | 3.5 | -7377 ± 231 (-32.0) | 0 |
| volatile | 2.00 | 0.6 | 5.67 | 38.7 | 1250 | 11.0 | 4.2 | 4.3 | 11.50 / 9.49 | 89.8 | 32.6 | -4178 ± 332 (-12.6) | 0 |
| toxic | 2.00 | 0.0 | 2.49 | 25.3 | 783 | 21.4 | 0.0 | 3.7 | 10.10 / 8.10 | 63.2 | 4.9 | -3000 ± 297 (-10.1) | 0 |
| toxic, informed only | 1.00 | 0.0 | 2.75 | 25.7 | 155 | 88.0 | 0.0 | 12.0 | 10.30 / 8.30 | 63.3 | 5.8 | -5267 ± 275 (-19.1) | 0 |
| heldout_flash | 1.90 | 0.0 | 2.17 | 23.7 | 692 | 4.8 | 2.6 | 1.0 | 6.66 / 4.66 | 15.3 | 3.4 | -323 ± 164 (-2.0) | 0 |

| Target | Regime | Achieved | Met |
|---|---|---|---|
| momentum 3–15% of taker volume | trending | 5.0% | yes |
| momentum trades (share > 0) | trending / volatile / heldout_flash | 5.0 / 4.2 / 2.6% | yes |
| sniper net edge at V > 0 per lot | all | +4.4 … +9.5 ticks/lot | yes |
| sniper 1–10% of taker volume | volatile / toxic | 4.3 / 3.7% | yes |
| sniper ≤ 2% | calm | 0.3% | yes |
| sniper takes MM quotes | toxic | 63 lots per session | yes |
| informed ≥ 20% of taker volume (M4 target, re-checked) | toxic | 21.4% | yes, after θ 3.0 → 2.5 |
| all earlier calm targets | calm | spread 1.18, \|mid−V\| 1.55, share 21.3%, 577 fills, t +12.1 without informed | yes |

Parameter changes, each chosen from a sweep on seeds 0–49:
- **`momentum.threshold` 0.3 → 0.04 ticks/step.** The spec default never fired: 0.0–0.1% of volume, because the EWMA of per-step mid changes is O(0.03) in trending. The sweep over {0.02, 0.04, 0.06, 0.1} gave trending shares of 6.2 / 5.0 / 3.1 / 0.5%. 0.04 sits just below trending's drift (0.05 ticks/step), so a real trend fires it. At 0.02 the cooldown, not the signal, sets the rate.
- **`sniper.jump_threshold` stays at 3 ticks.** The sweep {3, 4, 5, 6} met every sniper target at all values and moved toxic's informed share only from 19.3% to 20.0%.
- **toxic `informed.theta` 3.0 → 2.5.** With a sniper present, toxic's informed share fell to 19.3%, below the M4 target of 20%. The sniper takes some of the stale quotes and adds taker volume. Participation (0.35, 0.4, 0.5: 18.6–19.3%) and size 6 (19.8%) did not fix it, because informed flow is bounded by opportunities, not appetite. θ 2.5 gives 21.4%, and θ 2.0 gives 23.5%. The smaller change was taken. The target was not redefined (e.g. as "informed + sniper").

The pre-declared tunings were re-run on this environment (tuning seeds only):
- `tune-naive` still gives h = 2.5;
- `tune-as` moved γ from 1e-4 to **3e-4**. Mean over tuning regimes is −397 against −497, so the two are close relative to their CIs, but the rule decides.

### Notes

- **calm informed share is 0.7%** (kept by decision at the M5 review). With
  θ = 3 and a 2-tick taker fee, calm's single informed trader needs a 5-tick
  gap, and calm rarely opens one. calm therefore stays effectively uninformed,
  and "calm" and "calm, no informed" are almost the same market. The informed
  trader stays in the config anyway, so calm still contains some
  fee-aware informed flow when a gap does open.
- **volatile:** naive takes 41% of volume, just above the calm band. There is
  no target for volatile, and its LPs are swept often.
- **trending:** naive h = 1 loses about 6,300 per run against the drift.
  Quoting wider is what helps there (see `tune-naive` in the README), which
  is the point of having a tuned baseline.
- **Obligation** *(M6 review; verified and extended at the M7 review)*:
  `obligation.min_presence = 0.50`, from MiFID II RTS 8, Commission Delegated
  Regulation (EU) 2017/578, Art. 1 (legislation.gov.uk,
  https://www.legislation.gov.uk/eur/2017/578, and the FCA Handbook copy). A
  market making strategy means, on at least half the trading days in a month,
  posting firm, simultaneous two-way quotes of comparable size and competitive
  prices, and dealing on own account for at least 50% of the daily
  continuous-trading hours, excluding opening and closing auctions. The rules
  map one to one:
  - "simultaneous" means both sides at the same step;
  - "comparable size" means sizes diverging by no more than 50%, so
    `min_size_ratio = 0.5` at each counted step;
  - "competitive prices" means within the venue's maximum bid-ask range, so
    `max_spread_ticks = 6`, our venue rule;
  - the auction exclusion corresponds to dropping warmup and flatten.

  It is an analogy, not legal equivalence: one session, with no monthly
  "half of the trading days" test. The comparable-size rule costs 0.5–5% of
  steps (`size_fail_pct`) and no strategy fails because of it. Neither the
  threshold nor the 95%-of-runs bar was moved to make a strategy pass.
- **Bench budget:** the default `make run` (2 naive variants × 5 regimes ×
  100 eval seeds × 2 fee schedules = 2,000 sessions) builds and runs in
  36.8 s from a no-cache build on a 12-core laptop (pulls excluded). The bench
  alone takes 47.7 s on 2 vCPUs (`docker run --cpus=2`). M7 (3 strategies, 3,000 sessions): 12.8 s
  on 12 threads, 50.1 s on 2 vCPUs. M8 (`make run` = base fees only,
  4 strategies, 2,000 sessions): 8.3 s on 12 threads, 34.2 s on 2 vCPUs; the
  fee cases moved to `make bench-full` (4,000 sessions, 37 s on 12 threads).
  M9 (`make run` = naive_tuned, as, as_tox; 1,500 sessions): 7.0 s on 12
  threads, 26.6 s on 2 vCPUs; `make bench-full` (6 strategies × 2 fee cases,
  6,000 sessions): 58.8 s on 12 threads.
  M9 v2 (`make run` unchanged in size; default agent `as_tox`): 6.5 s on 12
  threads, 26.0 s on 2 vCPUs; `make bench-full` (9 strategies × 2 fee
  cases, 9,000 sessions): 64.6 s.
