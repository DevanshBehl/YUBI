//! `out/report.html` (final round): a self-contained page with inline SVG,
//! no JavaScript and no dependencies, written by `bench`. Hover details use
//! native SVG `<title>` tooltips. Also exports the jump and results charts as
//! standalone SVG files (`out/img/`, copied to `docs/img/` for the README).
//!
//! The "anatomy of a jump" run is chosen by the rule pre-declared in spec §8:
//! eval seed 1000 of the toxic regime, the first step t ≥ Open +
//! `warmup_max_steps` (before flatten) with `|V_t − V_{t−1}| ≥ 5·σ·√dt`.
//!
//! Colours: the validated reference palette (dataviz skill), assigned to
//! entities in a fixed order: `as_tox_gov` blue, `naive_tuned` orange, `as`
//! aqua; V and the mid are text-ink greys. Identity never rests on colour
//! alone: every chart has a legend and direct labels, and every chart has a
//! table view on the page.

use crate::agent::display_name;
use crate::bench::{competition_md, met_rate, paired, Ci, Competition};
use crate::config::{BaseConfig, RunConfig};
use crate::ledger::Fees;
use crate::metrics::{RunId, RunResult};
use crate::sim::{Simulation, TraceStep};
use std::fmt::Write as _;

// ---------------------------------------------------------------------------
// Palette and entity colours
// ---------------------------------------------------------------------------

