//! Ledger (spec §6): cash, inventory and fees per account. Integer-only.
//!
//! Units:
//! * `inventory`: lots (`i64`);
//! * `cash`, `fees_paid`: `1 / CASH_SCALE` tick·lot (`i128`), `CASH_SCALE = 100_000`;
//! * fees: whole **tenth-bps** `f` (`i32`, negative = rebate).
//!
//! For a fill of `qty` lots at `price` ticks the notional is `n = price·qty`
//! tick·lot, i.e. `n·CASH_SCALE` cash units. The fee is `n·f/100_000` tick·lot
//! (`f/10` bps = `f/100_000` of notional), which is **exactly `n·f` cash units**.
//! There is no rounding anywhere, so fees are additive across fills.
//!
//! Per fill: the buyer's cash changes by `−n·CASH_SCALE − fee_buyer` and the
//! seller's by `+n·CASH_SCALE − fee_seller`; all fees go to [`EXCHANGE`].
//! Everyone starts at zero, so cash and inventory each sum to zero over all
//! accounts (EXCHANGE included) at all times.
//!
//! All arithmetic is checked: an overflow is an invariant violation and panics
//! (the B12 lesson: never let saturation hide an accounting bug).

use crate::config::{LedgerConfig, CASH_SCALE};
use crate::engine::{AccountId, Event, FillId, Price, Qty, Side};
use std::collections::BTreeMap;
use std::fmt;

/// Receives every fee. Reserved: no trader may use this id.
pub const EXCHANGE: AccountId = AccountId(u32::MAX);

/// Tenth-bps per unit: a fee of `f` tenth-bps is `f / FEE_DENOM` of notional.
pub const FEE_DENOM: i128 = 100_000;

// The exactness argument above needs one cash unit per tenth-bp of notional.
const _: () = assert!(CASH_SCALE == FEE_DENOM);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Account {
    /// `1/CASH_SCALE` tick·lot.
    pub cash: i128,
    /// Lots; positive = long.
    pub inventory: i64,
    /// Net fees paid (`1/CASH_SCALE` tick·lot); negative = net rebate received.
    pub fees_paid: i128,
    pub fills: u64,
    /// Lots traded as maker and as taker.
    pub maker_qty: u64,
    pub taker_qty: u64,
}

/// One fill as booked, with the fees actually charged. The fill log is the
/// ledger's source of truth for reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerFill {
    pub fill_id: FillId,
    pub price: Price,
    pub qty: Qty,
    pub maker: AccountId,
    pub taker: AccountId,
    pub taker_side: Side,
    /// Cash units; negative = rebate.
    pub maker_fee: i128,
    /// Cash units; never negative.
    pub taker_fee: i128,
}

impl LedgerFill {
    pub fn buyer(&self) -> AccountId {
        match self.taker_side {
            Side::Buy => self.taker,
            Side::Sell => self.maker,
        }
    }
    pub fn seller(&self) -> AccountId {
        match self.taker_side {
            Side::Buy => self.maker,
            Side::Sell => self.taker,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerViolation(pub String);

impl fmt::Display for LedgerViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ledger invariant violated: {}", self.0)
    }
}

impl std::error::Error for LedgerViolation {}

/// Fee schedule in tenth-bps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fees {
    pub maker_tenth_bps: i32,
    pub taker_tenth_bps: i32,
}

impl Fees {
    /// Same rules as config validation: takers never get a rebate and the
    /// exchange never pays out net.
    pub fn new(maker_tenth_bps: i32, taker_tenth_bps: i32) -> Result<Self, String> {
        if taker_tenth_bps < 0 {
            return Err(format!("taker fee {taker_tenth_bps} tenth-bps < 0"));
        }
        if (maker_tenth_bps as i64) + (taker_tenth_bps as i64) < 0 {
            return Err(format!(
                "maker {maker_tenth_bps} + taker {taker_tenth_bps} tenth-bps < 0"
            ));
        }
        Ok(Fees {
            maker_tenth_bps,
            taker_tenth_bps,
        })
    }

    pub fn from_config(c: &LedgerConfig) -> Self {
        Fees::new(c.maker_tenth_bps(), c.taker_tenth_bps()).expect("validated in config")
    }

