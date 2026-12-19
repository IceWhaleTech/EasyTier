//! Sender-local admission control. Credit framing and the peer's hard limit do
//! not change. Aggregate returned credits measure circulation delay, not an
//! acknowledgement of any particular IP packet (consumers can release out of order).
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const INITIAL: usize = 8192;
const MINIMUM: usize = 4096;
const QUANTUM: usize = 1514;
const TARGET: Duration = Duration::from_millis(5);

pub(super) struct AdaptiveWindow {
    pub(super) window: usize,
    outstanding: usize,
    sent: VecDeque<(usize, Instant)>,
    baseline: Option<Duration>,
    round_min: Option<Duration>,
    adjusted: Instant,
    last_sent: Instant,
    limited: bool,
    floor_rounds: u8,
}

impl AdaptiveWindow {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            window: INITIAL,
            outstanding: 0,
            sent: VecDeque::new(),
            baseline: None,
            round_min: None,
            adjusted: now,
            last_sent: now,
            limited: false,
            floor_rounds: 0,
        }
    }

    pub(super) fn sent(&mut self, bytes: usize, now: Instant) {
        self.last_sent = now;
        self.outstanding += bytes;
        let full = self.sent.len() >= 256;
        if let Some((amount, timestamp)) = self.sent.back_mut() {
            if now.duration_since(*timestamp) < Duration::from_millis(1) || full {
                *amount += bytes;
                return;
            }
        }
        self.sent.push_back((bytes, now));
    }

    pub(super) fn observe(&mut self, outstanding: usize, ceiling: usize, now: Instant) {
        let mut returned = self.outstanding.saturating_sub(outstanding);
        self.outstanding = outstanding;
        while returned > 0 {
            let Some((bytes, when)) = self.sent.front_mut() else {
                break;
            };
            let consumed = returned.min(*bytes);
            *bytes -= consumed;
            returned -= consumed;
            if *bytes == 0 {
                let delay = now.duration_since(*when);
                self.baseline = Some(self.baseline.map_or(delay, |old| old.min(delay)));
                self.round_min = Some(self.round_min.map_or(delay, |old| old.min(delay)));
                self.sent.pop_front();
            }
        }
        // Reprobe after idle instead of carrying a window and delay floor learned
        // on a potentially different path into a new burst.
        if self.outstanding == 0 && now.duration_since(self.last_sent) > Duration::from_secs(1) {
            *self = Self::new(now);
            return;
        }
        let Some(base) = self.baseline else { return };
        if now.duration_since(self.adjusted) < base.max(Duration::from_millis(20)) {
            return;
        }
        let Some(delay) = self.round_min.take() else {
            return;
        };
        let floor = MINIMUM.min(ceiling);
        if delay > base + TARGET * 2 {
            // Relearn a higher propagation delay only after several feedback
            // rounds at the floor, after draining this sender's standing queue.
            if self.window <= floor && outstanding <= floor && self.limited {
                self.floor_rounds += 1;
                if self.floor_rounds >= 4 {
                    self.baseline = Some(delay);
                    self.window = INITIAL.min(ceiling);
                    self.floor_rounds = 0;
                }
            } else {
                self.floor_rounds = 0;
            }
            self.window = self
                .window
                .saturating_sub((self.window / 8).max(QUANTUM))
                .max(floor);
        } else if self.limited {
            self.floor_rounds = 0;
            // A small propagation-delay increase can sit permanently between
            // the growth and backoff thresholds. Keep probing by one quantum
            // there, rather than pinning a credit-starved sender to a tiny window.
            let increase = if delay <= base + TARGET {
                (self.window / 8).max(QUANTUM)
            } else {
                QUANTUM
            };
            self.window = self.window.saturating_add(increase).min(ceiling);
        }
        self.window = self.window.min(ceiling);
        self.adjusted = now;
        self.limited = false;
    }

    pub(super) fn budget(&mut self, ceiling: usize, available: usize) -> usize {
        let outstanding = ceiling.saturating_sub(available);
        let remaining = self.window.min(ceiling).saturating_sub(outstanding);
        if remaining < QUANTUM {
            self.limited = true;
        }
        if outstanding == 0 && available == ceiling {
            // Match the original admission rule for a jumbo packet: charge at
            // most the hard window, and allow only one while it is outstanding.
            usize::MAX
        } else {
            remaining.min(available)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_with_credit_pressure_and_backs_off_when_feedback_delay_rises() {
        let start = Instant::now();
        let mut c = AdaptiveWindow::new(start);
        let cap = 1024 * 1024;
        let mut now = start;
        for _ in 0..20 {
            c.sent(c.window, now);
            assert_eq!(c.budget(cap, cap - c.window), 0);
            now += Duration::from_millis(20);
            c.observe(0, cap, now);
        }
        assert!(c.window > 64 * 1024);
        let grown = c.window;
        for _ in 0..5 {
            c.sent(c.window, now);
            c.budget(cap, cap - c.window);
            now += Duration::from_millis(60);
            c.observe(0, cap, now);
        }
        assert!(c.window < grown);
        assert!(c.window >= MINIMUM);
    }

    #[test]
    fn shrinking_waits_for_debt_to_drain_and_never_creates_credit() {
        let mut c = AdaptiveWindow::new(Instant::now());
        c.window = 32768;
        assert_eq!(c.budget(65536, 0), 0);
        assert_eq!(c.budget(65536, 20000), 0);
        assert_eq!(c.budget(65536, 40000), 7232);
        assert_eq!(c.budget(4096, 2000), 2000);
        assert_eq!(c.budget(4096, 4096), usize::MAX);
    }

    #[test]
    fn application_limited_traffic_does_not_expand_and_idle_resets_learning() {
        let start = Instant::now();
        let mut c = AdaptiveWindow::new(start);
        let ceiling = 1024 * 1024;
        for i in 0..20 {
            let now = start + Duration::from_millis(i * 100);
            c.sent(100, now);
            c.observe(0, 65536, now + Duration::from_millis(20));
        }
        assert_eq!(c.window, INITIAL);
        c.window = 65536;
        c.observe(0, ceiling, start + Duration::from_secs(4));
        assert_eq!(c.window, INITIAL);
        assert_eq!(c.baseline, None);
        c.sent(1400, start + Duration::from_secs(4));
        assert_eq!(c.budget(ceiling, ceiling - 1400), INITIAL - 1400);
    }

    #[test]
    fn partial_and_coalesced_returns_preserve_accounting_and_bound_history() {
        let start = Instant::now();
        let mut c = AdaptiveWindow::new(start);
        for i in 0..1000 {
            c.sent(64, start + Duration::from_millis(i));
        }
        assert!(c.sent.len() <= 256);
        c.observe(123, 65536, start + Duration::from_secs(2));
        assert_eq!(c.sent.iter().map(|x| x.0).sum::<usize>(), 123);
        c.observe(0, 65536, start + Duration::from_secs(3));
        assert!(c.sent.is_empty());
    }

    #[test]
    fn does_not_relearn_old_queue_delay_while_shrunken_window_still_has_debt() {
        let start = Instant::now();
        let mut c = AdaptiveWindow::new(start);
        for i in 0..20 {
            c.sent(1400, start + Duration::from_millis(i * 2));
        }
        c.window = MINIMUM;
        c.baseline = Some(Duration::from_millis(15));
        for i in 1..=8 {
            c.limited = true;
            c.observe(
                28000 - i * 1400,
                1024 * 1024,
                start + Duration::from_millis(200 + i as u64 * 60),
            );
        }
        assert_eq!(c.baseline, Some(Duration::from_millis(15)));
        assert_eq!(c.floor_rounds, 0);
    }

    fn step_sim(
        c: &mut AdaptiveWindow,
        arrivals: &mut VecDeque<(Instant, usize)>,
        outstanding: &mut usize,
        wire: &mut Instant,
        now: Instant,
        rate: u64,
        rtt: Duration,
        measure: bool,
        delivered: &mut usize,
        max_delay: &mut Duration,
    ) {
        let cap = 1024 * 1024;
        while arrivals.front().is_some_and(|x| x.0 <= now) {
            let (_, n) = arrivals.pop_front().unwrap();
            *outstanding -= n;
            if measure {
                *delivered += n;
            }
        }
        c.observe(*outstanding, cap, now);
        while c.budget(cap, cap - *outstanding) >= 1400 {
            *outstanding += 1400;
            c.sent(1400, now);
            *wire = (*wire).max(now) + Duration::from_secs_f64(1400.0 * 8.0 / rate as f64);
            arrivals.push_back((*wire + rtt, 1400));
            if measure {
                *max_delay = (*max_delay).max(*wire + rtt - now);
            }
        }
    }

    #[test]
    fn bulk_after_small_rtt_increase_does_not_stall_in_hysteresis_band() {
        let start = Instant::now();
        let mut c = AdaptiveWindow::new(start);
        let rtt = Duration::from_millis(22);
        let rate = 6_000_000u64;
        c.sent(100, start);
        c.observe(0, 1024 * 1024, start + Duration::from_millis(15));
        let (mut outstanding, mut arrivals, mut wire) = (0, VecDeque::new(), start + rtt);
        let (mut delivered, mut max_delay) = (0, Duration::ZERO);
        for tick in 0..50000u64 {
            let now = start + rtt + Duration::from_micros(tick * 100);
            step_sim(
                &mut c,
                &mut arrivals,
                &mut outstanding,
                &mut wire,
                now,
                rate,
                rtt,
                tick >= 40000,
                &mut delivered,
                &mut max_delay,
            );
        }
        assert!(delivered as f64 * 8.0 / rate as f64 >= 0.85);
        assert!(max_delay < rtt + Duration::from_millis(35));
    }

    #[test]
    fn follows_bandwidth_increases_and_decreases_without_growing_an_unbounded_queue() {
        let start = Instant::now();
        let mut c = AdaptiveWindow::new(start);
        let (mut outstanding, mut arrivals, mut wire) = (0, VecDeque::new(), start);
        let rates = [5_000_000, 20_000_000, 2_000_000, 20_000_000];
        let propagation = [15, 15, 15, 60];
        let mut delivered = [0usize; 4];
        let mut max_delay = [Duration::ZERO; 4];
        for tick in 0..120000u64 {
            let now = start + Duration::from_micros(tick * 100);
            let phase = (tick / 30000) as usize;
            step_sim(
                &mut c,
                &mut arrivals,
                &mut outstanding,
                &mut wire,
                now,
                rates[phase],
                Duration::from_millis(propagation[phase]),
                tick % 30000 >= 20000,
                &mut delivered[phase],
                &mut max_delay[phase],
            );
        }
        for (i, rate) in rates.into_iter().enumerate() {
            assert!(delivered[i] as f64 * 8.0 / rate as f64 > 0.85);
            assert!(max_delay[i] < Duration::from_millis(propagation[i] + 35));
        }
    }
}