/// CSS variables for the page (light, plus a selected dark mode).
const PAGE_CSS: &str = r#"
.viz-root{color-scheme:light;--surface-1:#ffffff;--surface-2:#f7f7f7;--text-primary:#191919;--text-secondary:#666666;--grid:#e6e6e6;--axis:#bdbdbd;--series-1:#257de0;--series-2:#f47230;--series-3:#00b894;--ink-v:#191919;--ink-mid:#8a8a8a}
@media (prefers-color-scheme: dark){.viz-root{color-scheme:dark;--surface-1:#191919;--surface-2:#222222;--text-primary:#efefef;--text-secondary:#9c9c9c;--grid:#2e2e2e;--axis:#555555;--series-1:#338ced;--series-2:#e76624;--series-3:#00a888;--ink-v:#efefef;--ink-mid:#9c9c9c}}
body.viz-root{background:var(--surface-1);color:var(--text-primary);font:15px/1.5 system-ui,-apple-system,"Segoe UI",sans-serif;margin:0}
main{max-width:1060px;margin:0 auto;padding:24px 20px 64px}
h1{font-size:26px;margin:8px 0 4px}h2{font-size:20px;margin:36px 0 6px}h3{font-size:16px;margin:22px 0 6px}
p,li{color:var(--text-primary);max-width:860px}.note{color:var(--text-secondary);font-size:13px}
code{font:13px ui-monospace,SFMono-Regular,Menlo,monospace;background:var(--surface-2);padding:1px 4px;border-radius:4px}
.scroll{overflow-x:auto;margin:10px 0 18px;max-width:100%;border:1px solid var(--grid);border-radius:6px}
table{border-collapse:separate;border-spacing:0;font-size:13px}
th,td{padding:4px 10px;border-bottom:1px solid var(--grid);text-align:left;white-space:nowrap;font-variant-numeric:tabular-nums;background:var(--surface-1)}
th{color:var(--text-secondary);font-weight:600;white-space:normal;min-width:5em;vertical-align:bottom}
table.sticky th:nth-child(1),table.sticky td:nth-child(1){position:sticky;left:0;z-index:1;width:8em;min-width:8em;max-width:8em;white-space:normal}
table.sticky th:nth-child(2),table.sticky td:nth-child(2){position:sticky;left:calc(8em + 20px);z-index:1;width:15em;min-width:15em;max-width:15em;white-space:normal;box-shadow:inset -1px 0 0 var(--axis)}
dl.gloss{display:grid;grid-template-columns:max-content 1fr;gap:3px 14px;font-size:14px;max-width:900px}dl.gloss dt{font-weight:600}dl.gloss dd{margin:0}
figure{margin:14px 0 8px}figcaption{color:var(--text-secondary);font-size:13px;max-width:860px}
details{margin:6px 0 16px}summary{cursor:pointer;color:var(--text-secondary);font-size:13px}
svg text{font-family:system-ui,-apple-system,"Segoe UI",sans-serif}
"#;

/// The same variables for a standalone SVG (light only, opaque surface, so
/// it reads on GitHub's light and dark pages alike).
const SVG_CSS: &str = "svg{--surface-1:#ffffff;--text-primary:#191919;--text-secondary:#666666;\
--grid:#e6e6e6;--axis:#bdbdbd;--series-1:#257de0;--series-2:#f47230;--series-3:#00b894;\
--ink-v:#191919;--ink-mid:#8a8a8a}text{font-family:system-ui,-apple-system,'Segoe UI',sans-serif}";

/// Fixed entity → colour slot (never by rank).
fn colour(strategy: &str) -> &'static str {
    match strategy {
        "as_tox_gov" => "var(--series-1)",
        "naive_tuned" => "var(--series-2)",
        "as" => "var(--series-3)",
        _ => "var(--text-secondary)",
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// "Display name (<code>id</code>)" for a first mention in HTML.
fn html_name_id(id: &str) -> String {
    format!("{} (<code>{}</code>)", esc(&display_name(id)), esc(id))
}

/// Wrap a `<table>` body in a horizontal-scroll container. `sticky` pins the
/// first two columns (regime, strategy) while the rest scroll.
fn scroll_table(inner: &str, sticky: bool) -> String {
    format!(
        "<div class=\"scroll\"><table{}>{inner}</table></div>",
        if sticky { " class=\"sticky\"" } else { "" }
    )
}

// ---------------------------------------------------------------------------
// A minimal SVG plot builder
// ---------------------------------------------------------------------------

/// "Nice" axis ticks covering `[lo, hi]`.
fn ticks(lo: f64, hi: f64, n: usize) -> Vec<f64> {
    if hi.partial_cmp(&lo) != Some(std::cmp::Ordering::Greater) {
        return vec![lo];
    }
    let raw = (hi - lo) / n.max(1) as f64;
    let mag = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 2.5, 5.0, 10.0]
        .iter()
        .map(|m| m * mag)
        .find(|s| *s >= raw)
        .unwrap_or(10.0 * mag);
    let mut t = (lo / step).ceil() * step;
    let mut v = Vec::new();
    while t <= hi + step * 1e-9 {
        v.push(if t.abs() < step * 1e-9 { 0.0 } else { t });
        t += step;
    }
    v
}

fn fmt_tick(x: f64) -> String {
    if x.abs() >= 1000.0 || (x - x.round()).abs() < 1e-9 {
        format!("{x:.0}")
    } else {
        format!("{x:.1}")
    }
}

/// One plot area inside an SVG: linear x and y scales.
#[derive(Clone, Copy)]
struct Panel {
    x0: f64,
    y0: f64,
    w: f64,
    h: f64,
    xd: (f64, f64),
    yd: (f64, f64),
}

impl Panel {
    fn x(&self, v: f64) -> f64 {
        self.x0 + (v - self.xd.0) / (self.xd.1 - self.xd.0) * self.w
    }
    fn y(&self, v: f64) -> f64 {
        self.y0 + self.h - (v - self.yd.0) / (self.yd.1 - self.yd.0) * self.h
    }

    /// Recessive grid and axis labels.
    fn axes(&self, o: &mut String, x_label: &str, y_label: &str, y_ticks: bool) {
        for t in ticks(self.yd.0, self.yd.1, 5) {
            let y = self.y(t);
            let _ = write!(
                o,
                r#"<line x1="{:.1}" x2="{:.1}" y1="{y:.1}" y2="{y:.1}" stroke="var(--grid)" stroke-width="1"/>"#,
                self.x0,
                self.x0 + self.w
            );
            if y_ticks {
                let _ = write!(
                    o,
                    r#"<text x="{:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)" text-anchor="end">{}</text>"#,
                    self.x0 - 6.0,
                    y + 4.0,
                    fmt_tick(t)
                );
            }
        }
        for t in ticks(self.xd.0, self.xd.1, 6) {
            let x = self.x(t);
            let _ = write!(
                o,
                r#"<text x="{x:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)" text-anchor="middle">{}</text>"#,
                self.y0 + self.h + 15.0,
                fmt_tick(t)
            );
        }
        let _ = write!(
            o,
            r#"<line x1="{:.1}" x2="{:.1}" y1="{:.1}" y2="{:.1}" stroke="var(--axis)" stroke-width="1"/>"#,
            self.x0,
            self.x0 + self.w,
            self.y0 + self.h,
            self.y0 + self.h
        );
        if !x_label.is_empty() {
            let _ = write!(
                o,
                r#"<text x="{:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)" text-anchor="middle">{}</text>"#,
                self.x0 + self.w / 2.0,
                self.y0 + self.h + 31.0,
                esc(x_label)
            );
        }
        if !y_label.is_empty() {
            let _ = write!(
                o,
                r#"<text x="{:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)">{}</text>"#,
                self.x0,
                self.y0 - 8.0,
                esc(y_label)
            );
        }
    }

    /// A polyline through `(x, y)` points; `step` draws a step function.
    fn path(&self, pts: &[(f64, f64)], step: bool) -> String {
        let mut d = String::new();
        let mut prev: Option<(f64, f64)> = None;
        for &(x, y) in pts {
            if !y.is_finite() {
                prev = None;
                continue;
            }
            let (px, py) = (self.x(x), self.y(y));
            match prev {
                None => {
                    let _ = write!(d, "M{px:.1},{py:.1}");
                }
                Some((_, ly)) if step => {
                    let _ = write!(d, "H{px:.1}V{py:.1}");
                    let _ = ly;
                }
                Some(_) => {
                    let _ = write!(d, "L{px:.1},{py:.1}");
                }
            }
            prev = Some((px, py));
        }
        d
    }
}

fn svg_open(w: f64, h: f64, title: &str, desc: &str, standalone: bool) -> String {
    let mut o = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}" role="img" aria-label="{}" style="max-width:100%;height:auto">"#,
        esc(title)
    );
    let _ = write!(o, "<title>{}</title><desc>{}</desc>", esc(title), esc(desc));
    if standalone {
        let _ = write!(
            o,
            r#"<style>{SVG_CSS}</style><rect width="{w}" height="{h}" fill="var(--surface-1)"/>"#
        );
    }
    o
}

/// Legend row: swatch + name per entry, `(name, colour, dashed)`.
fn legend(o: &mut String, x: f64, y: f64, items: &[(&str, &str, bool)]) {
    let mut cx = x;
    for (name, col, dashed) in items {
        let _ = write!(
            o,
            r#"<line x1="{cx:.1}" x2="{:.1}" y1="{y:.1}" y2="{y:.1}" stroke="{col}" stroke-width="2"{}/>"#,
            cx + 18.0,
            if *dashed {
                r#" stroke-dasharray="4 3""#
            } else {
                ""
            }
        );
        let _ = write!(
            o,
            r#"<text x="{:.1}" y="{:.1}" font-size="12" fill="var(--text-primary)">{}</text>"#,
            cx + 23.0,
            y + 4.0,
            esc(name)
        );
        cx += 32.0 + 7.0 * name.chars().count() as f64;
    }
}

/// A fill marker: up-triangle = MM bought, down-triangle = MM sold.
fn fill_marker(o: &mut String, x: f64, y: f64, bought: bool, col: &str, tip: &str) {
    let (a, b) = if bought { (-1.0, 1.0) } else { (1.0, -1.0) };
    let _ = write!(
        o,
        r#"<path d="M{:.1},{:.1}L{:.1},{:.1}L{:.1},{:.1}Z" fill="{col}" stroke="var(--surface-1)" stroke-width="2"><title>{}</title></path>"#,
        x,
        y + 6.0 * a,
        x - 5.5,
        y + 6.0 * b,
        x + 5.5,
        y + 6.0 * b,
        esc(tip)
    );
}

// ---------------------------------------------------------------------------
// Jump selection (pre-declared rule, spec §8)
// ---------------------------------------------------------------------------

/// The pre-declared jump: first t in `[open + warmup_max, flatten)` with
/// `|V_t − V_{t−1}| ≥ 5·σ·√dt`. `v[t]` is V at step t.
pub fn find_jump(cfg: &RunConfig, v: &[f64]) -> Option<usize> {
    let s = &cfg.base.sim;
    let thr = 5.0 * cfg.regime.fundamental.sigma * s.dt.sqrt();
    let start = (s.open_step + s.warmup_max_steps) as usize;
    let end = (s.close_step - s.flatten_window) as usize;
    (start.max(1)..end.min(v.len())).find(|&t| (v[t] - v[t - 1]).abs() >= thr)
}

// ---------------------------------------------------------------------------
// Charts
// ---------------------------------------------------------------------------

/// Anatomy of a jump: one panel per strategy, shared y scale.
fn jump_svg(
    traces: &[(&str, &[TraceStep])],
    jump: usize,
    half: usize,
    jump_size: f64,
    standalone: bool,
) -> String {
    let (lo_t, hi_t) = (jump.saturating_sub(half), jump + half);
    let window = |tr: &[TraceStep]| -> Vec<TraceStep> {
        tr.iter()
            .filter(|s| (lo_t..=hi_t).contains(&(s.step as usize)))
            .cloned()
            .collect()
    };
    let wins: Vec<Vec<TraceStep>> = traces.iter().map(|(_, t)| window(t)).collect();
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for w in &wins {
        for s in w {
            for y in [
                Some(s.v),
                Some(s.mark_mid),
                s.bid.map(|b| b as f64),
                s.ask.map(|a| a as f64),
            ]
            .into_iter()
            .flatten()
            {
                lo = lo.min(y);
                hi = hi.max(y);
            }
        }
    }
    let pad = ((hi - lo) * 0.08).max(1.0);
    let (lo, hi) = (lo - pad, hi + pad);
    let (w, h) = (1000.0, 430.0);
    let title = "Anatomy of a jump: toxic regime, eval seed 1000";
    let mut o = svg_open(
        w,
        h,
        title,
        "V, market mid and own quotes over ±30 steps around the first ≥5σ jump after warmup \
         (pre-declared rule); one panel per strategy, same seed so the same exogenous events.",
        standalone,
    );
    let _ = write!(
        o,
        r#"<text x="24" y="28" font-size="16" font-weight="600" fill="var(--text-primary)">{}</text>"#,
        esc(title)
    );
    let _ = write!(
        o,
        r#"<text x="24" y="47" font-size="12" fill="var(--text-secondary)">First step after warmup with |ΔV| ≥ 5σ√dt (pre-declared): step {jump}, ΔV = {jump_size:+.1} ticks. Triangles: own fills (▲ bought, ▼ sold). Hover any line or fill for details.</text>"#
    );
    legend(
        &mut o,
        24.0,
        72.0,
        &[
            ("V (hidden fundamental)", "var(--ink-v)", false),
            ("market mid", "var(--ink-mid)", true),
            (
                &format!("{} quotes", display_name("naive_tuned")),
                colour("naive_tuned"),
                false,
            ),
            (
                &format!("{} quotes", display_name("as_tox_gov")),
                colour("as_tox_gov"),
                false,
            ),
        ],
    );
    let gap = 84.0;
    let pw = (w - 64.0 - 44.0 - gap * (traces.len() as f64 - 1.0)) / traces.len() as f64;
    for (k, ((name, _), win)) in traces.iter().zip(&wins).enumerate() {
        let p = Panel {
            x0: 64.0 + k as f64 * (pw + gap),
            y0: 112.0,
            w: pw,
            h: 260.0,
            xd: (lo_t as f64 - jump as f64, hi_t as f64 - jump as f64),
            yd: (lo, hi),
        };
        p.axes(
            &mut o,
            "steps from the jump (1 step = 0.1 s)",
            if k == 0 { "price (ticks)" } else { "" },
            true,
        );
        let _ = write!(
            o,
            r#"<text x="{:.1}" y="{:.1}" font-size="13" font-weight="600" fill="var(--text-primary)" text-anchor="end">{}</text>"#,
            p.x0 + p.w,
            p.y0 - 8.0,
            esc(&display_name(name))
        );
        let jx = p.x(0.0);
        let _ = write!(
            o,
            r#"<line x1="{jx:.1}" x2="{jx:.1}" y1="{:.1}" y2="{:.1}" stroke="var(--axis)" stroke-dasharray="2 3"/><text x="{:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)">jump</text>"#,
            p.y0,
            p.y0 + p.h,
            jx + 4.0,
            p.y0 + 12.0
        );
        let rel = |s: &TraceStep| s.step as f64 - jump as f64;
        let pts = |f: &dyn Fn(&TraceStep) -> f64| -> Vec<(f64, f64)> {
            win.iter().map(|s| (rel(s), f(s))).collect()
        };
        let col = colour(name);
        // Own quotes: one path per contiguous run of steps with that side in
        // the book. Each step's quote is drawn over [t, t + 1), and every run
        // carries a tooltip, so even a one-step quote is visible and labelled.
        for (side, get) in [
            (
                "bid",
                (|s: &TraceStep| s.bid) as fn(&TraceStep) -> Option<u64>,
            ),
            ("ask", |s: &TraceStep| s.ask),
        ] {
            let mut k = 0;
            while k < win.len() {
                if get(&win[k]).is_none() {
                    k += 1;
                    continue;
                }
                let start = k;
                while k < win.len() && get(&win[k]).is_some() {
                    k += 1;
                }
                let run = &win[start..k];
                let mut d = String::new();
                for (j, st) in run.iter().enumerate() {
                    let (x, y) = (p.x(rel(st)), p.y(get(st).unwrap() as f64));
                    if j == 0 {
                        let _ = write!(d, "M{x:.1},{y:.1}");
                    } else {
                        let _ = write!(d, "H{x:.1}V{y:.1}");
                    }
                }
                let last = run.last().unwrap();
                let end = (rel(last) + 1.0).min(p.xd.1);
                let _ = write!(d, "H{:.1}", p.x(end));
                let (lo_p, hi_p) = run
                    .iter()
                    .filter_map(get)
                    .fold((u64::MAX, 0), |(a, b), x| (a.min(x), b.max(x)));
                let prices = if lo_p == hi_p {
                    format!("{lo_p}")
                } else {
                    format!("{lo_p}–{hi_p}")
                };
                let steps = if run.len() == 1 {
                    format!("step {:+}", rel(&run[0]))
                } else {
                    format!("steps {:+} to {:+}", rel(&run[0]), rel(last))
                };
                let _ = write!(
                    o,
                    r#"<g><title>{}: best {side} {prices} at {steps} ({} step{})</title><path d="{d}" fill="none" stroke="{col}" stroke-width="2" stroke-linejoin="round"/><path d="{d}" fill="none" stroke="transparent" stroke-width="10"/></g>"#,
                    esc(&display_name(name)),
                    run.len(),
                    if run.len() == 1 { "" } else { "s" }
                );
            }
        }
        for (d, stroke, dash, sw) in [
            (
                p.path(&pts(&|s| s.mark_mid), true),
                "var(--ink-mid)",
                r#" stroke-dasharray="4 3""#,
                1.5,
            ),
            (p.path(&pts(&|s| s.v), false), "var(--ink-v)", "", 2.0),
        ] {
            let _ = write!(
                o,
                r#"<path d="{d}" fill="none" stroke="{stroke}" stroke-width="{sw}"{dash} stroke-linejoin="round"/>"#
            );
        }
        // Direct labels at the right edge of the quotes.
        if let Some(last) = win.last() {
            for (lab, y) in [("ask", last.ask), ("bid", last.bid)] {
                if let Some(y) = y {
                    let _ = write!(
                        o,
                        r#"<text x="{:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)">{lab}</text>"#,
                        p.x0 + p.w + 3.0,
                        p.y(y as f64) + 4.0
                    );
                }
            }
        }
        let mut n_fills = 0;
        for s in win {
            for &(bought, px, q) in &s.fills {
                n_fills += 1;
                fill_marker(
                    &mut o,
                    p.x(rel(s)),
                    p.y(px as f64),
                    bought,
                    col,
                    &format!(
                        "{}: {} {q} @ {px} at step {:+} (V {:.1})",
                        display_name(name),
                        if bought { "bought" } else { "sold" },
                        rel(s),
                        s.v
                    ),
                );
            }
        }
        let inv0 = win.first().map_or(0, |s| s.inventory);
        let inv1 = win.last().map_or(0, |s| s.inventory);
        let pnl = win.last().map_or(0.0, |s| s.pnl_v) - win.first().map_or(0.0, |s| s.pnl_v);
        let _ = write!(
            o,
            r#"<text x="{:.1}" y="{:.1}" font-size="12" fill="var(--text-secondary)">{n_fills} fills · inventory {inv0:+} → {inv1:+} lots · Δ PnL at V over the window {pnl:+.0}</text>"#,
            p.x0,
            p.y0 + p.h + 50.0
        );
    }
    o.push_str("</svg>");
    o
}

/// ΔPnL@V vs `naive_tuned` per regime, mean and 95% CI, eval seeds.
fn results_svg(
    rows: &[RunResult],
    regimes: &[(String, bool)],
    series: &[&str],
    standalone: bool,
) -> String {
    let base = |r: &RunResult| r.id.fee_case == "base";
    let series_of = |st: &str, reg: &str| -> Vec<(u64, f64)> {
        rows.iter()
            .filter(|r| base(r) && r.id.strategy == st && r.id.regime == reg)
            .map(|r| (r.id.seed, r.pnl_v))
            .collect()
    };
    let mut cells = Vec::new();
    for (reg, _) in regimes {
        for st in series {
            let d = paired(&series_of(st, reg), &series_of("naive_tuned", reg));
            cells.push((reg.clone(), *st, d));
        }
    }
    let (mut lo, mut hi) = (0.0f64, 0.0f64);
    for (_, _, d) in &cells {
        lo = lo.min(d.diff.mean - d.diff.half);
        hi = hi.max(d.diff.mean + d.diff.half);
    }
    let pad = (hi - lo) * 0.06;
    let (w, row_h) = (1000.0, 46.0);
    let h = 100.0 + row_h * regimes.len() as f64 + 46.0;
    let title = format!(
        "Paired Δ PnL at true value V vs {}, eval seeds 1000–1099 (mean, 95% CI)",
        display_name("naive_tuned")
    );
    let title = title.as_str();
    let mut o = svg_open(
        w,
        h,
        title,
        "Dot-and-whisker per regime and strategy; right of zero = better than the tuned naive baseline.",
        standalone,
    );
    let _ = write!(
        o,
        r#"<text x="24" y="28" font-size="16" font-weight="600" fill="var(--text-primary)">{}</text><text x="24" y="47" font-size="12" fill="var(--text-secondary)">Same seed, same exogenous flow; base fees; 100 sessions per cell. Held-out regime never used for any choice.</text>"#,
        esc(title)
    );
    let names: Vec<String> = series.iter().map(|s| display_name(s)).collect();
    let items: Vec<(&str, &str, bool)> = series
        .iter()
        .zip(&names)
        .map(|(s, n)| (n.as_str(), colour(s), false))
        .collect();
    legend(&mut o, 24.0, 72.0, &items);
    let p = Panel {
        x0: 190.0,
        y0: 100.0,
        w: w - 190.0 - 120.0,
        h: row_h * regimes.len() as f64,
        xd: (lo - pad, hi + pad),
        yd: (0.0, 1.0),
    };
    for t in ticks(p.xd.0, p.xd.1, 6) {
        let x = p.x(t);
        let _ = write!(
            o,
            r#"<line x1="{x:.1}" x2="{x:.1}" y1="{:.1}" y2="{:.1}" stroke="{}" stroke-width="1"/><text x="{x:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)" text-anchor="middle">{}</text>"#,
            p.y0,
            p.y0 + p.h,
            if t == 0.0 {
                "var(--axis)"
            } else {
                "var(--grid)"
            },
            p.y0 + p.h + 15.0,
            fmt_tick(t)
        );
    }
    let _ = write!(
        o,
        r#"<text x="{:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)" text-anchor="middle">Δ PnL at V (ticks·lots): strategy − {}</text>"#,
        p.x0 + p.w / 2.0,
        p.y0 + p.h + 31.0,
        esc(&display_name("naive_tuned"))
    );
    for (i, (reg, held)) in regimes.iter().enumerate() {
        let yc = p.y0 + row_h * (i as f64 + 0.5);
        let _ = write!(
            o,
            r#"<text x="{:.1}" y="{:.1}" font-size="13" fill="var(--text-primary)" text-anchor="end"{}>{}</text>"#,
            p.x0 - 12.0,
            yc + 4.0,
            if *held { r#" font-weight="600""# } else { "" },
            if *held {
                format!("{reg} (held-out)")
            } else {
                reg.clone()
            }
        );
        if *held {
            let _ = write!(
                o,
                r#"<line x1="20" x2="{:.1}" y1="{:.1}" y2="{:.1}" stroke="var(--axis)" stroke-dasharray="3 3"/>"#,
                w - 20.0,
                yc - row_h / 2.0,
                yc - row_h / 2.0
            );
        }
        for (k, st) in series.iter().enumerate() {
            let (_, _, d) = cells
                .iter()
                .find(|(r, s, _)| r == reg && s == st)
                .expect("cell");
            let y = yc + (k as f64 - (series.len() as f64 - 1.0) / 2.0) * 13.0;
            let col = colour(st);
            let (x1, x2, xm) = (
                p.x(d.diff.mean - d.diff.half),
                p.x(d.diff.mean + d.diff.half),
                p.x(d.diff.mean),
            );
            let _ = write!(
                o,
                r#"<g><title>{reg} · {}: {:+.0} ± {:.0} (t {:+.2}, win {:.0}%)</title><line x1="{x1:.1}" x2="{x2:.1}" y1="{y:.1}" y2="{y:.1}" stroke="{col}" stroke-width="2" stroke-linecap="round"/><circle cx="{xm:.1}" cy="{y:.1}" r="4.5" fill="{col}" stroke="var(--surface-1)" stroke-width="2"/></g>"#,
                esc(&display_name(st)),
                d.diff.mean,
                d.diff.half,
                d.t,
                100.0 * d.win_rate
            );
            let _ = write!(
                o,
                r#"<text x="{:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)">{:+.0}</text>"#,
                p.x0 + p.w + 10.0,
                y + 4.0,
                d.diff.mean
            );
        }
    }
    o.push_str("</svg>");
    o
}

/// Whole-session path of one quantity for several strategies.
fn path_svg(
    title: &str,
    y_label: &str,
    traces: &[(&str, &[TraceStep])],
    f: fn(&TraceStep) -> f64,
    jump: usize,
) -> String {
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut t0, mut t1) = (u64::MAX, 0);
    for (_, tr) in traces {
        for s in tr.iter() {
            lo = lo.min(f(s));
            hi = hi.max(f(s));
            t0 = t0.min(s.step);
            t1 = t1.max(s.step);
        }
    }
    let pad = ((hi - lo) * 0.06).max(1.0);
    let (w, h) = (1000.0, 300.0);
    let mut o = svg_open(w, h, title, title, false);
    let _ = write!(
        o,
        r#"<text x="24" y="26" font-size="15" font-weight="600" fill="var(--text-primary)">{}</text>"#,
        esc(title)
    );
    let names: Vec<String> = traces.iter().map(|(n, _)| display_name(n)).collect();
    let items: Vec<(&str, &str, bool)> = traces
        .iter()
        .zip(&names)
        .map(|((n, _), d)| (d.as_str(), colour(n), false))
        .collect();
    legend(&mut o, 24.0, 50.0, &items);
    let p = Panel {
        x0: 70.0,
        y0: 80.0,
        w: w - 70.0 - 110.0,
        h: 170.0,
        xd: (t0 as f64, t1 as f64),
        yd: (lo.min(0.0) - pad, hi.max(0.0) + pad),
    };
    p.axes(&mut o, "step (0.1 s)", y_label, true);
    let jx = p.x(jump as f64);
    let _ = write!(
        o,
        r#"<line x1="{jx:.1}" x2="{jx:.1}" y1="{:.1}" y2="{:.1}" stroke="var(--axis)" stroke-dasharray="2 3"/><text x="{:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)">jump</text>"#,
        p.y0,
        p.y0 + p.h,
        jx + 4.0,
        p.y0 + 12.0
    );
    for (name, tr) in traces {
        // Thin to at most ~1 point per pixel.
        let stride = (tr.len() / p.w as usize).max(1);
        let pts: Vec<(f64, f64)> = tr
            .iter()
            .step_by(stride)
            .chain(tr.last())
            .map(|s| (s.step as f64, f(s)))
            .collect();
        let _ = write!(
            o,
            r#"<path d="{}" fill="none" stroke="{}" stroke-width="2" stroke-linejoin="round"><title>{}</title></path>"#,
            p.path(&pts, false),
            colour(name),
            esc(&display_name(name))
        );
        if let Some(last) = tr.last() {
            // Direct label: a swatch in the series colour, the value in text ink.
            let y = p.y(f(last));
            let _ = write!(
                o,
                r#"<circle cx="{:.1}" cy="{y:.1}" r="4" fill="{}"/><text x="{:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)">{:+.0} at close<title>{}</title></text>"#,
                p.x0 + p.w + 8.0,
                colour(name),
                p.x0 + p.w + 16.0,
                y + 4.0,
                f(last),
                esc(&display_name(name))
            );
        }
    }
    o.push_str("</svg>");
    o
}

/// Mean markout vs V at each horizon, per strategy, one panel per regime.
fn markout_svg(
    rows: &[RunResult],
    regimes: &[(String, bool)],
    series: &[&str],
    horizons: &[u64],
) -> String {
    let mean = |st: &str, reg: &str, k: usize| -> f64 {
        let xs: Vec<f64> = rows
            .iter()
            .filter(|r| r.id.fee_case == "base" && r.id.strategy == st && r.id.regime == reg)
            .map(|r| r.markout_v[k])
            .filter(|x| x.is_finite())
            .collect();
        xs.iter().sum::<f64>() / xs.len().max(1) as f64
    };
    let (mut lo, mut hi) = (0.0f64, 0.0f64);
    for (reg, _) in regimes {
        for st in series {
            for k in 0..horizons.len() {
                lo = lo.min(mean(st, reg, k));
                hi = hi.max(mean(st, reg, k));
            }
        }
    }
    let pad = (hi - lo) * 0.1;
    let n = regimes.len() as f64;
    let (w, h) = (1000.0, 300.0);
    let title =
        "Mean markout vs V per lot, 1, 10 and 50 steps after each fill (eval seeds; positive = the market maker gained)";
    let mut o = svg_open(w, h, title, title, false);
    let _ = write!(
        o,
        r#"<text x="24" y="26" font-size="15" font-weight="600" fill="var(--text-primary)">{}</text>"#,
        esc(title)
    );
    let names: Vec<String> = series.iter().map(|s| display_name(s)).collect();
    let items: Vec<(&str, &str, bool)> = series
        .iter()
        .zip(&names)
        .map(|(s, n)| (n.as_str(), colour(s), false))
        .collect();
    legend(&mut o, 24.0, 50.0, &items);
    let pw = (w - 70.0 - 20.0 - 24.0 * (n - 1.0)) / n;
    let lx = |hz: u64| (hz as f64).ln();
    for (i, (reg, held)) in regimes.iter().enumerate() {
        let p = Panel {
            x0: 64.0 + i as f64 * (pw + 24.0),
            y0: 90.0,
            w: pw,
            h: 160.0,
            xd: (lx(horizons[0]) - 0.3, lx(*horizons.last().unwrap()) + 0.3),
            yd: (lo - pad, hi + pad),
        };
        for t in ticks(p.yd.0, p.yd.1, 5) {
            let y = p.y(t);
            let _ = write!(
                o,
                r#"<line x1="{:.1}" x2="{:.1}" y1="{y:.1}" y2="{y:.1}" stroke="{}" stroke-width="1"/>"#,
                p.x0,
                p.x0 + p.w,
                if t == 0.0 {
                    "var(--axis)"
                } else {
                    "var(--grid)"
                }
            );
            if i == 0 {
                let _ = write!(
                    o,
                    r#"<text x="{:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)" text-anchor="end">{}</text>"#,
                    p.x0 - 6.0,
                    y + 4.0,
                    fmt_tick(t)
                );
            }
        }
        for &hz in horizons {
            let _ = write!(
                o,
                r#"<text x="{:.1}" y="{:.1}" font-size="11" fill="var(--text-secondary)" text-anchor="middle">{hz} step{}</text>"#,
                p.x(lx(hz)),
                p.y0 + p.h + 15.0,
                if hz == 1 { "" } else { "s" }
            );
        }
        let _ = write!(
            o,
            r#"<text x="{:.1}" y="{:.1}" font-size="12" font-weight="600" fill="var(--text-primary)">{}</text>"#,
            p.x0,
            p.y0 - 8.0,
            esc(&if *held {
                format!("{reg} (held-out)")
            } else {
                reg.clone()
            })
        );
        for st in series {
            let pts: Vec<(f64, f64)> = (0..horizons.len())
                .map(|k| (lx(horizons[k]), mean(st, reg, k)))
                .collect();
            let col = colour(st);
            let _ = write!(
                o,
                r#"<path d="{}" fill="none" stroke="{col}" stroke-width="2"/>"#,
                p.path(&pts, false)
            );
            for (k, &(x, y)) in pts.iter().enumerate() {
                let _ = write!(
                    o,
                    r#"<circle cx="{:.1}" cy="{:.1}" r="4" fill="{col}" stroke="var(--surface-1)" stroke-width="2"><title>{reg} · {} · {} steps after the fill: {y:+.2} ticks/lot</title></circle>"#,
                    p.x(x),
                    p.y(y),
                    esc(&display_name(st)),
                    horizons[k]
                );
            }
        }
    }
    o.push_str("</svg>");
    o
}

// ---------------------------------------------------------------------------
// Markdown tables → HTML (for the summary's tables)
// ---------------------------------------------------------------------------

fn inline_md(s: &str) -> String {
    let mut o = String::new();
    let mut bold = false;
    let mut code = false;
    let escaped = esc(s);
    let mut chars = escaped.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '`' => {
                o.push_str(if code { "</code>" } else { "<code>" });
                code = !code;
            }
            '*' if !code && chars.peek() == Some(&'*') => {
                chars.next();
                o.push_str(if bold { "</strong>" } else { "<strong>" });
                bold = !bold;
            }
            _ => o.push(c),
        }
    }
    if code {
        o.push_str("</code>");
    }
    if bold {
        o.push_str("</strong>");
    }
    o
}

