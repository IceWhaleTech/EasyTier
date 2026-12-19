//! Bounded per-flow DRR and controlled-delay admission. No transport dependencies.
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

pub type Key = (u32, u32, u64, u8);
pub trait Packet {
    fn key(&self) -> Key;
    fn size(&self) -> usize;
    fn control(&self) -> bool;
}

struct Flow<T> {
    active: bool,
    packets: VecDeque<(Instant, T)>,
    bytes: usize,
    deficit: isize,
    above: Option<Instant>,
    next_drop: Instant,
    drops: u32,
    blue_probability: u32,
    blue_updated: Instant,
    last_used: Instant,
}

pub struct Queue<T> {
    flows: HashMap<Key, Flow<T>>,
    active: VecDeque<Key>,
    control: VecDeque<T>,
    control_bytes: usize,
    pub bytes: usize,
    limit: usize,
    quantum: usize,
    fair: bool,
    aqm: bool,
    pub aqm_drops: u64,
    pub overflow_drops: u64,
    pub rejected: u64,
}

impl<T: Packet> Queue<T> {
    pub fn new(limit: usize) -> Self {
        Self::with_options(limit, true, true)
    }

    pub fn with_options(limit: usize, fair: bool, aqm: bool) -> Self {
        Self {
            flows: HashMap::new(),
            active: VecDeque::new(),
            control: VecDeque::new(),
            control_bytes: 0,
            bytes: 0,
            limit,
            quantum: 1514,
            fair,
            aqm,
            aqm_drops: 0,
            overflow_drops: 0,
            rejected: 0,
        }
    }

    pub fn enqueue(&mut self, packet: T, now: Instant) -> bool {
        let size = packet.size();
        if packet.control() {
            if self.control_bytes + size > 65536 {
                self.rejected += 1;
                return false;
            }
            self.control_bytes += size;
            self.control.push_back(packet);
            return true;
        }
        if size > self.limit {
            self.rejected += 1;
            return false;
        }
        let key = if self.fair {
            packet.key()
        } else {
            (0, 0, 0, 0)
        };
        if !self.flows.contains_key(&key) {
            if self.flows.len() >= 4096 {
                let idle = self
                    .flows
                    .iter()
                    .filter(|(_, f)| f.packets.is_empty() && !f.active)
                    .min_by_key(|(_, f)| f.last_used)
                    .map(|(k, _)| *k);
                if let Some(idle) = idle {
                    self.flows.remove(&idle);
                } else {
                    self.rejected += 1;
                    return false;
                }
            }
        }
        // Evict from the fattest flow so a large transfer cannot exclude a new small flow.
        while self.bytes + size > self.limit {
            let Some(key) = self
                .flows
                .iter()
                .max_by_key(|(_, f)| f.bytes)
                .map(|(k, _)| *k)
            else {
                return false;
            };
            let f = self.flows.get_mut(&key).unwrap();
            if now.duration_since(f.blue_updated) >= Duration::from_millis(100) {
                f.blue_probability = f.blue_probability.saturating_add(256).min(65535);
                f.blue_updated = now;
            }
            let Some((_, old)) = f.packets.pop_front() else {
                return false;
            };
            f.bytes -= old.size();
            self.bytes -= old.size();
            self.overflow_drops += 1;
            if f.packets.is_empty() {
                f.active = false;
                self.active.retain(|active| *active != key);
            }
            drop(old);
        }
        if !self.flows.contains_key(&key) {
            self.flows.insert(
                key,
                Flow {
                    active: false,
                    packets: VecDeque::new(),
                    bytes: 0,
                    deficit: self.quantum as isize,
                    above: None,
                    next_drop: now,
                    drops: 0,
                    blue_probability: 0,
                    blue_updated: now,
                    last_used: now,
                },
            );
        }
        let f = self.flows.get_mut(&key).unwrap();
        if !f.active {
            self.active.push_front(key);
            f.active = true;
            f.deficit = self.quantum as isize;
            f.above = None;
            if now.duration_since(f.blue_updated) >= Duration::from_millis(100) {
                f.blue_probability = f.blue_probability.saturating_sub(16);
                f.blue_updated = now;
            }
        }
        f.last_used = now;
        f.bytes += size;
        self.bytes += size;
        f.packets.push_back((now, packet));
        true
    }

