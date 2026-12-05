//! Golden test (spec §11): a fixed, hand-written command stream
//! (`tests/golden/basic.cmds`) replayed on a fresh engine gives exactly the
//! checked-in events (`tests/golden/basic.events`, one canonical line per
//! event, see `replay::encode_event`).
//!
//! Deviation from the spec's "events JSON": the canonical text encoding is
//! used instead, to avoid a JSON dependency; it is just as reviewable. The
//! expected file was generated once, reviewed line by line against the
//! engine rules (§3) and checked in; any engine change that alters an event
//! fails this test. To regenerate deliberately: `UPDATE_GOLDEN=1 cargo test
//! --test golden`, then review the diff.

use std::path::PathBuf;
use yubi_mm::replay::{encode_event, parse_cmds, replay};

#[test]
fn fixed_stream_gives_the_checked_in_events() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let file = parse_cmds(&std::fs::read_to_string(dir.join("basic.cmds")).unwrap()).unwrap();
    let (events, _) = replay(&file).unwrap();
    let got: String = events.iter().map(|e| encode_event(e) + "\n").collect();
    let path = dir.join("basic.events");
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &got).unwrap();
    }
    let want = std::fs::read_to_string(&path).expect("tests/golden/basic.events");
    assert_eq!(
        got, want,
        "engine events changed for the golden stream (review, then UPDATE_GOLDEN=1)"
    );
}