/// The summary's markdown (headings, paragraphs, lists, tables) as HTML.
pub fn md_to_html(md: &str) -> String {
    let mut o = String::new();
    let lines: Vec<&str> = md.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i].trim_end();
        if l.starts_with('|') {
            let mut t = String::new();
            let head: Vec<&str> = l
                .trim()
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            // Pin regime + strategy (or market maker) columns while scrolling.
            let sticky = head.len() > 4
                && head[0] == "regime"
                && matches!(head[1], "strategy" | "market maker");
            let mut first = true;
            while i < lines.len() && lines[i].starts_with('|') {
                let row = lines[i].trim().trim_matches('|');
                if !row.chars().all(|c| matches!(c, '-' | '|' | ':' | ' ')) {
                    let tag = if first { "th" } else { "td" };
                    t.push_str("<tr>");
                    for cell in row.split('|') {
                        let _ = write!(t, "<{tag}>{}</{tag}>", inline_md(cell.trim()));
                    }
                    t.push_str("</tr>");
                    first = false;
                }
                i += 1;
            }
            o.push_str(&scroll_table(&t, sticky));
            o.push('\n');
            continue;
        }
        if let Some(h) = l.strip_prefix("### ") {
            let _ = writeln!(o, "<h3>{}</h3>", inline_md(h));
        } else if let Some(h) = l.strip_prefix("## ") {
            let _ = writeln!(o, "<h3>{}</h3>", inline_md(h));
        } else if l.starts_with("# ") {
            // The page has its own title.
        } else if let Some(li) = l.strip_prefix("- ") {
            let _ = writeln!(o, "<p>• {}</p>", inline_md(li));
        } else if !l.is_empty() {
            let _ = writeln!(o, "<p>{}</p>", inline_md(l));
        }
        i += 1;
    }
    o
}

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

