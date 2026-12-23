//! Who downloads which bytes, and over how many connections. No sockets and no
//! clock in here: the transfer reports what happened and when.
//!
//! - [`Plan`]: every missing byte belongs to a gap or to one connection, so
//!   none can be forgotten. An idle connection takes a gap, else the tail of
//!   the range that would finish last, else all of a range that crawls.
//! - [`Pace`]: how many connections to keep open. It grows while that makes
//!   the download faster and shrinks to what the server accepts.

use std::collections::BTreeMap;

/// `[start, end)`
pub(super) type Span = (u64, u64);

/// Splits land on page boundaries.
const ALIGNMENT: u64 = 4096;
/// The smallest half worth a connection of its own, before and after the
/// speed of the split connection is known.
const MIN_SPLIT_UNMEASURED: u64 = 1024 * 1024;
const MIN_SPLIT: u64 = 256 * 1024;
/// Younger speeds still show TCP's slow start.
const MEASURED_AFTER: f64 = 1.0;
/// A connection this much slower than the others is replaced.
const CRAWL_RATIO: f64 = 0.15;
const CRAWL_AFTER: f64 = 8.0;
/// Seconds without data before a connection is replaced: while others still
/// deliver, when none does, and before its first byte (a multiple of the
/// usual wait for one, within bounds).
const SILENT_AMONG_OTHERS: f64 = 15.0;
const SILENT_ALONE: f64 = 30.0;
const UNANSWERED_STARTUPS: f64 = 10.0;
const UNANSWERED_MIN: f64 = 5.0;

#[derive(Clone, Debug)]
pub(super) struct Conn {
    pub pos: u64,
    pub end: u64,
    opened_at: f64,
    pub first_byte_at: Option<f64>,
    last_byte_at: f64,
    /// Held back by us (the speed limit or the disk), not by the server.
    pub held: bool,
    speed: f64,
    sampled_bytes: u64,
    delivered: u64,
}

impl Conn {
    fn remaining(&self) -> u64 {
        self.end.saturating_sub(self.pos)
    }

    fn measured(&self, now: f64) -> Option<f64> {
        self.first_byte_at
            .filter(|at| now - at >= MEASURED_AFTER)
            .map(|_| self.speed)
    }
}

/// A new connection's range, and the connection it replaces.
#[derive(Debug, PartialEq)]
pub(super) struct Assigned {
    pub span: Span,
    pub evicted: Option<u64>,
}

pub(super) struct Plan {
    gaps: Vec<Span>,
    pub conns: BTreeMap<u64, Conn>,
    min_split: Option<u64>,
    /// Smoothed seconds from a request to its first byte.
    startup: f64,
    /// What one connection usually delivers.
    usual: f64,
    sampled_at: f64,
    pub received: u64,
    pub last_byte_at: f64,
}

impl Plan {
    pub fn new(gaps: Vec<Span>, min_split: Option<u64>) -> Plan {
        Plan {
            gaps,
            conns: BTreeMap::new(),
            min_split,
            startup: 0.0,
            usual: 0.0,
            sampled_at: 0.0,
            received: 0,
            last_byte_at: 0.0,
        }
    }

    fn open(&mut self, id: u64, span: Span, now: f64) {
        self.conns.insert(
            id,
            Conn {
                pos: span.0,
                end: span.1,
                opened_at: now,
                first_byte_at: None,
                last_byte_at: now,
                held: false,
                speed: 0.0,
                sampled_bytes: 0,
                delivered: 0,
            },
        );
    }

    /// Gives `id` the gap that starts at `start` (a request already sent).
    pub fn place(&mut self, id: u64, start: u64, now: f64) -> Option<Span> {
        let index = self.gaps.iter().position(|gap| gap.0 == start)?;
        let span = self.gaps.swap_remove(index);
        self.open(id, span, now);
        Some(span)
    }

