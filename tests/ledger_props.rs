//! Ledger properties (spec §6): global conservation, reconciliation against
//! the fill log, exact fees recomputed from the fill log, takers never
//! rebated, zero-sum mark-to-market. Checked against an independent model,
//! and with fills produced by the real engine.

use proptest::prelude::*;
use std::collections::BTreeMap;
use yubi_mm::config::{BaseConfig, CASH_SCALE};
use yubi_mm::engine::*;
use yubi_mm::ledger::{Fees, Ledger, EXCHANGE};

// ---------------------------------------------------------------------------
// Generators
// ---------------------------------------------------------------------------

/// Any valid schedule: taker in [0, 5 bp], maker in [−taker, 5 bp].
fn fees() -> impl Strategy<Value = Fees> {
    (0i32..=50)
        .prop_flat_map(|t| (-t..=50, Just(t)))
        .prop_map(|(m, t)| Fees::new(m, t).unwrap())
}

#[derive(Debug, Clone, Copy)]
struct F {
    maker: u32,
    taker: u32,
    side: Side,
    price: Price,
    qty: Qty,
}

fn fill() -> impl Strategy<Value = F> {
    (
        0u32..5,
        1u32..5,
        prop_oneof![Just(Side::Buy), Just(Side::Sell)],
        1u64..=20_000,
        1u64..=1_000,
    )
        .prop_map(|(maker, d, side, price, qty)| F {
            maker,
            taker: (maker + d) % 5, // never equal to maker
            side,
            price,
            qty,
        })
}

fn book(l: &mut Ledger, fills: &[F]) {
    for (n, f) in fills.iter().enumerate() {
        l.apply_fill(
            FillId {
                seq: n as u64,
                n: 0,
            },
            AccountId(f.maker),
            AccountId(f.taker),
            f.side,
            f.price,
            f.qty,
        );
    }
}

// ---------------------------------------------------------------------------
// Independent model: a second, deliberately plain implementation
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct M {
    cash: i128,
    inv: i64,
    fees: i128,
}

