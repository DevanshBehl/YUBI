//! M5 harness: statistics and per-run metric identities.

use std::path::PathBuf;
use yubi_mm::bench::{paired, run_one, t975, Ci};
use yubi_mm::config::{regime_path, RunConfig};

#[test]
fn t_quantiles_match_tables() {
    // Reference values of t_{0.975, df}.
    for (df, t) in [
        (1, 12.7062),
        (9, 2.2622),
        (10, 2.2281),
        (19, 2.0930),
        (29, 2.0452),
        (49, 2.0096),
        (99, 1.9842),
        (1000, 1.9623),
    ] {
        assert!((t975(df) - t).abs() < 2e-4, "df {df}: {} vs {t}", t975(df));
    }
}

#[test]
fn ci_and_paired_statistics() {
    let ci = Ci::of([1.0, 2.0, 3.0, f64::NAN].into_iter());
    assert_eq!(ci.n, 3);
    assert_eq!(ci.mean, 2.0);
    // sd 1, se 1/√3, t_{0.975,2} = 4.3027.
    assert!((ci.half - 4.3027 / 3f64.sqrt()).abs() < 1e-3);

    // Paired by seed, not by position; unmatched seeds are ignored.
    let a = [(1, 10.0), (2, 5.0), (3, 7.0), (9, 100.0)];
    let b = [(3, 6.0), (1, 9.0), (2, 6.0)];
    let p = paired(&a, &b);
    assert_eq!(p.diff.n, 3);
    assert!((p.diff.mean - (1.0 - 1.0 + 1.0) / 3.0).abs() < 1e-12);
    assert!((p.win_rate - 2.0 / 3.0).abs() < 1e-12);
    // A tie counts one half.
    let p = paired(&[(1, 1.0), (2, 2.0)], &[(1, 1.0), (2, 1.0)]);
    assert!((p.win_rate - 0.75).abs() < 1e-12);
}

#[test]
fn pnl_decomposition_is_exact() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs");
    for regime in ["calm", "toxic", "heldout_flash"] {
        let cfg = RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, regime)).unwrap();
        for seed in [1, 2] {
            let r = run_one(&cfg, "naive", seed).unwrap();
            assert!(r.fills > 0);
            let sum = r.spread_pnl + r.adverse_pnl + r.inventory_pnl - r.fees;
            assert!(
                (sum - r.pnl_v).abs() < 1e-6 * (1.0 + r.pnl_v.abs()),
                "{regime}/{seed}: {sum} vs {}",
                r.pnl_v
            );
            assert!(r.sharpe_v.is_finite());
            assert!(r.fill_ratio > 0.0 && r.fill_ratio <= r.fills as f64);
        }
    }
}
