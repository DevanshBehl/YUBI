//! Order book (spec §3.1): two price ladders of FIFO levels plus an id index.
//!
//! * each side is a `BTreeMap<Price, Level>` (bids: best = highest key);
//! * a `Level` holds `queue: VecDeque<OrderId>` in time priority and
//!   `total_qty: u128`, the sum of its live orders' remaining quantity;
//! * `orders: HashMap<OrderId, RestingOrder>` indexes live orders by id.
//!
//! Cancellation is lazy: the id stays in its level queue as a *tombstone* (an
//! id no longer in `orders`) and is skipped by matching. Ids are never reused,
//! so a tombstone can never be mistaken for a live order (fixes B1/B2). A level
//! is compacted when its tombstones exceed both `ratio_pct`% of its queue and
//! `min_tombstones` (fixes B11), and dropped as soon as it has no live order.
//!
//! No method iterates `orders` on an event path: anything order-dependent walks
//! the ladders, which are ordered.

use super::types::{AccountId, InvariantViolation, OrderId, Price, Qty, Seq, Side};
use std::collections::{BTreeMap, HashMap, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestingOrder {
    pub id: OrderId,
    pub account: AccountId,
    pub side: Side,
    pub price: Price,
    /// Remaining quantity, always > 0 while resting.
    pub qty: Qty,
    pub post_only: bool,
    /// Sequence number of the command that rested it (FIFO key with `id`).
    pub rested_at_seq: Seq,
}

#[derive(Debug, Clone, Default)]
struct Level {
    queue: VecDeque<OrderId>,
    total_qty: u128,
    tombstones: usize,
}

/// When to compact a level's queue (B11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compaction {
    /// Compact only when tombstones exceed this count ...
    pub min_tombstones: usize,
    /// ... and exceed this percentage of the queue length (0 = any share).
    pub ratio_pct: u8,
}

impl Compaction {
    /// Never compact (levels are still dropped when they empty).
    pub const NEVER: Compaction = Compaction {
        min_tombstones: usize::MAX,
        ratio_pct: 100,
    };
    /// Compact on every tombstone.
    pub const ALWAYS: Compaction = Compaction {
        min_tombstones: 0,
        ratio_pct: 0,
    };

    fn due(&self, tombstones: usize, queue_len: usize) -> bool {
        tombstones > self.min_tombstones && tombstones * 100 > self.ratio_pct as usize * queue_len
    }
}

#[derive(Debug, Clone)]
pub struct Book {
    bids: BTreeMap<Price, Level>,
    asks: BTreeMap<Price, Level>,
    orders: HashMap<OrderId, RestingOrder>,
    compaction: Compaction,
}

impl Book {
    pub fn new(compaction: Compaction) -> Self {
        Book {
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            orders: HashMap::new(),
            compaction,
        }
    }

    fn ladder(&self, side: Side) -> &BTreeMap<Price, Level> {
        match side {
            Side::Buy => &self.bids,
            Side::Sell => &self.asks,
        }
    }

    fn ladder_mut(&mut self, side: Side) -> &mut BTreeMap<Price, Level> {
        match side {
            Side::Buy => &mut self.bids,
            Side::Sell => &mut self.asks,
        }
    }

    // ----- queries -----------------------------------------------------------

    pub fn best_bid(&self) -> Option<Price> {
        self.bids.keys().next_back().copied()
    }

    pub fn best_ask(&self) -> Option<Price> {
        self.asks.keys().next().copied()
    }

    pub fn best(&self, side: Side) -> Option<Price> {
        match side {
            Side::Buy => self.best_bid(),
            Side::Sell => self.best_ask(),
        }
    }

    pub fn order(&self, id: OrderId) -> Option<&RestingOrder> {
        self.orders.get(&id)
    }

    pub fn len(&self) -> usize {
        self.orders.len()
    }

    pub fn is_empty(&self) -> bool {
        self.orders.is_empty()
    }

    /// Price levels of `side`, best first: `(price, total_qty)`, at most `n`.
    pub fn depth(&self, side: Side, n: usize) -> Vec<(Price, u128)> {
        self.levels_best_first(side)
            .take(n)
            .map(|(&p, l)| (p, l.total_qty))
            .collect()
    }