    /// Work for a new connection; `None` when none is worth one.
    pub fn assign(&mut self, id: u64, now: f64, may_split: bool) -> Option<Assigned> {
        let largest = (0..self.gaps.len()).max_by_key(|i| self.gaps[*i].1 - self.gaps[*i].0);
        let assigned = if let Some(index) = largest {
            Assigned {
                span: self.gaps.swap_remove(index),
                evicted: None,
            }
        } else if may_split {
            self.take_over(now, true)
                .or_else(|| self.split(now))
                .or_else(|| self.take_over(now, false))?
        } else {
            return None;
        };
        self.open(id, assigned.span, now);
        Some(assigned)
    }

    /// Halving a range at speed `v` saves `range / 2v` and costs a start-up:
    /// a half smaller than `v * startup` finishes sooner where it is.
    fn least(&self, measured: Option<f64>) -> u64 {
        // a connection just opened goes as fast as the others, most likely
        let worth = match measured.or(Some(self.usual).filter(|usual| *usual > 0.0)) {
            Some(speed) => ((speed * self.startup) as u64).max(MIN_SPLIT),
            None => MIN_SPLIT_UNMEASURED,
        };
        worth.max(self.min_split.unwrap_or(0))
    }

    /// Seconds a connection gets before it may be taken over; one that never
    /// answered needs no time to show its speed.
    fn patience(&self, conn: &Conn) -> f64 {
        let least = if conn.first_byte_at.is_some() {
            2.0
        } else {
            1.0
        };
        (3.0 * self.startup).max(least)
    }

    /// Not worth splitting: it is to be taken over whole.
    fn abandoned(&self, conn: &Conn, now: f64) -> bool {
        conn.first_byte_at.is_none()
            && self.startup > 0.0
            && now - conn.opened_at > self.patience(conn)
    }

    /// The tail of the range that would finish last, cut where both halves
    /// should finish together.
    fn split(&mut self, now: f64) -> Option<Assigned> {
        let usual = self.usual;
        let eta = |c: &Conn| c.remaining() as f64 / c.measured(now).unwrap_or(usual).max(1.0);
        let victim = self
            .conns
            .iter()
            .filter(|(_, c)| {
                c.remaining() >= 2 * self.least(c.measured(now)) && !self.abandoned(c, now)
            })
            .max_by(|(_, a), (_, b)| eta(a).total_cmp(&eta(b)))
            .map(|(id, _)| *id)?;
        let least = self.least(self.conns[&victim].measured(now));
        let conn = self.conns.get_mut(&victim)?;
        let share = match conn.measured(now) {
            Some(own) if usual > 0.0 => own / (own + usual),
            _ => 0.5,
        };
        let keep =
            ((conn.remaining() as f64 * share) as u64).clamp(least, conn.remaining() - least);
        let cut = conn.pos + keep;
        let cut = match cut - cut % ALIGNMENT {
            aligned if aligned > conn.pos => aligned,
            _ => cut,
        };
        let span = (cut, conn.end);
        conn.end = cut;
        Some(Assigned {
            span,
            evicted: None,
        })
    }

