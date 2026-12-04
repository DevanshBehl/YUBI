//! Determinism (spec §9): the same config and seed give a byte-identical
//! `results.csv`; different seeds give different results.

use std::path::PathBuf;
use yubi_mm::bench::{results_csv, run_plan, Plan};
use yubi_mm::config::BaseConfig;

fn config_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs")
}

fn csv(seeds: Vec<u64>) -> String {
    let dir = config_dir();
    let base = BaseConfig::load(&dir.join("base.toml")).unwrap();
    let plan = Plan {
        strategies: vec!["naive".into()],
        regimes: vec!["calm".into(), "volatile".into(), "heldout_flash".into()],
        seeds,
    };
    results_csv(&base, &run_plan(&dir, &plan).unwrap())
}

/// FNV-1a, so a mismatch reports two short hashes as well as the diff.
fn hash(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    })
}

#[test]
fn same_seed_gives_byte_identical_results_csv() {
    let a = csv(vec![7, 8]);
    let b = csv(vec![7, 8]);
    assert_eq!(hash(&a), hash(&b));
    assert_eq!(a, b);
    // Rows for every (regime, seed), header included.
    assert_eq!(a.lines().count(), 1 + 3 * 2);
}

#[test]
fn different_seeds_give_different_results() {
    let rows = |seed| -> Vec<String> {
        csv(vec![seed])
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
