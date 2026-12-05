//! Replay (spec §9, M10): a recorded command stream rebuilds a fresh engine
//! with identical events; recording does not change the run; the text
//! format round-trips every command; tampering is detected.

use proptest::prelude::*;
use std::path::PathBuf;
use yubi_mm::config::{regime_path, RunConfig};
use yubi_mm::engine::{
    AccountId, Command, EngineParams, MarketStatus, OrderId, OrderKind, OrderRequest,
    SequencedCommand, Side, StpMode, TimeInForce,
};
use yubi_mm::ledger::Fees;
use yubi_mm::metrics::RunId;
use yubi_mm::replay::{decode_command, encode_command, parse_cmds, replay, verify, Recording};
use yubi_mm::sim::Simulation;

fn load(regime: &str) -> RunConfig {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("configs");
    RunConfig::load(&dir.join("base.toml"), &regime_path(&dir, regime)).unwrap()
}

fn id(strategy: &str, regime: &str, seed: u64) -> RunId {
    RunId {
        strategy: strategy.into(),
        regime: regime.into(),
        seed,
        fee_case: "base".into(),
    }
}

/// Record one session; returns the CSV row and the `.cmds` text.
fn recorded(strategy: &str, regime: &str, seed: u64) -> (String, Recording, String) {
    let cfg = load(regime);
    let fees = Fees::from_config(&cfg.base.ledger);
    let out = Simulation::new(&cfg, strategy, seed, fees)
        .unwrap()
        .record()
        .run(id(strategy, regime, seed));
    let rec = out.recording.expect("recording on");
    let text = rec.to_text(
        &format!("strategy={strategy} regime={regime} seed={seed}"),
        &EngineParams::from_config(&cfg.base.engine),
    );
    (out.result.csv_row(), rec, text)
}

#[test]
fn recorded_sessions_replay_to_identical_events() {
    for (strategy, regime, seed) in [
        ("as_tox_gov", "toxic", 1000),
        ("naive_tuned", "calm", 1001),
        ("as", "volatile", 1002),
        ("as_tox_logreg", "trending", 1003),
        ("as_tox_gov", "heldout_flash", 1004),
    ] {
        let (_, rec, text) = recorded(strategy, regime, seed);
        assert!(rec.commands.len() > 5_000, "{strategy}/{regime}");
        let file = parse_cmds(&text).unwrap();
        // The text round-trips every command exactly.
        assert_eq!(file.commands, rec.commands, "{strategy}/{regime}");
        let d = verify(&file).unwrap_or_else(|e| panic!("{strategy}/{regime}: {e}"));
        assert_eq!(d, rec.digest);
        assert!(d.count >= rec.commands.len() as u64);
    }
}

#[test]
fn recording_does_not_change_the_run_and_is_deterministic() {
    let cfg = load("toxic");
    let fees = Fees::from_config(&cfg.base.ledger);
    let plain = Simulation::new(&cfg, "as_tox_gov", 1005, fees)
        .unwrap()
        .run(id("as_tox_gov", "toxic", 1005));
    assert!(plain.recording.is_none());
    let (row_a, _, text_a) = recorded("as_tox_gov", "toxic", 1005);
    let (row_b, _, text_b) = recorded("as_tox_gov", "toxic", 1005);
    assert_eq!(plain.result.csv_row(), row_a);
    assert_eq!(row_a, row_b);
    assert_eq!(text_a, text_b);
}