/// Report and README glossary (kept in step with the README's).
pub const GLOSSARY: &[(&str, &str)] = &[
    ("V", "the hidden true (fundamental) value, a random walk with jumps; agents never see it"),
    ("mid", "the midpoint of the visible best bid and ask (\"market mid\")"),
    ("markout", "a fill's gain per lot after h steps: (reference − fill price) × side; negative = picked off"),
    ("adverse selection", "losing to better-informed traders: fills just before the price moves against you"),
    ("inventory skew", "shifting both quotes away from the side you are already long or short"),
    ("γ", "A–S risk aversion: how strongly inventory skews the quotes"),
    ("k", "A–S order-arrival decay: how fast fill probability falls with distance from the mid"),
    ("obligation / presence", "quote both sides (≥ 1 lot, comparable size, ≤ 6 ticks wide) on ≥ 50% of steps; presence = % of steps that qualify"),
    ("governor", "allows a toxicity pull only while presence stays ≥ 60%, counting in-flight steps as absent"),
    ("tuning vs eval seeds", "parameters chosen on seeds 0–49 only; results reported on seeds 1000–1099"),
    ("held-out regime", "heldout_flash, a flash crash never used for any choice"),
    ("paired t-stat", "t-statistic of the per-seed difference between two strategies on the same seed"),
    ("tick·lot", "PnL unit: one tick of price on one lot"),
];

