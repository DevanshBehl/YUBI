//! report.html (final round): the jump is the one the pre-declared rule
//! picks (first |ΔV| ≥ 5σ√dt at or after Open + warmup_max, before flatten,
//! toxic seed 1000); the page is self-contained (no scripts, no external
//! references) and deterministic.

use std::path::PathBuf;
use yubi_mm::bench::run_one;
use yubi_mm::config::{regime_path, BaseConfig, RunConfig};
use yubi_mm::report::{build, find_jump};

fn configs() -> (BaseConfig, Vec<RunConfig>) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs");
    let base = BaseConfig::load(&dir.join("base.toml")).unwrap();
    let runs = base
        .bench
        .regimes
        .iter()
        .map(|r| RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, r)).unwrap())
        .collect();
    (base, runs)
}

#[test]
fn find_jump_follows_the_declared_rule() {
    let (_, runs) = configs();
    let cfg = runs.iter().find(|r| r.regime.name == "toxic").unwrap();
    let s = &cfg.base.sim;
    let thr = 5.0 * cfg.regime.fundamental.sigma * s.dt.sqrt();
    let start = (s.open_step + s.warmup_max_steps) as usize;
    let n = s.close_step as usize;
    // A flat path with two qualifying jumps, one before the window.
    let mut v = vec![10_000.0; n];
    let bump = |v: &mut Vec<f64>, at: usize, d: f64| v[at..].iter_mut().for_each(|x| *x += d);
    bump(&mut v, start - 5, thr * 2.0); // before warmup: ignored
    bump(&mut v, start + 40, thr * 0.99); // below 5σ: ignored
    bump(&mut v, start + 70, -thr * 1.01); // ≥ 5σ (downward): the first qualifying
    bump(&mut v, start + 90, thr * 3.0);
    assert_eq!(find_jump(cfg, &v), Some(start + 70));
    assert_eq!(find_jump(cfg, &vec![10_000.0; n]), None);
}

#[test]
fn report_is_self_contained_and_deterministic() {
    let (base, runs) = configs();
    // A small bench: two seeds per regime is enough to fill every table.
    let mut rows = Vec::new();
    for rc in &runs {
        for st in &base.bench.strategies {
            for seed in [1000, 1001] {
                rows.push(run_one(rc, st, seed).unwrap());
            }
        }
    }
    let a = build(
        &base,
        &runs,
        &rows,
        "# Bench summary\n\n| a | b |\n|---|---|\n| 1 | **2** |\n",
        None,
    )
    .unwrap();
    let b = build(
        &base,
        &runs,
        &rows,
        "# Bench summary\n\n| a | b |\n|---|---|\n| 1 | **2** |\n",
        None,
    )
    .unwrap();
    assert_eq!(a.html, b.html);
    assert_eq!(a.images, b.images);
    for doc in std::iter::once(&a.html).chain(a.images.iter().map(|(_, s)| s)) {
        let lower = doc.to_lowercase();
        assert!(!lower.contains("<script"), "scripts are not allowed");
        assert!(
            !lower.contains("http://")
                || lower.matches("http://").count()
                    == lower.matches("http://www.w3.org/2000/svg").count()
        );
        assert!(!lower.contains("https://"), "no external references");
        assert!(
            !doc.contains("NaN") && !doc.contains(">nan<") && !doc.contains(" inf"),
            "a NaN leaked"
        );
    }
    assert!(a.html.contains("Anatomy of a jump") && a.html.contains("<td><strong>2</strong></td>"));
    assert_eq!(
        a.images.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
        ["jump.svg", "results.svg"]
    );
    // Display names, a glossary, scrollable tables, the competition note.
    assert!(a
        .html
        .contains("A–S + toxicity + governor (submitted) (<code>as_tox_gov</code>)"));
    assert!(a.html.contains("<h2>Glossary</h2>") && a.html.contains("class=\"scroll\""));
    assert!(a
        .html
        .contains("Computed only by <code>make bench-full</code>"));
    // The page names the jump the rule picks.
    assert!(a.html.contains("Found at step 1129"));
}