fn model(fees: Fees, fills: &[F]) -> BTreeMap<u32, M> {
    let mut m: BTreeMap<u32, M> = BTreeMap::new();
    for f in fills {
        // Notional in ticks·lots; 1 tenth-bp of it is notional / 100_000
        // tick·lot = notional cash units.
        let notional = f.price as i128 * f.qty as i128;
        let maker_fee = notional * fees.maker_tenth_bps as i128;
        let taker_fee = notional * fees.taker_tenth_bps as i128;
        let (buyer, bfee, seller, sfee) = match f.side {
            Side::Buy => (f.taker, taker_fee, f.maker, maker_fee),
            Side::Sell => (f.maker, maker_fee, f.taker, taker_fee),
        };
        let b = m.entry(buyer).or_default();
        b.cash -= notional * CASH_SCALE + bfee;
        b.inv += f.qty as i64;
        b.fees += bfee;
        let s = m.entry(seller).or_default();
        s.cash += notional * CASH_SCALE - sfee;
        s.inv -= f.qty as i64;
        s.fees += sfee;
    }
    m
}

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// Conservation and reconciliation after every fill, and agreement with
    /// the independent model.
    #[test]
    fn conservation_and_reconciliation(fees in fees(), fills in prop::collection::vec(fill(), 0..200)) {
        let mut l = Ledger::new(fees);
        for (i, f) in fills.iter().enumerate() {
            book(&mut l, std::slice::from_ref(f));
            // Σ inventory = 0, Σ cash = 0 (EXCHANGE included), every account
            // equals its recomputation from the fill log, EXCHANGE = Σ fees.
            if let Err(e) = l.check_conservation().and_then(|_| l.check_invariants()) {
                panic!("after fill {i}: {e}");
            }
        }
        let m = model(fees, &fills);
        for (id, want) in &m {
            let a = l.account(AccountId(*id));
            prop_assert_eq!((a.cash, a.inventory, a.fees_paid), (want.cash, want.inv, want.fees), "account {}", id);
        }
        let total_fees: i128 = m.values().map(|a| a.fees).sum();
        prop_assert_eq!(l.account(EXCHANGE).cash, total_fees);
    }

    /// Fees are recomputed exactly from the fill log: each account's
    /// fees_paid equals Σ price·qty·f over its fills, f by its role on that
    /// fill. Takers are never rebated.
    #[test]
    fn fees_recomputed_exactly_from_fill_log(fees in fees(), fills in prop::collection::vec(fill(), 0..200)) {
        let mut l = Ledger::new(fees);
        book(&mut l, &fills);
        let mut want: BTreeMap<AccountId, i128> = BTreeMap::new();
        for f in l.fill_log() {
            let n = f.price as i128 * f.qty as i128;
            *want.entry(f.maker).or_default() += n * fees.maker_tenth_bps as i128;
            *want.entry(f.taker).or_default() += n * fees.taker_tenth_bps as i128;
            prop_assert!(f.taker_fee >= 0, "taker rebated: {:?}", f);
        }
        for (id, w) in want {
            prop_assert_eq!(l.account(id).fees_paid, w, "{:?}", id);
        }
    }

    /// No rounding: fees are additive. Splitting one trade into many fills
    /// costs exactly the same fee as booking it whole (any per-fill rounding
    /// would break this).
    #[test]
    fn fees_are_additive_across_fills(fees in fees(), price in 1u64..=20_000, parts in prop::collection::vec(1u64..=50, 1..40)) {
        let total: u64 = parts.iter().sum();
        let split: Vec<F> = parts.iter().map(|&q| F { maker: 0, taker: 1, side: Side::Buy, price, qty: q }).collect();
        let whole = [F { maker: 0, taker: 1, side: Side::Buy, price, qty: total }];
        let (mut a, mut b) = (Ledger::new(fees), Ledger::new(fees));
        book(&mut a, &split);
        book(&mut b, &whole);
        for id in [AccountId(0), AccountId(1), EXCHANGE] {
            prop_assert_eq!(a.account(id).cash, b.account(id).cash);
            prop_assert_eq!(a.account(id).fees_paid, b.account(id).fees_paid);
        }
        // And it equals the textbook formula in bps, as an exact rational:
        // fee [tick·lot] = notional · bps / 10_000, bps = tenth_bps / 10.
        let notional = price as i128 * total as i128;
        prop_assert_eq!(
            b.account(AccountId(1)).fees_paid * 10 * 10_000,
            notional * fees.taker_tenth_bps as i128 * CASH_SCALE
        );
    }

    /// Mark-to-market is zero-sum at any mid, because cash and inventory are.
    #[test]
    fn mtm_is_zero_sum(fees in fees(), fills in prop::collection::vec(fill(), 0..100), mid_x2 in 2u64..=40_000) {
        let mut l = Ledger::new(fees);
        book(&mut l, &fills);
        let total: i128 = l.accounts().map(|(id, _)| l.mtm_x2(id, mid_x2)).sum();
        prop_assert_eq!(total, 0);
    }

    /// End to end with the real engine: fills from random crossing orders keep
    /// every ledger invariant, and each account's inventory equals its net
    /// filled quantity counted straight from the events.
    #[test]
    fn engine_fills_keep_ledger_invariants(
        fees in fees(),
        orders in prop::collection::vec((0u32..4, prop_oneof![Just(Side::Buy), Just(Side::Sell)], -6i64..=6, 1u64..=10, any::<bool>()), 1..300),
    ) {
        let mut e = Engine::new(EngineParams {
            initial_reference: 10_000,
            collar_ticks: 50,
            compaction: Compaction { min_tombstones: 32, ratio_pct: 50 },
        });
        e.apply(&SequencedCommand { seq: 0, cmd: Command::SetStatus(MarketStatus::Open) });
        let mut l = Ledger::new(fees);
        let mut net: BTreeMap<AccountId, i64> = BTreeMap::new();
        for (i, (acct, side, off, qty, market)) in orders.into_iter().enumerate() {
            let r = e.reference_price();
            let req = if market {
                OrderRequest::market(AccountId(acct), side, qty)
            } else {
                OrderRequest::limit(AccountId(acct), side, (r as i64 + off) as Price, qty)
            }
            .stp(StpMode::CancelMaker)
            .req(i as u64);
            let ev = e.apply(&SequencedCommand { seq: i as u64 + 1, cmd: Command::Place(req) });
            for x in &ev {
                if let Event::Fill { maker_account, taker_account, taker_side, qty, .. } = *x {
                    let s = if taker_side == Side::Buy { 1 } else { -1 } * qty as i64;
                    *net.entry(taker_account).or_default() += s;
                    *net.entry(maker_account).or_default() -= s;
                }
            }
            l.apply_events(&ev);
            if let Err(err) = l.check_conservation().and_then(|_| l.check_invariants()) {
                panic!("after order {i}: {err}");
            }
        }
        for (id, n) in net {
            prop_assert_eq!(l.account(id).inventory, n, "{:?}", id);
        }
    }
}