pub struct Report {
    pub html: String,
    /// `(file name, standalone SVG)` for `out/img/`.
    pub images: Vec<(&'static str, String)>,
}

/// Build the report from the bench rows and summary. Re-runs (with a trace)
/// the two pre-declared sessions of the jump chart.
pub fn build(
    base: &BaseConfig,
    runs: &[RunConfig],
    rows: &[RunResult],
    summary_md: &str,
    competition: Option<&Competition>,
) -> Result<Report, String> {
    let agent = base.bench.default_agent.as_str();
    let jump_cfg = runs
        .iter()
        .find(|r| r.regime.name == "toxic")
        .ok_or("report: the toxic regime is not in bench.regimes")?;
    let seed = 1000;
    let names = ["naive_tuned", agent];
    let mut traces = Vec::new();
    for st in names {
        let out = Simulation::new(jump_cfg, st, seed, Fees::from_config(&jump_cfg.base.ledger))?
            .trace()
            .run(RunId {
                strategy: st.into(),
                regime: "toxic".into(),
                seed,
                fee_case: "base".into(),
            });
        traces.push((st, out.trace.expect("trace on")));
    }
    let v: Vec<f64> = traces[0].1.iter().map(|s| s.v).collect();
    let jump =
        find_jump(jump_cfg, &v).ok_or("report: no ≥5σ jump after warmup in toxic seed 1000")?;
    let jump_size = v[jump] - v[jump - 1];
    let tr: Vec<(&str, &[TraceStep])> = traces.iter().map(|(n, t)| (*n, t.as_slice())).collect();
    // Active window only (from Open) for the session paths.
    let open = base.sim.open_step;
    let active: Vec<Vec<TraceStep>> = traces
        .iter()
        .map(|(_, t)| t.iter().filter(|s| s.step >= open).cloned().collect())
        .collect();
    let act: Vec<(&str, &[TraceStep])> = names
        .iter()
        .copied()
        .zip(active.iter().map(|a| a.as_slice()))
        .collect();

    let regimes: Vec<(String, bool)> = runs
        .iter()
        .map(|r| (r.regime.name.clone(), r.regime.heldout))
        .collect();
    let present: Vec<&str> = ["as", agent]
        .into_iter()
        .filter(|s| rows.iter().any(|r| r.id.strategy == *s))
        .collect();
    let mk_series: Vec<&str> = ["naive_tuned", "as", agent]
        .into_iter()
        .filter(|s| rows.iter().any(|r| r.id.strategy == *s))
        .collect();

    let jump_inline = jump_svg(&tr, jump, 30, jump_size, false);
    let results_inline = results_svg(rows, &regimes, &present, false);
    let images = vec![
        ("jump.svg", jump_svg(&tr, jump, 30, jump_size, true)),
        ("results.svg", results_svg(rows, &regimes, &present, true)),
    ];

    // Obligation table (§7.1), base fees, eval seeds.
    let mut ob = String::from(
        "<tr><th>regime</th><th>strategy</th><th>runs meeting the obligation</th><th>mean presence %</th><th>min presence %</th><th>% steps failing size rule</th><th>% steps failing spread rule</th><th>% steps with a side pulled</th></tr>",
    );
    for (reg, held) in &regimes {
        for st in &mk_series {
            let g: Vec<&RunResult> = rows
                .iter()
                .filter(|r| r.id.fee_case == "base" && r.id.strategy == *st && r.id.regime == *reg)
                .collect();
            if g.is_empty() {
                continue;
            }
            let pres = Ci::of(g.iter().map(|r| r.presence_pct));
            let minp = g
                .iter()
                .map(|r| r.presence_pct)
                .fold(f64::INFINITY, f64::min);
            let m = |f: fn(&RunResult) -> f64| g.iter().map(|r| f(r)).sum::<f64>() / g.len() as f64;
            let pulled = m(|r| r.agent.pulled_pct);
            let _ = write!(
                ob,
                "<tr><td>{}</td><td>{}</td><td>{:.0}%</td><td>{:.1}</td><td>{minp:.1}</td><td>{:.2}</td><td>{:.2}</td><td>{}</td></tr>",
                if *held { format!("<strong>{reg}</strong> (held-out)") } else { reg.clone() },
                esc(&display_name(st)),
                100.0 * met_rate(&g),
                pres.mean,
                m(|r| r.size_fail_pct),
                m(|r| r.spread_fail_pct),
                if pulled.is_finite() { format!("{pulled:.1}") } else { "n/a (no toxicity layer)".into() }
            );
        }
    }
    let ob = scroll_table(&ob, true);

    // Table view of the jump window.
    let mut jt = String::from("<tr><th>step from jump</th><th>V</th><th>market mid</th>");
    for n in names {
        let d = esc(&display_name(n));
        let _ = write!(
            jt,
            "<th>{d}: bid / ask</th><th>{d}: fills (+ bought, − sold, lots@price)</th>"
        );
    }
    jt.push_str("</tr>");
    for t in jump.saturating_sub(30)..=jump + 30 {
        let s0 = &traces[0].1[t];
        let _ = write!(
            jt,
            "<tr><td>{:+}</td><td>{:.2}</td><td>{:.1}</td>",
            t as i64 - jump as i64,
            s0.v,
            s0.mark_mid
        );
        for (_, trc) in &traces {
            let s = &trc[t];
            let q = |x: Option<u64>| x.map_or("–".to_string(), |v| v.to_string());
            let fills: Vec<String> = s
                .fills
                .iter()
                .map(|(b, p, q)| format!("{}{q}@{p}", if *b { "+" } else { "−" }))
                .collect();
            let _ = write!(
                jt,
                "<td>{} / {}</td><td>{}</td>",
                q(s.bid),
                q(s.ask),
                fills.join(" ")
            );
        }
        jt.push_str("</tr>");
    }
    let jt = scroll_table(&jt, false);

    // Jump caption numbers: inventory at the window start and just before
    // the jump, and how much of the window's PnL change that inventory
    // explains when marked through the jump.
    let caption: Vec<String> = traces
        .iter()
        .map(|(n, trc)| {
            let w0 = &trc[jump.saturating_sub(30)];
            let pre = trc[jump - 1].inventory;
            let w1 = &trc[(jump + 30).min(trc.len() - 1)];
            let dp = w1.pnl_v - w0.pnl_v;
            let carried = pre as f64 * jump_size;
            let bought_after: i64 = trc[jump..=(jump + 30).min(trc.len() - 1)]
                .iter()
                .flat_map(|s| s.fills.iter())
                .map(|&(b, _, q)| if b { q as i64 } else { -(q as i64) })
                .sum();
            let flow = if bought_after > 0 {
                format!("then bought a net {bought_after} lots on the way down")
            } else if bought_after < 0 {
                format!("then sold a net {} lots on the way down", -bought_after)
            } else {
                "then traded flat".to_string()
            };
            if pre == 0 {
                return format!(
                    "<strong>{}</strong> starts the window with {:+} lots and holds none into the \
                     jump, so the move costs it nothing directly; it {flow} (inventory {:+} → {:+}), \
                     and its PnL at V changes by {dp:+.0} over the window.",
                    html_name_id(n),
                    w0.inventory,
                    w0.inventory,
                    w1.inventory
                );
            }
            format!(
                "<strong>{}</strong> starts the window with {:+} lots and holds {pre:+} into the \
                 jump. Marked through the {:+.1}-tick move, that inventory costs ≈ {pre:+} × {:.1} = \
                 {carried:+.0} of its {dp:+.0} change in PnL at V over the window; it {flow} \
                 (inventory {:+} at the window start → {pre:+} at the jump → {:+} at the end).",
                html_name_id(n),
                w0.inventory,
                jump_size,
                jump_size.abs(),
                w0.inventory,
                w1.inventory
            )
        })
        .collect();

    let glossary = GLOSSARY
        .iter()
        .map(|(t, d)| format!("<dt>{t}</dt><dd>{d}</dd>"))
        .collect::<String>();
    let strategies = mk_series
        .iter()
        .map(|s| html_name_id(s))
        .collect::<Vec<_>>()
        .join("; ");
    let comp_html = match competition {
        Some(c) => {
            let md = competition_md(c);
            // Drop the document title and the "generated" line; keep the rest.
            let body = md
                .lines()
                .skip_while(|l| !l.starts_with("MM = market maker"))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "<p>Added in the final round, after the agent was selected, as a late robustness \
                 check; nothing was tuned on it. Computed by <code>make bench-full</code> \
                 (also in <code>docs/RESULTS_COMPETITION.md</code>).</p>{}",
                md_to_html(&body)
            )
        }
        None => "<p class=\"note\">Computed only by <code>make bench-full</code> (1,000 extra \
                 sessions); this <code>make run</code> report omits it. The committed \
                 <code>docs/report.html</code> includes it, as does \
                 <code>docs/RESULTS_COMPETITION.md</code>.</p>"
            .to_string(),
    };