#[test]
fn tampering_is_detected() {
    let (_, _, text) = recorded("as", "calm", 1006);
    let lines: Vec<&str> = text.lines().collect();
    // Change the account of one Place in the middle of the session. Every
    // Place ends in a disposition (Accepted / Rejected / Expired) that echoes
    // the account, so this must reach the events. (Not the quantity: a
    // post-only order rejected for crossing has no qty in its event, so a
    // quantity edit there leaves the events, correctly, identical.)
    let i = (lines.len() / 2..lines.len())
        .find(|&i| lines[i].contains(" P ") && lines[i].contains(" L "))
        .unwrap();
    let mut f: Vec<String> = lines[i].split(' ').map(String::from).collect();
    f[3] = (f[3].parse::<u32>().unwrap() + 1000).to_string();
    let mut tampered: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    tampered[i] = f.join(" ");
    let err = verify(&parse_cmds(&tampered.join("\n")).unwrap()).unwrap_err();
    assert!(err.contains("diverged"), "{err}");

    // Dropping a command is detected too.
    let mut dropped: Vec<&str> = lines.clone();
    dropped.remove(i);
    assert!(verify(&parse_cmds(&dropped.join("\n")).unwrap()).is_err());

    // Out-of-order sequence numbers are refused before the engine sees them.
    let mut swapped: Vec<&str> = lines.clone();
    swapped.swap(i, i + 1);
    let err = replay(&parse_cmds(&swapped.join("\n")).unwrap()).unwrap_err();
    assert!(err.contains("not increasing"), "{err}");

    // A file without the magic line or the engine header is refused.
    assert!(parse_cmds(&lines[1..].join("\n")).is_err());
    let no_engine: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !l.starts_with("# engine"))
        .collect();
    assert!(parse_cmds(&no_engine.join("\n")).is_err());
}

fn command() -> impl Strategy<Value = Command> {
    let side = prop_oneof![Just(Side::Buy), Just(Side::Sell)];
    let place = (
        any::<u64>(),
        any::<u32>(),
        side,
        prop_oneof![Just(OrderKind::Limit), Just(OrderKind::Market)],
        proptest::option::of(any::<u64>()),
        any::<u64>(),
        prop_oneof![
            Just(TimeInForce::Gtc),
            Just(TimeInForce::Ioc),
            Just(TimeInForce::Fok)
        ],
        any::<bool>(),
        prop_oneof![
            Just(StpMode::CancelTaker),
            Just(StpMode::CancelMaker),
            Just(StpMode::CancelBoth)
        ],
    )
        .prop_map(|(r, a, side, kind, price, qty, tif, post_only, stp)| {
            Command::Place(OrderRequest {
                request_id: r,
                account: AccountId(a),
                side,
                kind,
                price,
                qty,
                tif,
                post_only,
                stp,
            })
        });
    prop_oneof![
        place,
        (any::<u32>(), any::<u64>()).prop_map(|(a, o)| Command::Cancel {
            account: AccountId(a),
            order_id: OrderId(o)
        }),
        (any::<u32>(), any::<u64>(), any::<u64>()).prop_map(|(a, o, q)| Command::ReduceQty {
            account: AccountId(a),
            order_id: OrderId(o),
            new_qty: q
        }),
        (
            any::<u64>(),
            any::<u32>(),
            any::<u64>(),
            any::<u64>(),
            any::<u64>()
        )
            .prop_map(|(r, a, o, p, q)| Command::Replace {
                request_id: r,
                account: AccountId(a),
                order_id: OrderId(o),
                price: p,
                qty: q
            }),
        prop_oneof![
            Just(MarketStatus::PreOpen),
            Just(MarketStatus::PostOnly),
            Just(MarketStatus::Open),
            Just(MarketStatus::Closed)
        ]
        .prop_map(Command::SetStatus),
    ]
}

proptest! {
    #[test]
    fn every_command_round_trips_through_text(seq in any::<u64>(), cmd in command()) {
        let sc = SequencedCommand { seq, cmd };
        let line = encode_command(&sc);
        prop_assert!(!line.contains('\n') && !line.starts_with('#'));
        prop_assert_eq!(decode_command(&line).unwrap(), sc);
    }

    #[test]
    fn garbage_lines_are_errors_not_panics(line in "[ -~]{0,60}") {
        let _ = decode_command(&line);
    }
}