    /// All that is left of a range whose request was never answered, or of
    /// one too small to split whose connection is far slower than a new one
    /// should be.
    fn take_over(&mut self, now: f64, abandoned: bool) -> Option<Assigned> {
        let victim = self
            .conns
            .iter()
            .filter(|(_, c)| {
                c.remaining() > 0
                    && !c.held
                    && now - c.opened_at > self.patience(c)
                    && (!abandoned || self.abandoned(c, now))
            })
            .map(|(id, c)| {
                let left = c.remaining() as f64;
                let own = left / c.measured(now).unwrap_or(0.0).max(1.0);
                // without a known speed, anything beats one that never answered
                let fresh = if self.usual > 0.0 {
                    self.startup + left / self.usual
                } else if c.first_byte_at.is_none() && self.startup > 0.0 {
                    0.0
                } else {
                    f64::INFINITY
                };
                (*id, own, fresh)
            })
            .filter(|(_, own, fresh)| *own > 2.0 * fresh + 1.0)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(id, ..)| id)?;
        let conn = self.conns.get_mut(&victim)?;
        let span = (conn.pos, conn.end);
        conn.end = conn.pos;
        Some(Assigned {
            span,
            evicted: Some(victim),
        })
    }

    /// Records `len` bytes: how many of them `id` still owns, and whether its
    /// range is finished.
    pub fn receive(&mut self, id: u64, len: u64, now: f64) -> (u64, bool) {
        let Some(conn) = self.conns.get_mut(&id) else {
            return (0, true);
        };
        if conn.first_byte_at.is_none() {
            conn.first_byte_at = Some(now);
            let took = now - conn.opened_at;
            self.startup = if self.startup > 0.0 {
                self.startup * 0.7 + took * 0.3
            } else {
                took
            };
        }
        let usable = len.min(conn.remaining());
        conn.pos += usable;
        conn.sampled_bytes += usable;
        conn.delivered += usable;
        conn.last_byte_at = now;
        self.received += usable;
        self.last_byte_at = now;
        (usable, conn.remaining() == 0)
    }

    /// Marks `id` as held back by us, or as reading again.
    pub fn hold(&mut self, id: u64, held: bool, now: f64) {
        if let Some(conn) = self.conns.get_mut(&id) {
            conn.held = held;
            conn.last_byte_at = now;
        }
    }

    /// The connection ended: what it did not deliver is a gap again.
    pub fn release(&mut self, id: u64, now: f64) -> Option<Conn> {
        let conn = self.conns.remove(&id)?;
        if conn.remaining() > 0 {
            self.gaps.push((conn.pos, conn.end));
        }
        // a short range finishes before its speed is sampled
        if self.usual <= 0.0
            && let Some(since) = conn.first_byte_at
            && now - since > 0.2
        {
            self.usual = conn.delivered as f64 / (now - since);
        }
        Some(conn)
    }

    /// Connections the host has not answered for longer than it takes: they
    /// hold no place among those it serves.
    pub fn ignored(&self, now: f64) -> usize {
        self.conns
            .values()
            .filter(|c| self.abandoned(c, now))
            .count()
    }

    /// Bytes nobody has delivered yet.
    pub fn remaining(&self) -> u64 {
        self.gaps.iter().map(|g| g.1 - g.0).sum::<u64>()
            + self.conns.values().map(Conn::remaining).sum::<u64>()
    }

    pub fn receiving(&self) -> usize {
        self.conns
            .values()
            .filter(|c| c.first_byte_at.is_some())
            .count()
    }

    /// Samples the speeds.
    pub fn tick(&mut self, now: f64) {
        let elapsed = now - self.sampled_at;
        if elapsed <= 0.0 {
            return;
        }
        self.sampled_at = now;
        let (mut sum, mut count) = (0.0, 0);
        for conn in self.conns.values_mut() {
            let Some(since) = conn.first_byte_at else {
                continue;
            };
            let sample =
                std::mem::take(&mut conn.sampled_bytes) as f64 / elapsed.min(now - since).max(0.1);
            conn.speed = if conn.speed > 0.0 {
                conn.speed * 0.5 + sample * 0.5
            } else {
                sample
            };
            if now - since >= MEASURED_AFTER {
                sum += conn.speed;
                count += 1;
            }
        }
        if count > 0 {
            let mean = sum / count as f64;
            self.usual = if self.usual > 0.0 {
                self.usual * 0.9 + mean * 0.1
            } else {
                mean
            };
        }
    }

    /// Connections the server has left without data for too long.
    pub fn silent(&self, now: f64) -> Vec<u64> {
        let others = now - self.last_byte_at < 2.0;
        let unanswered = (UNANSWERED_STARTUPS * self.startup).clamp(UNANSWERED_MIN, SILENT_ALONE);
        self.conns
            .iter()
            .filter(|(_, c)| {
                let limit = match c.first_byte_at {
                    None if self.startup > 0.0 => unanswered,
                    _ if others => SILENT_AMONG_OTHERS,
                    _ => SILENT_ALONE,
                };
                c.remaining() > 0 && !c.held && now - c.last_byte_at > limit
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// A connection stuck on a bad route: a new one should be much faster.
    pub fn crawling(&self, now: f64) -> Option<u64> {
        let speeds: Vec<(u64, &Conn, f64)> = self
            .conns
            .iter()
            .filter_map(|(id, c)| Some((*id, c, c.measured(now)?)))
            .collect();
        if speeds.len() < 3 {
            return None;
        }
        let (id, conn, speed) = speeds.iter().min_by(|a, b| a.2.total_cmp(&b.2)).copied()?;
        let others = (speeds.iter().map(|s| s.2).sum::<f64>() - speed) / (speeds.len() - 1) as f64;
        (!conn.held
            && now - conn.first_byte_at? >= CRAWL_AFTER
            && speed < others * CRAWL_RATIO
            && conn.remaining() as f64 > speed * CRAWL_AFTER)
            .then_some(id)
    }
}

/// Connections a download opens at once when the host has no known limit.
pub(super) const INITIAL_CONNECTIONS: usize = 8;
/// The most it grows to, and only while each step makes it faster.
pub(super) const MAX_CONNECTIONS: usize = 64;
/// Doubling the connections must bring at least this much.
const GROWTH_GAIN: f64 = 1.15;
/// Seconds the new connections get to reach their speed, then to show it.
const SETTLE: f64 = 1.5;
const MEASURE: f64 = 2.0;
/// Seconds until one more connection is tried after a refusal, doubling while
/// the host keeps refusing, and after it was accepted.
const REFUSED_WAIT: f64 = 15.0;
const MAX_REFUSED_WAIT: f64 = 300.0;
const ACCEPTED_WAIT: f64 = 5.0;
/// Refusals in a row before a host that served more connections is taken to
/// serve fewer now; a closed connection can count for a while longer.
const PASSING_REFUSALS: u32 = 2;

#[derive(Clone, Debug)]
pub(super) struct Pace {
    want: usize,
    cap: usize,
    growing: bool,
    /// Since when every connection delivers, and the bytes received then.
    window: Option<(f64, u64)>,
    /// The connections and speed before the last step.
    before: Option<(usize, f64)>,
    /// Set by a refusal: when to try one more.
    retry_at: Option<f64>,
    refused_wait: f64,
    refused_at: f64,
    /// The most connections that delivered at once.
    proven: usize,
    passing: u32,
}

impl Pace {
    /// `fixed` is a limit the host told us; without one the pace finds it.
    pub fn new(fixed: Option<usize>) -> Pace {
        Pace {
            want: fixed.unwrap_or(INITIAL_CONNECTIONS).max(1),
            cap: fixed.unwrap_or(MAX_CONNECTIONS).max(1),
            growing: fixed.is_none(),
            window: None,
            before: None,
            retry_at: None,
            refused_wait: REFUSED_WAIT,
            refused_at: f64::NEG_INFINITY,
            proven: 0,
            passing: 0,
        }
    }

    /// The same pace for the host's next file, whose clock starts at zero.
    pub fn carried_over(&self) -> Pace {
        Pace {
            window: None,
            before: None,
            retry_at: self.retry_at.map(|_| self.refused_wait),
            refused_at: f64::NEG_INFINITY,
            ..self.clone()
        }
    }

    pub fn connections(&self) -> usize {
        self.want
    }

    /// The server turned a connection away while `open` others stayed: the
    /// seconds to wait before the next one.
    pub fn refused(&mut self, now: f64, open: usize, retry_after: Option<f64>) -> f64 {
        // one burst of refusals is one answer
        let burst = now - self.refused_at < 0.5;
        if open < self.proven {
            self.refused_at = now;
            if !burst {
                self.passing += 1;
            }
            if self.passing < PASSING_REFUSALS {
                return retry_after
                    .unwrap_or(0.0)
                    .max(0.1 * f64::from(1 << self.passing));
            }
            self.proven = open;
        }
        self.passing = 0;
        if now - self.refused_at > 2.0 {
            if self.retry_at.is_some() {
                self.refused_wait = (self.refused_wait * 2.0).min(MAX_REFUSED_WAIT);
            } else {
                self.cap = self.want;
            }
        }
        self.refused_at = now;
        self.growing = false;
        self.want = self.want.min(open).max(1);
        self.retry_at = Some(now + self.refused_wait.max(retry_after.unwrap_or(0.0)));
        0.0
    }

    /// Called regularly with the connections delivering and all bytes so far.
    pub fn tick(&mut self, now: f64, receiving: usize, received: u64) {
        if receiving >= self.proven.max(1) {
            self.proven = receiving;
            self.passing = 0;
        }
        if let Some(at) = self.retry_at {
            if now >= at && self.want < self.cap && receiving >= self.want {
                self.want += 1;
                self.retry_at = Some(now + ACCEPTED_WAIT);
            }
            return;
        }
        if !self.growing {
            return;
        }
        // a connection or two reconnecting must not stop the measurement
        if receiving * 4 < self.want * 3 {
            self.window = None;
            return;
        }
        let Some((since, bytes)) = self.window else {
            self.window = Some((now + SETTLE, received));
            return;
        };
        if now < since {
            self.window = Some((since, received));
            return;
        }
        if now - since < MEASURE {
            return;
        }
        let speed = (received - bytes) as f64 / (now - since);
        self.window = None;
        match self.before {
            Some((connections, before)) if speed < before * GROWTH_GAIN => {
                self.want = connections;
                self.growing = false;
            }
            _ if self.want >= self.cap => self.growing = false,
            _ => {
                self.before = Some((self.want, speed));
                self.want = (self.want * 2).min(self.cap);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn plan(total: u64) -> Plan {
        Plan::new(vec![(0, total)], None)
    }

    #[test]
    fn idle_connections_halve_the_largest_range() {
        let mut p = plan(64 * MIB);
        assert_eq!(p.place(0, 0, 0.0), Some((0, 64 * MIB)));
        for id in 1..4 {
            p.assign(id, 0.0, true).unwrap();
        }
        assert!(p.conns.values().all(|c| c.remaining() == 16 * MIB));
        assert_eq!(p.remaining(), 64 * MIB);
    }

    #[test]
    fn ranges_of_connections_that_never_answer_are_taken_over() {
        let mut p = plan(8 * MIB);
        p.place(0, 0, 0.0);
        p.assign(1, 0.0, true).unwrap();
        // the first delivers its half in half a second, the second never answers
        p.receive(0, 1, 0.01);
        p.receive(0, 4 * MIB - 1, 0.5);
        p.release(0, 0.5);
        // its unanswered range is split while that one may still answer
        let split = p.assign(2, 0.6, true).unwrap();
        assert_eq!(split.span, (6 * MIB, 8 * MIB));
        // and taken over when it doesn't
        let taken = p.assign(3, 1.1, true).unwrap();
        assert_eq!(taken.evicted, Some(1));
        assert_eq!(taken.span, (4 * MIB, 6 * MIB));
        // a request never answered is given up on in seconds
        p.receive(3, 1, 1.2);
        assert!(p.silent(5.5).is_empty());
        assert_eq!(p.silent(5.7), vec![2]);
    }

    #[test]
    fn a_slow_connection_keeps_only_what_it_can_finish() {
        let mut p = plan(100 * MIB);
        p.place(0, 0, 0.0);
        p.assign(1, 0.0, true).unwrap();
        // one connection at 10 MiB/s, one at 1 MiB/s
        for step in 1..=8 {
            let now = step as f64 * 0.5;
            p.receive(0, MIB / 2, now);
            p.receive(1, 5 * MIB, now);
            p.tick(now);
        }
        let before = p.conns[&0].remaining();
        p.assign(2, 4.0, true).unwrap();
        assert!(p.conns[&0].remaining() < before / 4);
    }

    #[test]
    fn a_stuck_tail_is_taken_over() {
        let mut p = plan(40 * MIB);
        p.place(0, 0, 0.0);
        p.assign(1, 0.0, true).unwrap();
        for step in 1..=4 {
            let now = step as f64 * 0.5;
            p.receive(0, 5 * MIB - 25_000, now);
            p.receive(1, 5 * MIB, now);
            p.tick(now);
        }
        // the last 100 KB stop coming
        p.release(1, 2.0);
        for step in 5..=30 {
            p.tick(step as f64 * 0.5);
        }
        let assigned = p.assign(2, 15.0, true).unwrap();
        assert_eq!(assigned.evicted, Some(0));
        assert_eq!(assigned.span, (20 * MIB - 100_000, 20 * MIB));
        assert_eq!(p.receive(0, 1, 15.0), (0, true));
        assert_eq!(p.remaining(), 100_000);
    }

    /// Whatever opens, breaks, splits or is replaced, every byte is delivered
    /// exactly once and the plan always has work until then.
    #[test]
    fn random_failures_never_lose_or_repeat_a_byte() {
        for seed in 1..300u64 {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut random = |below: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % below
            };
            let total = 1 + random(40 * MIB);
            let mut p = plan(total);
            let mut covered = Vec::new();
            let (mut next, mut now, mut steps) = (0, 0.0, 0);
            while p.remaining() > 0 {
                steps += 1;
                assert!(steps < 200_000, "seed {seed} never finishes");
                now += 0.1;
                while p.conns.len() < 4 {
                    let Some(a) = p.assign(next, now, true) else {
                        break;
                    };
                    if let Some(evicted) = a.evicted {
                        p.release(evicted, now);
                    }
                    next += 1;
                }
                assert!(
                    !p.conns.is_empty(),
                    "seed {seed}: bytes left, nobody on them"
                );
                for id in p.conns.keys().copied().collect::<Vec<_>>() {
                    match random(20) {
                        0 => {
                            p.release(id, now);
                        }
                        // silent
                        1..=4 => {}
                        _ => {
                            let at = p.conns[&id].pos;
                            let (usable, done) = p.receive(id, 1 + random(400_000), now);
                            covered.push((at, at + usable));
                            if done {
                                p.release(id, now);
                            }
                        }
                    }
                }
                p.tick(now);
            }
            covered.retain(|c| c.0 < c.1);
            covered.sort_unstable();
            let mut at = 0;
            for (start, end) in covered {
                assert_eq!(start, at, "seed {seed}");
                at = end;
            }
            assert_eq!(at, total, "seed {seed}");
        }
    }

    /// Runs the pace against a host for a minute.
    fn settle(mut pace: Pace, speed: impl Fn(usize) -> f64) -> Pace {
        let mut received = 0.0;
        for step in 1..240 {
            received += speed(pace.connections()) * 0.25;
            pace.tick(step as f64 * 0.25, pace.connections(), received as u64);
        }
        pace
    }

    #[test]
    fn connections_grow_only_while_they_help() {
        // each connection is capped: more help
        let pace = settle(Pace::new(None), |n| n as f64 * 1e6);
        assert_eq!(pace.connections(), MAX_CONNECTIONS);
        // the line is full
        let pace = settle(Pace::new(None), |_| 50e6);
        assert_eq!(pace.connections(), INITIAL_CONNECTIONS);
        // a limit the host told us
        let pace = settle(Pace::new(Some(4)), |n| n as f64 * 1e6);
        assert_eq!(pace.connections(), 4);
    }

    #[test]
    fn a_passing_refusal_is_not_a_limit() {
        let mut pace = Pace::new(None);
        pace.tick(1.0, 8, 0);
        // an outage cuts all of them at once
        for open in (0..8).rev() {
            assert!(pace.refused(2.0, open, None) > 0.0);
        }
        assert_eq!(pace.connections(), 8);
        // a host that keeps refusing means it
        for now in 3..5 {
            pace.refused(now as f64, 4, None);
        }
        assert_eq!(pace.connections(), 4);
    }

    #[test]
    fn refusals_settle_on_what_the_host_accepts() {
        let mut pace = Pace::new(None);
        // three of eight are accepted
        for open in (3..8).rev() {
            pace.refused(0.1, open, None);
        }
        assert_eq!(pace.connections(), 3);
        let (mut now, mut tries) = (0.1, 0);
        while now < 600.0 {
            now += 0.5;
            pace.tick(now, 3, 0);
            if pace.connections() > 3 {
                tries += 1;
                pace.refused(now, 3, None);
            }
        }
        assert!((3..8).contains(&tries), "{tries} tries in ten minutes");
        // the limit is lifted
        for step in 0..1200 {
            pace.tick(now + step as f64 * 0.5, pace.connections(), 0);
        }
        assert_eq!(pace.connections(), INITIAL_CONNECTIONS);
    }
}