    /// Fee in cash units on `notional` tick·lot at `tenth_bps`: exact.
    pub fn fee(notional: i128, tenth_bps: i32) -> i128 {
        notional
            .checked_mul(tenth_bps as i128)
            .expect("invariant: fee fits in i128")
    }
}

#[derive(Debug, Clone)]
pub struct Ledger {
    fees: Fees,
    accounts: BTreeMap<AccountId, Account>,
    log: Vec<LedgerFill>,
    /// Running Σ of all fees charged (cash units), for the cheap check.
    total_fees: i128,
}

fn add(a: i128, b: i128) -> i128 {
    a.checked_add(b).expect("invariant: cash fits in i128")
}

impl Ledger {
    pub fn new(fees: Fees) -> Self {
        let mut accounts = BTreeMap::new();
        accounts.insert(EXCHANGE, Account::default());
        Ledger {
            fees,
            accounts,
            log: Vec::new(),
            total_fees: 0,
        }
    }

    pub fn fees(&self) -> Fees {
        self.fees
    }

    /// The account (all zeros if it has never traded).
    pub fn account(&self, id: AccountId) -> Account {
        self.accounts.get(&id).copied().unwrap_or_default()
    }

    /// All accounts that have traded, plus EXCHANGE, in id order.
    pub fn accounts(&self) -> impl Iterator<Item = (AccountId, &Account)> {
        self.accounts.iter().map(|(k, v)| (*k, v))
    }

    pub fn fill_log(&self) -> &[LedgerFill] {
        &self.log
    }

    /// Book every `Fill` in an engine event batch; other events are ignored.
    pub fn apply_events(&mut self, events: &[Event]) {
        for e in events {
            if let Event::Fill {
                fill_id,
                maker_account,
                taker_account,
                taker_side,
                price,
                qty,
                ..
            } = *e
            {
                self.apply_fill(
                    fill_id,
                    maker_account,
                    taker_account,
                    taker_side,
                    price,
                    qty,
                );
            }
        }
    }

    /// Book one fill and return the record.
    pub fn apply_fill(
        &mut self,
        fill_id: FillId,
        maker: AccountId,
        taker: AccountId,
        taker_side: Side,
        price: Price,
        qty: Qty,
    ) -> LedgerFill {
        assert!(
            maker != EXCHANGE && taker != EXCHANGE,
            "invariant: EXCHANGE never trades"
        );
        assert!(price > 0 && qty > 0, "invariant: fills are positive");
        // The engine's STP never lets an account trade with itself; booking
        // one would charge the maker fee on both legs.
        assert!(maker != taker, "invariant: no self-fills (engine STP)");
        let notional = (price as i128)
            .checked_mul(qty as i128)
            .expect("invariant: notional fits");
        let f = LedgerFill {
            fill_id,
            price,
            qty,
            maker,
            taker,
            taker_side,
            maker_fee: Fees::fee(notional, self.fees.maker_tenth_bps),
            taker_fee: Fees::fee(notional, self.fees.taker_tenth_bps),
        };
        debug_assert!(f.taker_fee >= 0);
        let gross = notional
            .checked_mul(CASH_SCALE)
            .expect("invariant: notional fits in cash units");
        let lots = i64::try_from(qty).expect("invariant: qty fits in i64");

        let (buyer, seller) = (f.buyer(), f.seller());
        let fee_of = |id: AccountId| {
            if id == maker {
                f.maker_fee
            } else {
                f.taker_fee
            }
        };
        let (buyer_fee, seller_fee) = (fee_of(buyer), fee_of(seller));

        let b = self.accounts.entry(buyer).or_default();
        b.cash = add(add(b.cash, -gross), -buyer_fee);
        b.inventory = b
            .inventory
            .checked_add(lots)
            .expect("invariant: inventory fits");
        b.fees_paid = add(b.fees_paid, buyer_fee);

        let s = self.accounts.entry(seller).or_default();
        s.cash = add(add(s.cash, gross), -seller_fee);
        s.inventory = s
            .inventory
            .checked_sub(lots)
            .expect("invariant: inventory fits");
        s.fees_paid = add(s.fees_paid, seller_fee);

        let x = self.accounts.get_mut(&EXCHANGE).expect("EXCHANGE exists");
        x.cash = add(x.cash, add(f.maker_fee, f.taker_fee));
        self.total_fees = add(self.total_fees, add(f.maker_fee, f.taker_fee));

        for (id, is_maker) in [(maker, true), (taker, false)] {
            let a = self.accounts.get_mut(&id).expect("booked above");
            a.fills += 1;
            if is_maker {
                a.maker_qty += qty;
            } else {
                a.taker_qty += qty;
            }
        }
        self.log.push(f);
        f
    }