    /// Live orders at `price` on `side`, in time priority.
    pub fn level_orders(&self, side: Side, price: Price) -> Vec<OrderId> {
        self.ladder(side)
            .get(&price)
            .map(|l| {
                l.queue
                    .iter()
                    .copied()
                    .filter(|id| self.orders.contains_key(id))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Queue length including tombstones (for compaction tests).
    pub fn level_queue_len(&self, side: Side, price: Price) -> usize {
        self.ladder(side).get(&price).map_or(0, |l| l.queue.len())
    }

    /// All resting orders of `account`, sorted by id.
    pub fn orders_of(&self, account: AccountId) -> Vec<RestingOrder> {
        let mut v: Vec<RestingOrder> = self
            .orders
            .values()
            .filter(|o| o.account == account)
            .cloned()
            .collect();
        v.sort_by_key(|o| o.id);
        v
    }

    /// Ids of all resting orders, sorted.
    pub fn all_ids(&self) -> Vec<OrderId> {
        let mut v: Vec<OrderId> = self.orders.keys().copied().collect();
        v.sort();
        v
    }

    /// Would a `side` order at `price` cross the opposite best?
    pub fn would_cross(&self, side: Side, price: Price) -> bool {
        match side {
            Side::Buy => self.best_ask().is_some_and(|a| a <= price),
            Side::Sell => self.best_bid().is_some_and(|b| b >= price),
        }
    }

    fn levels_best_first(&self, side: Side) -> Box<dyn Iterator<Item = (&Price, &Level)> + '_> {
        match side {
            Side::Buy => Box::new(self.bids.iter().rev()),
            Side::Sell => Box::new(self.asks.iter()),
        }
    }

    /// Live resting orders of `side`, best price first then time priority.
    /// Read-only (used by the FOK dry run and STP pre-checks).
    pub fn iter_priority(&self, side: Side) -> impl Iterator<Item = &RestingOrder> + '_ {
        self.levels_best_first(side)
            .flat_map(move |(_, l)| l.queue.iter().filter_map(move |id| self.orders.get(id)))
    }

    /// Front live order of the best level of `side`, dropping leading
    /// tombstones (a cleanup that does not change any observable state).
    pub fn front(&mut self, side: Side) -> Option<&RestingOrder> {
        let price = self.best(side)?;
        let orders = &self.orders;
        let level = match side {
            Side::Buy => self.bids.get_mut(&price),
            Side::Sell => self.asks.get_mut(&price),
        }
        .expect("invariant: best level exists");
        while let Some(id) = level.queue.front() {
            if orders.contains_key(id) {
                break;
            }
            level.queue.pop_front();
            level.tombstones = level
                .tombstones
                .checked_sub(1)
                .expect("invariant: tombstone count covers dead queue entries");
        }
        let id = *level
            .queue
            .front()
            .expect("invariant: a level always holds a live order");
        self.orders.get(&id)
    }

    // ----- mutations ---------------------------------------------------------

    /// Rest a new order at the back of its level.
    pub fn insert(&mut self, order: RestingOrder) {
        assert!(order.qty > 0, "invariant: resting qty > 0");
        let level = self.ladder_mut(order.side).entry(order.price).or_default();
        level.queue.push_back(order.id);
        level.total_qty += order.qty as u128;
        let prev = self.orders.insert(order.id, order);
        assert!(prev.is_none(), "invariant: order ids are never reused");
    }

    /// Remove a live order (cancel). Leaves a tombstone, compacts or drops the
    /// level as needed, and returns the order.
    pub fn remove(&mut self, id: OrderId) -> Option<RestingOrder> {
        let order = self.orders.remove(&id)?;
        // Borrow the ladder and the index as disjoint fields.
        let (ladder, orders) = match order.side {
            Side::Buy => (&mut self.bids, &self.orders),
            Side::Sell => (&mut self.asks, &self.orders),
        };
        let level = ladder
            .get_mut(&order.price)
            .expect("invariant: a live order's level exists");
        level.total_qty = level
            .total_qty
            .checked_sub(order.qty as u128)
            .expect("invariant: level total covers each live order");
        level.tombstones += 1;
        if level.total_qty == 0 {
            ladder.remove(&order.price);
        } else if self.compaction.due(level.tombstones, level.queue.len()) {
            level.queue.retain(|i| orders.contains_key(i));
            level.tombstones = 0;
        }
        Some(order)
    }

    /// Lower a live order's quantity in place; queue position is unchanged.
    pub fn reduce(&mut self, id: OrderId, new_qty: Qty) {
        let order = self
            .orders
            .get_mut(&id)
            .expect("invariant: reduce a live order");
        assert!(
            new_qty > 0 && new_qty < order.qty,
            "invariant: reduce strictly lowers a positive qty"
        );
        let delta = order.qty - new_qty;
        order.qty = new_qty;
        let (side, price) = (order.side, order.price);
        let level = self
            .ladder_mut(side)
            .get_mut(&price)
            .expect("invariant: a live order's level exists");
        level.total_qty = level
            .total_qty
            .checked_sub(delta as u128)
            .expect("invariant: level total covers each live order");
    }

    /// Fill `qty` from the front order of the best `side` level, which must be
    /// `id` (call [`Book::front`] first). Removes the order when it is done.
    pub fn fill_front(&mut self, side: Side, id: OrderId, qty: Qty) {
        let price = self.best(side).expect("invariant: fill a non-empty side");
        let order = self
            .orders
            .get_mut(&id)
            .expect("invariant: fill a live order");
        order.qty = order
            .qty
            .checked_sub(qty)
            .expect("invariant: fill qty <= maker qty");
        let done = order.qty == 0;
        if done {
            self.orders.remove(&id);
        }
        let ladder = self.ladder_mut(side);
        let level = ladder.get_mut(&price).expect("best level exists");
        level.total_qty = level
            .total_qty
            .checked_sub(qty as u128)
            .expect("invariant: level total covers each live order");
        if done {
            let front = level.queue.pop_front();
            assert_eq!(front, Some(id), "invariant: fills hit the front order");
            if level.total_qty == 0 {
                ladder.remove(&price);
            }
        }
    }

    // ----- invariants --------------------------------------------------------

    /// Full structural check, O(orders + queue entries). See spec §3.3.
    pub fn check_invariants(&self) -> Result<(), InvariantViolation> {
        let fail = |m: String| Err(InvariantViolation(m));
        if let (Some(b), Some(a)) = (self.best_bid(), self.best_ask()) {
            if b >= a {
                return fail(format!("book crossed: best bid {b} >= best ask {a}"));
            }
        }
        let mut seen = 0usize;
        for side in [Side::Buy, Side::Sell] {
            for (&price, level) in self.ladder(side) {
                let mut total: u128 = 0;
                let mut live = 0usize;
                let mut last: Option<(Seq, OrderId)> = None;
                let mut ids = std::collections::HashSet::new();
                for id in &level.queue {
                    if !ids.insert(*id) {
                        return fail(format!("{id:?} queued twice at {side:?} {price}"));
                    }
                    let Some(o) = self.orders.get(id) else {
                        continue;
                    };
                    if o.side != side || o.price != price {
                        return fail(format!(
                            "{id:?} indexed at {:?} {} but queued at {side:?} {price}",
                            o.side, o.price
                        ));
                    }
                    if o.qty == 0 {
                        return fail(format!("{id:?} rests with zero qty"));
                    }
                    let key = (o.rested_at_seq, o.id);
                    if last.is_some_and(|l| l >= key) {
                        return fail(format!(
                            "FIFO broken at {side:?} {price}: {key:?} after {last:?}"
                        ));
                    }
                    last = Some(key);
                    total += o.qty as u128;
                    live += 1;
                }
                if live == 0 {
                    return fail(format!("empty level {side:?} {price}"));
                }
                if total != level.total_qty {
                    return fail(format!(
                        "level {side:?} {price}: total_qty {} != live sum {total}",
                        level.total_qty
                    ));
                }
                if level.tombstones != level.queue.len() - live {
                    return fail(format!(
                        "level {side:?} {price}: tombstone count {} != {}",
                        level.tombstones,
                        level.queue.len() - live
                    ));
                }
                seen += live;
            }
        }
        if seen != self.orders.len() {
            return fail(format!(
                "index has {} orders but ladders hold {seen}",
                self.orders.len()
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(id: u64, side: Side, price: Price, qty: Qty) -> RestingOrder {
        RestingOrder {
            id: OrderId(id),
            account: AccountId(1),
            side,
            price,
            qty,
            post_only: false,
            rested_at_seq: id,
        }
    }

    fn book() -> Book {
        let mut b = Book::new(Compaction::NEVER);
        b.insert(order(1, Side::Buy, 99, 5));
        b.insert(order(2, Side::Buy, 99, 3));
        b.insert(order(3, Side::Sell, 101, 4));
        b.check_invariants().unwrap();
        b
    }

    /// B12: accounting underflow fails loudly instead of saturating to 0.
    #[test]
    #[should_panic(expected = "invariant: level total covers each live order")]
    fn b12_underflow_panics_instead_of_saturating() {
        let mut b = book();
        b.bids.get_mut(&99).unwrap().total_qty = 2; // corrupt: live sum is 8
        b.remove(OrderId(1));
    }

    /// The checker is not vacuous: each class of corruption is reported.
    #[test]
    fn check_invariants_detects_corruption() {
        type Corrupt = fn(&mut Book);
        let cases: [(&str, Corrupt); 6] = [
            ("crossed", |b| b.insert(order(9, Side::Buy, 101, 1))),
            ("total_qty", |b| {
                b.bids.get_mut(&99).unwrap().total_qty += 1;
            }),
            ("empty level", |b| {
                b.asks.insert(105, Level::default());
            }),
            ("index has", |b| {
                b.orders.insert(OrderId(9), order(9, Side::Sell, 102, 1));
            }),
            ("FIFO", |b| {
                b.bids.get_mut(&99).unwrap().queue.swap(0, 1);
            }),
            ("tombstone count", |b| {
                b.bids.get_mut(&99).unwrap().tombstones = 1;
            }),
        ];
        for (needle, corrupt) in cases {
            let mut b = book();
            corrupt(&mut b);
            let err = b.check_invariants().expect_err(needle).0;
            assert!(err.contains(needle), "{needle}: got {err}");
        }
    }
}
