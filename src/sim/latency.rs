//! Latency queue (spec §4.1): actions submitted at step `t` by a participant
//! with latency `L` arrive at `t + L`. Delivery order within a step is
//! `(arrival_step, submit_seq)`, where `submit_seq` is a global counter
//! incremented at submission, so it is fully deterministic.

use crate::agent::Action;
use std::collections::BTreeMap;

#[derive(Debug, Default)]
pub struct LatencyQueue {
    queue: BTreeMap<(u64, u64), (usize, Action)>,
    next_seq: u64,
}

impl LatencyQueue {
    /// Queue `action` from participant `owner` to arrive at `arrival_step`.
    pub fn submit(&mut self, arrival_step: u64, owner: usize, action: Action) {
        self.queue
            .insert((arrival_step, self.next_seq), (owner, action));
        self.next_seq += 1;
    }

    /// Remove and return everything arriving at or before `step`, in order.
    pub fn due(&mut self, step: u64) -> Vec<(usize, Action)> {
        let later = self.queue.split_off(&(step + 1, 0));
        let due = std::mem::replace(&mut self.queue, later);
        due.into_values().collect()
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::OrderId;

    #[test]
    fn delivers_by_arrival_then_submission_order() {
        let mut q = LatencyQueue::default();
        q.submit(5, 0, Action::Cancel(OrderId(1)));
        q.submit(3, 1, Action::Cancel(OrderId(2)));
        q.submit(5, 2, Action::Cancel(OrderId(3)));
        q.submit(4, 3, Action::Cancel(OrderId(4)));
        assert!(q.due(2).is_empty());
        let owners: Vec<usize> = q.due(4).into_iter().map(|(o, _)| o).collect();
        assert_eq!(owners, vec![1, 3]);
        let owners: Vec<usize> = q.due(5).into_iter().map(|(o, _)| o).collect();
        assert_eq!(owners, vec![0, 2]);
        assert!(q.is_empty());
    }
}