    /// Mark-to-market at `mid_x2 = 2·mid` ticks (e.g. `best_bid + best_ask`),
    /// in units of `1/(2·CASH_SCALE)` tick·lot:
    /// `mtm_x2 = 2·cash + inventory·mid_x2·CASH_SCALE`.
    pub fn mtm_x2(&self, id: AccountId, mid_x2: u64) -> i128 {
        let a = self.account(id);
        let inv_value = (a.inventory as i128)
            .checked_mul(mid_x2 as i128)
            .and_then(|v| v.checked_mul(CASH_SCALE))
            .expect("invariant: MTM fits");
        add(
            a.cash.checked_mul(2).expect("invariant: MTM fits"),
            inv_value,
        )
    }

    /// `mtm_x2` in tick·lot, for reporting only (the one place floats appear,
    /// at the boundary to metrics).
    pub fn mtm_ticks(&self, id: AccountId, mid_x2: u64) -> f64 {
        self.mtm_x2(id, mid_x2) as f64 / (2 * CASH_SCALE) as f64
    }

    /// Recompute an account from the fill log alone (independent of the
    /// running totals).
    pub fn recompute(&self, id: AccountId) -> Account {
        let mut a = Account::default();
        for f in &self.log {
            let gross = f.price as i128 * f.qty as i128 * CASH_SCALE;
            if id == EXCHANGE {
                a.cash += f.maker_fee + f.taker_fee;
                continue;
            }
            for (party, fee, is_maker) in
                [(f.maker, f.maker_fee, true), (f.taker, f.taker_fee, false)]
            {
                if party != id {
                    continue;
                }
                let buys = (f.taker_side == Side::Buy) != is_maker;
                if buys {
                    a.cash -= gross + fee;
                    a.inventory += f.qty as i64;
                } else {
                    a.cash += gross - fee;
                    a.inventory -= f.qty as i64;
                }
                a.fees_paid += fee;
                a.fills += 1;
                if is_maker {
                    a.maker_qty += f.qty;
                } else {
                    a.taker_qty += f.qty;
                }
            }
        }
        a
    }

    /// Cheap per-step check, O(accounts): Σ cash = 0, Σ inventory = 0 and
    /// EXCHANGE cash = running Σ fees. The simulator calls this every step.
    pub fn check_conservation(&self) -> Result<(), LedgerViolation> {
        let fail = |m: String| Err(LedgerViolation(m));
        let (mut cash, mut inv): (i128, i128) = (0, 0);
        for (_, a) in self.accounts() {
            cash += a.cash;
            inv += a.inventory as i128;
        }
        if cash != 0 {
            return fail(format!("cash sums to {cash}, not 0"));
        }
        if inv != 0 {
            return fail(format!("inventory sums to {inv}, not 0"));
        }
        let x = self.account(EXCHANGE).cash;
        if x != self.total_fees {
            return fail(format!(
                "EXCHANGE cash {x} != running fees {}",
                self.total_fees
            ));
        }
        Ok(())
    }