    pub fn pop(&mut self, now: Instant, available: usize) -> Option<T> {
        if let Some(packet) = self.control.pop_front() {
            self.control_bytes -= packet.size();
            return Some(packet);
        }
        let mut first_round = true;
        loop {
            let mut advanced_deficit = false;
            let round_len = self.active.len();
            for _ in 0..round_len {
                let key = self.active.pop_front()?;
                let f = self.flows.get_mut(&key).unwrap();
                f.active = false;
                // CoDel acts on complete inner packets, never arbitrary TCP stream bytes.
                while first_round && self.aqm {
                    let Some((enqueued, packet)) = f.packets.front() else {
                        break;
                    };
                    let blue_drop = u32::from(rand::random::<u16>()) < f.blue_probability;
                    if now.duration_since(*enqueued) < Duration::from_millis(5) || f.bytes <= 1514 {
                        f.above = None;
                        f.drops = 0;
                        if !blue_drop {
                            break;
                        }
                    }
                    let deadline = *f.above.get_or_insert(now + Duration::from_millis(100));
                    if !blue_drop && (now < deadline || now < f.next_drop) {
                        break;
                    }
                    let size = packet.size();
                    let (_, discarded) = f.packets.pop_front().unwrap();
                    f.bytes -= size;
                    self.bytes -= size;
                    self.aqm_drops += 1;
                    f.drops = f.drops.saturating_add(1);
                    f.next_drop = now + Duration::from_secs_f64(0.1 / (f.drops as f64).sqrt());
                    drop(discarded);
                }
                let Some((_, packet)) = f.packets.front() else {
                    f.last_used = now;
                    continue;
                };
                let size = packet.size();
                if size > available {
                    f.active = true;
                    self.active.push_back(key);
                    continue;
                }
                if f.deficit < size as isize {
                    f.deficit += self.quantum as isize;
                    advanced_deficit = true;
                    f.active = true;
                    self.active.push_back(key);
                    continue;
                }
                f.deficit -= size as isize;
                let (_, packet) = f.packets.pop_front().unwrap();
                f.bytes -= size;
                self.bytes -= size;
                f.last_used = now;
                if !f.packets.is_empty() {
                    f.active = true;
                    // Spend this round's byte quantum before rotating. Rotating after
                    // every packet would give small-packet flows much less bandwidth.
                    if f.deficit >= f.packets.front().unwrap().1.size() as isize {
                        self.active.push_front(key);
                    } else {
                        self.active.push_back(key);
                    }
                }
                return Some(packet);
            }
            if !advanced_deficit {
                return None;
            }
            // Additional DRR rounds only replenish deficits. Do not repeat
            // BLUE/CoDel decisions for credit-blocked packets in this pop.
            first_round = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Debug)]
    struct P(u8, usize, usize, bool);
    impl Packet for P {
        fn key(&self) -> Key {
            (1, 2, self.0 as u64, 1)
        }
        fn size(&self) -> usize {
            self.1
        }
        fn control(&self) -> bool {
            self.3
        }
    }
    #[test]
    fn fifo_ablation_preserves_arrival_order_across_connections() {
        let now = Instant::now();
        let mut q = Queue::with_options(10000, false, true);
        q.enqueue(P(1, 1400, 0, false), now);
        q.enqueue(P(1, 1400, 1, false), now);
        q.enqueue(P(2, 100, 2, false), now);
        assert_eq!(q.pop(now, usize::MAX).unwrap().2, 0);
        assert_eq!(q.pop(now, usize::MAX).unwrap().2, 1);
        assert_eq!(q.pop(now, usize::MAX).unwrap().2, 2);
    }
    #[test]
    fn aqm_ablation_retains_aged_packets_but_preserves_hard_bound() {
        let now = Instant::now();
        let mut off = Queue::with_options(10000, true, false);
        let mut on = Queue::with_options(10000, true, true);
        for i in 0..5 {
            off.enqueue(P(1, 1400, i, false), now);
            on.enqueue(P(1, 1400, i, false), now);
        }
        for q in [&mut off, &mut on] {
            q.pop(now + Duration::from_millis(10), 0);
        }
        assert_eq!(
            off.pop(now + Duration::from_millis(200), 10000).unwrap().2,
            0
        );
        assert_eq!(off.aqm_drops, 0);
        assert!(on.pop(now + Duration::from_millis(200), 10000).unwrap().2 > 0);
        assert!(on.aqm_drops > 0);
        for i in 0..30 {
            off.enqueue(P(1, 1400, i, false), now);
        }
        assert!(off.bytes <= 10000);
        assert!(off.overflow_drops > 0);
    }
    #[test]
    fn saturated_flows_share_bytes_despite_different_packet_sizes() {
        let now = Instant::now();
        let mut q = Queue::new(1000000);
        for i in 0..1000 {
            q.enqueue(P(1, 100, i, false), now);
        }
        for i in 0..100 {
            q.enqueue(P(2, 1500, i, false), now);
        }
        let mut bytes = [0usize; 2];
        while bytes[0] + bytes[1] < 100000 {
            let p = q.pop(now, usize::MAX).unwrap();
            bytes[p.0 as usize - 1] += p.1;
        }
        assert!(bytes[0].abs_diff(bytes[1]) <= 3028, "{bytes:?}");
    }
    #[test]
    fn small_new_flow_bypasses_bulk_without_reordering_either_flow() {
        let now = Instant::now();
        let mut q = Queue::new(100000);
        for i in 0..50 {
            assert!(q.enqueue(P(1, 1400, i, false), now));
        }
        assert!(q.enqueue(P(2, 800, 0, false), now));
        assert_eq!(q.pop(now, 16000).unwrap().0, 2);
        for i in 0..50 {
            assert_eq!(q.pop(now, 16000).unwrap().2, i);
        }
    }
    #[test]
    fn hard_byte_limit_evicts_bulk_for_a_sparse_flow() {
        let now = Instant::now();
        let mut q = Queue::new(4000);
        for i in 0..1000 {
            q.enqueue(P(1, 1400, i, false), now);
            assert!(q.bytes <= 4000);
        }
        assert!(q.enqueue(P(2, 800, 0, false), now));
        assert_eq!(q.pop(now, 16000).unwrap().0, 2);
    }
    #[test]
    fn control_can_return_credit_when_data_window_is_empty() {
        let now = Instant::now();
        let mut q = Queue::new(10000);
        q.enqueue(P(1, 1400, 0, false), now);
        q.enqueue(P(0, 20, 0, true), now);
        assert!(q.pop(now, 0).unwrap().3);
        assert!(q.pop(now, 0).is_none());
        assert_eq!(q.pop(now, 1400).unwrap().0, 1);
    }
    #[test]
    fn repeated_eviction_and_reactivation_does_not_duplicate_active_entries() {
        let now = Instant::now();
        let mut q = Queue::new(1500);
        for i in 0..10000 {
            q.enqueue(P((i % 200) as u8, 1400, i, false), now);
        }
        assert!(q.active.len() <= 200);
        assert!(q.bytes <= 1500);
    }
    struct Wide(u64, usize);
    impl Packet for Wide {
        fn key(&self) -> Key {
            (1, 2, self.0, 1)
        }
        fn size(&self) -> usize {
            self.1
        }
        fn control(&self) -> bool {
            false
        }
    }

