//! Determinism (spec §9): the same config and seed give a byte-identical
//! `results.csv`, whatever the number of threads; different seeds give
//! different results.

use std::path::PathBuf;
use yubi_mm::bench::{fee_schedules, results_csv, run_bench, Plan};
use yubi_mm::config::{regime_path, BaseConfig, RunConfig};

fn config_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs")
}

fn csv(seeds: Vec<u64>, threads: usize) -> String {
    let dir = config_dir();
    let base = BaseConfig::load(&dir.join("base.toml")).unwrap();
    let configs: Vec<RunConfig> = ["calm", "heldout_flash"]
        .iter()
        .map(|r| RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, r)).unwrap())
        .collect();
    let plan = Plan {
        configs: &configs,
        strategies: vec![
            "naive".into(),
            "naive_tuned".into(),
            "as".into(),
            "as_tox".into(),
            "as_tox_logreg".into(),
            "as_widen".into(),
            "as_tox_v2".into(),
            "as_tox_logreg_v2".into(),
            "as_tox_gov".into(),
        ],
        seeds,
        fee_schedules: fee_schedules(&base).unwrap(),
        threads,
    };
    results_csv(&base, &run_bench(&plan).unwrap().rows)
}

/// FNV-1a, so a mismatch reports two short hashes as well as the diff.
fn hash(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    })
}

#[test]
fn same_seed_gives_byte_identical_results_csv_on_any_thread_count() {
    let a = csv(vec![7, 8], 1);
    let b = csv(vec![7, 8], 1);
    let c = csv(vec![7, 8], 3);
    assert_eq!(hash(&a), hash(&b));
    assert_eq!(a, b);
    assert_eq!(a, c, "results depend on the thread count");
    // 2 regimes × 9 strategies × 2 seeds × 2 fee schedules, plus the header.
    assert_eq!(a.lines().count(), 1 + 2 * 9 * 2 * 2);
}

#[test]
fn different_seeds_give_different_results() {
    let rows = |seed| -> Vec<String> {
        csv(vec![seed], 0)
            .lines()
            .skip(1)
            // Drop the run-id columns: compare the numbers only.
            .map(|l| l.splitn(5, ',').nth(4).unwrap().to_string())
            .collect()
    };
    let (a, b) = (rows(7), rows(8));
    for (x, y) in a.iter().zip(&b) {
        assert_ne!(x, y, "seeds 7 and 8 produced identical metrics");
    }
}