    /// Full spec §6 check, O(fills × accounts): every account reconciles with
    /// its recomputation from the fill log, conservation, takers never
    /// rebated, EXCHANGE cash = Σ fees in the log. Run at session end and in
    /// tests; per step use [`Ledger::check_conservation`].
    pub fn check_invariants(&self) -> Result<(), LedgerViolation> {
        let fail = |m: String| Err(LedgerViolation(m));
        let (mut cash, mut inv): (i128, i128) = (0, 0);
        for (id, a) in self.accounts() {
            cash += a.cash;
            inv += a.inventory as i128;
            let r = self.recompute(id);
            if r != *a {
                return fail(format!(
                    "{id:?} does not reconcile: booked {a:?}, from log {r:?}"
                ));
            }
        }
        if cash != 0 {
            return fail(format!("cash sums to {cash}, not 0"));
        }
        if inv != 0 {
            return fail(format!("inventory sums to {inv}, not 0"));
        }
        let mut fees: i128 = 0;
        for f in &self.log {
            if f.taker_fee < 0 {
                return fail(format!("taker rebated on {:?}", f.fill_id));
            }
            fees += f.maker_fee + f.taker_fee;
        }
        if fees != self.account(EXCHANGE).cash {
            return fail(format!(
                "EXCHANGE cash {} != total fees {fees}",
                self.account(EXCHANGE).cash
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger() -> Ledger {
        let mut l = Ledger::new(Fees::new(-5, 20).unwrap());
        l.apply_fill(
            FillId { seq: 1, n: 0 },
            AccountId(1),
            AccountId(2),
            Side::Buy,
            10_000,
            3,
        );
        l.apply_fill(
            FillId { seq: 2, n: 0 },
            AccountId(2),
            AccountId(3),
            Side::Sell,
            9_999,
            1,
        );
        l.check_invariants().unwrap();
        l
    }

    #[test]
    fn check_conservation_detects_corruption() {
        let mut l = ledger();
        l.check_conservation().unwrap();
        l.accounts.get_mut(&EXCHANGE).unwrap().cash += 1;
        l.accounts.get_mut(&AccountId(1)).unwrap().cash -= 1;
        let err = l.check_conservation().unwrap_err().0;
        assert!(err.contains("running fees"), "{err}");
        let mut l = ledger();
        l.accounts.get_mut(&AccountId(1)).unwrap().inventory += 1;
        let err = l.check_conservation().unwrap_err().0;
        assert!(err.contains("inventory sums"), "{err}");
    }

    /// The checker is not vacuous: each class of corruption is reported.
    #[test]
    fn check_invariants_detects_corruption() {
        type Corrupt = fn(&mut Ledger);
        let cases: [(&str, Corrupt); 5] = [
            ("does not reconcile", |l| {
                // Moves cash between accounts: still sums to 0, but no longer
                // matches the fill log.
                l.accounts.get_mut(&AccountId(1)).unwrap().cash += 1;
                l.accounts.get_mut(&AccountId(2)).unwrap().cash -= 1;
            }),
            ("does not reconcile", |l| {
                l.accounts.get_mut(&AccountId(3)).unwrap().fees_paid += 1;
            }),
            ("taker rebated", |l| {
                // Consistent everywhere except the sign rule.
                l.log[0].taker_fee = -l.log[0].taker_fee;
                let a = l.recompute(AccountId(2));
                l.accounts.insert(AccountId(2), a);
                let x = l.recompute(EXCHANGE);
                l.accounts.insert(EXCHANGE, x);
                let c = l.accounts.values().map(|a| a.cash).sum::<i128>();
                l.accounts.get_mut(&AccountId(1)).unwrap().cash -= c;
                l.log[0].maker_fee -= c;
            }),
            ("cash sums", |l| {
                // A fill against EXCHANGE: the taker reconciles, but the
                // counterparty leg is missing, so cash no longer sums to 0.
                l.log.push(LedgerFill {
                    maker: EXCHANGE,
                    taker: AccountId(4),
                    ..l.log[0]
                });
                for id in [AccountId(4), EXCHANGE] {
                    let a = l.recompute(id);
                    l.accounts.insert(id, a);
                }
            }),
            ("inventory sums", |l| {
                // Same at price 0: cash still balances, inventory does not.
                l.log.push(LedgerFill {
                    maker: EXCHANGE,
                    taker: AccountId(4),
                    price: 0,
                    maker_fee: 0,
                    taker_fee: 0,
                    ..l.log[0]
                });
                for id in [AccountId(4), EXCHANGE] {
                    let a = l.recompute(id);
                    l.accounts.insert(id, a);
                }
            }),
        ];
        for (needle, corrupt) in cases {
            let mut l = ledger();
            corrupt(&mut l);
            let err = l.check_invariants().expect_err(needle).0;
            assert!(err.contains(needle), "{needle}: got {err}");
        }
    }
}