// ---------------------------------------------------------------------------
// Worked examples and guards
// ---------------------------------------------------------------------------

#[test]
fn worked_example_base_fees() {
    // Base case: maker 0 bp, taker 2 bp. Taker buys 1 lot at 10_000 ticks from
    // a maker: notional 10_000 tick·lot, taker fee 2 bp = 2 tick·lot.
    let base = BaseConfig::load(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/configs/base.toml"
    )))
    .unwrap();
    let mut l = Ledger::new(Fees::from_config(&base.ledger));
    let (maker, taker) = (AccountId(1), AccountId(2));
    l.apply_fill(FillId { seq: 1, n: 0 }, maker, taker, Side::Buy, 10_000, 1);
    assert_eq!(l.account(taker).cash, -(10_000 + 2) * CASH_SCALE);
    assert_eq!(l.account(taker).fees_paid, 2 * CASH_SCALE);
    assert_eq!(l.account(maker).cash, 10_000 * CASH_SCALE);
    assert_eq!(l.account(EXCHANGE).cash, 2 * CASH_SCALE);
    assert_eq!(
        (l.account(taker).inventory, l.account(maker).inventory),
        (1, -1)
    );
    // MTM at mid 10_000: taker is down exactly the fee.
    assert_eq!(l.mtm_ticks(taker, 20_000), -2.0);
    l.check_invariants().unwrap();
}

#[test]
fn worked_example_half_bp_rebate_is_exact() {
    // Fee case: maker −0.5 bp. 3 lots at 10_001: notional 30_003 tick·lot,
    // rebate 1.50015 tick·lot: not representable in whole tick·lot or in
    // 1e-4 units, exact in 1e-5 units.
    let mut l = Ledger::new(Fees::new(-5, 20).unwrap());
    let (maker, taker) = (AccountId(1), AccountId(2));
    l.apply_fill(FillId { seq: 1, n: 0 }, maker, taker, Side::Sell, 10_001, 3);
    assert_eq!(l.account(maker).fees_paid, -150_015);
    assert_eq!(l.account(maker).cash, -(30_003 * CASH_SCALE) + 150_015);
    assert_eq!(l.account(taker).fees_paid, 600_060);
    assert_eq!(l.account(EXCHANGE).cash, 600_060 - 150_015);
    l.check_invariants().unwrap();
}

#[test]
fn invalid_fee_schedules_are_refused() {
    assert!(Fees::new(0, -1).is_err(), "taker rebate");
    assert!(Fees::new(-21, 20).is_err(), "exchange pays out net");
    assert!(Fees::new(-20, 20).is_ok());
}

#[test]
#[should_panic(expected = "no self-fills")]
fn self_fill_is_an_invariant_violation() {
    let mut l = Ledger::new(Fees::new(0, 20).unwrap());
    l.apply_fill(
        FillId { seq: 1, n: 0 },
        AccountId(1),
        AccountId(1),
        Side::Buy,
        100,
        1,
    );
}

#[test]
#[should_panic(expected = "EXCHANGE never trades")]
fn exchange_account_cannot_trade() {
    let mut l = Ledger::new(Fees::new(0, 20).unwrap());
    l.apply_fill(
        FillId { seq: 1, n: 0 },
        EXCHANGE,
        AccountId(1),
        Side::Buy,
        100,
        1,
    );
}