    #[test]
    fn evicted_empty_flows_do_not_exhaust_the_flow_table_without_dequeue() {
        let now = Instant::now();
        let mut q = Queue::with_options(1500, true, false);
        for key in 0..5000 {
            assert!(
                q.enqueue(Wide(key, 1400), now),
                "flow {key} rejected despite empty slots"
            );
        }
        assert_eq!(q.pop(now, 1400).unwrap().0, 4999);
        assert!(q.pop(now, 1400).is_none());
    }

    #[test]
    fn rejected_new_flow_does_not_evict_already_admitted_packets() {
        let now = Instant::now();
        let mut q = Queue::with_options(409600, true, false);
        for key in 0..4096 {
            assert!(q.enqueue(Wide(key, 100), now));
        }
        assert!(!q.enqueue(Wide(5000, 100), now));
        assert_eq!(q.bytes, 409600);
        assert_eq!(q.overflow_drops, 0);
        let mut count = 0;
        while q.pop(now, usize::MAX).is_some() {
            count += 1;
        }
        assert_eq!(count, 4096);
    }

    #[test]
    fn eligible_jumbo_packet_is_returned_in_one_pop_with_partial_credit() {
        let now = Instant::now();
        let mut q = Queue::with_options(100000, true, false);
        assert!(q.enqueue(Wide(1, 6500), now));
        assert_eq!(q.pop(now, 8000).map(|p| p.0), Some(1));
    }
}