    let mut html = String::new();
    let _ = write!(
        html,
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>yubi-mm bench report</title><style>{PAGE_CSS}</style></head><body class=\"viz-root\"><main>"
    );
    let _ = write!(
        html,
        "<h1>yubi-mm bench report</h1><p class=\"note\">Written by <code>yubi-mm bench</code> from the same runs as <code>results.csv</code> and <code>summary.md</code> (eval seeds {}–{}, base fees). Self-contained: inline SVG, no scripts. Hover a mark for its value; wide tables scroll sideways with the regime and strategy columns pinned.</p><p>A market maker (MM) quotes both sides of the book. Strategies shown: {strategies}. The submitted agent is {}; the baseline for paired comparisons is {}.</p>\
         <h2>Glossary</h2><dl class=\"gloss\">{glossary}</dl>",
        base.bench.eval_seed_start,
        base.bench.eval_seed_start + base.bench.n_eval - 1,
        html_name_id(agent),
        html_name_id("naive_tuned"),
    );
    let _ = write!(
        html,
        "<h2>Anatomy of a jump</h2><p>Chosen by the rule declared in spec §8 before this report existed: eval seed 1000 of the toxic regime, the <strong>first</strong> step after the longest possible warmup (step {}) where |ΔV| ≥ 5σ√dt = {:.2} ticks. Found at step {jump} (ΔV {jump_size:+.1} ticks). Both runs share the seed, so V and every exogenous trader's random stream are identical; the book differs because each MM's quotes change what the others trade against.</p><figure>{jump_inline}<figcaption><p>{}</p><p>Step lines are each MM's best resting bid and ask, each held for its whole step; gaps are steps with that side out of the book (pulled, filled, or a replacement in flight). The mid is the visible book's, which the MM sees; V is hidden from it.</p></figcaption></figure><details><summary>Table view: the 61 steps</summary>{jt}</details>",
        base.sim.open_step + base.sim.warmup_max_steps,
        5.0 * jump_cfg.regime.fundamental.sigma * base.sim.dt.sqrt(),
        caption.join("</p><p>")
    );
    let _ = write!(
        html,
        "<h2>The same two sessions, end to end</h2>{}{}<p class=\"note\">Toxic regime, eval seed 1000, from the open (step {open}). The dashed line marks the jump above.</p>",
        path_svg("PnL at true value V (cash + inventory × V, ticks·lots)", "PnL at V", &act, |s| s.pnl_v, jump),
        path_svg("Inventory (lots)", "lots", &act, |s| s.inventory as f64, jump)
    );
    let _ = write!(
        html,
        "<h2>Results</h2><figure>{results_inline}<figcaption>Paired by seed against the tuned naive baseline; whiskers are 95% t-intervals of the paired difference. Exact values in the tables below.</figcaption></figure><h3>Markouts</h3>{}<p class=\"note\">Mean over fills whose horizon matured before close, then over sessions. Against V the curves are nearly flat: V is a martingale (plus drift in trending), so a fill's markout against V is almost fully known at the fill; the level, not the slope, is the adverse-selection signal. Table view: the markout columns of the summary tables below.</p>",
        markout_svg(rows, &regimes, &mk_series, &base.sim.markout_horizons)
    );
    let _ = write!(
        html,
        "<h2>Obligation (MiFID II RTS 8-style, §7.1)</h2><p>Both sides present with ≥ 1 lot, comparable size (min ≥ 0.5 × max), own spread ≤ {} ticks, on ≥ {:.0}% of measured steps; a regime is FAILING if fewer than {:.0}% of its runs meet it.</p>{ob}",
        base.obligation.max_spread_ticks,
        100.0 * base.obligation.min_presence,
        100.0 * base.obligation.min_met_rate
    );
    let _ = write!(
        html,
        "<h2>Competing market makers (late robustness check)</h2>{comp_html}"
    );
    let _ = write!(html, "<h2>Full summary</h2>{}", md_to_html(summary_md));
    html.push_str("</main></body></html>\n");
    Ok(Report { html, images })
}
