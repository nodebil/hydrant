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
/// A long range is fetched in pieces a connection takes this many seconds for,
/// smaller ones near the end: one that is cut short has to close, and on a far
/// server a new one takes seconds to get as fast.
const PIECE_SECONDS: f64 = 8.0;
const PIECE: u64 = 8 * 1024 * 1024;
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
/// The least a request gets to be answered: a late answer is not a refusal.
const ANSWER_MIN: f64 = 3.0;
/// Past this another connection may open and fetch its range: the first to
/// deliver keeps it.
const LATE: f64 = 1.0;
/// A range done sooner than this keeps its tail until the connection that
/// should take it over delivers: a new one can take seconds, or never answer.
const TAIL: f64 = 10.0;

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
    /// The connection that still has this range, until this one delivers.
    lender: Option<u64>,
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
    lender: Option<u64>,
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

    fn open(&mut self, id: u64, span: Span, lender: Option<u64>, now: f64) {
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
                lender,
            },
        );
    }

    /// Gives `id` the gap that starts at `start`: its request was answered
    /// after `took` seconds.
    pub fn place(&mut self, id: u64, start: u64, now: f64, took: f64) -> Option<Span> {
        let index = self.gaps.iter().position(|gap| gap.0 == start)?;
        let span = self.gaps.swap_remove(index);
        self.open(id, span, None, now);
        self.conns.get_mut(&id)?.first_byte_at = Some(now);
        self.startup = took;
        Some(span)
    }

    /// Work for a new connection; `None` when none is worth one.
    pub fn assign(&mut self, id: u64, now: f64, may_split: bool) -> Option<Assigned> {
        let in_pieces = may_split && self.min_split.is_none();
        let most = ((self.usual * PIECE_SECONDS) as u64).max(2 * PIECE);
        if self.gaps.is_empty() {
            if !may_split {
                return None;
            }
            let work = self
                .relieve(now)
                .or_else(|| self.split(now))
                .or_else(|| self.take_over(now))?;
            let whole = work.lender.is_some() || work.evicted.is_some();
            if whole || !in_pieces || work.span.1 - work.span.0 <= 2 * most {
                self.open(id, work.span, work.lender, now);
                return Some(work);
            }
            self.gaps.push(work.span);
        }
        let left = self.gaps.iter().map(|gap| gap.1 - gap.0).sum::<u64>();
        let largest = (0..self.gaps.len()).max_by_key(|i| self.gaps[*i].1 - self.gaps[*i].0)?;
        let (start, mut end) = self.gaps.swap_remove(largest);
        let piece = (left / (self.conns.len() as u64 + 1)).clamp(PIECE, most);
        if in_pieces && end - start > piece + piece / 2 {
            let cut = start + piece - piece % ALIGNMENT;
            self.gaps.push((cut, end));
            end = cut;
        }
        self.open(id, (start, end), None, now);
        Some(Assigned {
            span: (start, end),
            evicted: None,
            lender: None,
        })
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
            ANSWER_MIN
        };
        (3.0 * self.startup).max(least)
    }

    /// Not worth splitting: it is to be taken over whole.
    fn abandoned(&self, conn: &Conn, now: f64) -> bool {
        conn.first_byte_at.is_none()
            && self.startup > 0.0
            && now - conn.opened_at > self.patience(conn)
    }

    /// Lent its tail, or was lent its range: neither can be cut again yet.
    fn lending(&self, id: u64) -> bool {
        self.conns[&id].lender.is_some() || self.conns.values().any(|c| c.lender == Some(id))
    }

    fn late(&self, conn: &Conn, now: f64) -> bool {
        conn.first_byte_at.is_none()
            && self.startup > 0.0
            && now - conn.opened_at > (3.0 * self.startup).max(LATE)
    }

    /// The range of a request that is late to be answered, which keeps it
    /// until this connection delivers. One that was to do so and is late
    /// itself is out.
    fn relieve(&mut self, now: f64) -> Option<Assigned> {
        let borrower = |id| self.conns.values().find(|c| c.lender == Some(id));
        let (id, span) = self
            .conns
            .iter()
            .filter(|(id, c)| {
                c.lender.is_none()
                    && c.remaining() > 0
                    && self.late(c, now)
                    && borrower(**id).is_none_or(|b| self.late(b, now))
            })
            .max_by_key(|(_, c)| c.remaining())
            .map(|(id, c)| (*id, (c.pos, c.end)))?;
        if let Some(late) = self.conns.values_mut().find(|c| c.lender == Some(id)) {
            late.end = late.pos;
            late.lender = None;
        }
        Some(Assigned {
            span,
            evicted: None,
            lender: Some(id),
        })
    }

    /// The tail of the range that would finish last, cut where both halves
    /// should finish together.
    fn split(&mut self, now: f64) -> Option<Assigned> {
        let usual = self.usual;
        let eta = |c: &Conn| c.remaining() as f64 / c.measured(now).unwrap_or(usual).max(1.0);
        let victim = self
            .conns
            .iter()
            .filter(|(id, c)| {
                c.remaining() >= 2 * self.least(c.measured(now))
                    && !self.abandoned(c, now)
                    && !self.lending(**id)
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
        let lender = conn
            .measured(now)
            .is_some_and(|speed| (conn.remaining() as f64) < speed * TAIL)
            .then_some(victim);
        if lender.is_none() {
            conn.end = cut;
        }
        Some(Assigned {
            span,
            evicted: None,
            lender,
        })
    }

    /// All that is left of a range whose request was never answered, or of
    /// one too small to split whose connection is far slower than a new one
    /// should be.
    fn take_over(&mut self, now: f64) -> Option<Assigned> {
        let victim = self
            .conns
            .iter()
            .filter(|(id, c)| {
                c.remaining() > 0
                    && !c.held
                    && !self.lending(**id)
                    && now - c.opened_at > self.patience(c)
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
            lender: None,
        })
    }

    /// `id` delivers: the range lent to it is its own now, unless the lender
    /// got there first.
    fn settle(&mut self, id: u64) {
        let Some(conn) = self.conns.get_mut(&id) else {
            return;
        };
        let (Some(lender), start) = (conn.lender.take(), conn.pos) else {
            return;
        };
        match self.conns.get_mut(&lender) {
            Some(lender) if lender.pos <= start => lender.end = start,
            _ => self.conns.get_mut(&id).unwrap().end = start,
        }
    }

    /// Requests not answered whose range others fetched, and whether the host
    /// had its time to answer.
    pub fn needless(&self, now: f64) -> Vec<(u64, bool)> {
        let done = self.remaining() == 0;
        self.conns
            .iter()
            .filter(|(_, c)| c.first_byte_at.is_none() && c.remaining() == 0)
            .map(|(id, c)| (*id, self.abandoned(c, now)))
            .filter(|(_, ignored)| done || *ignored)
            .collect()
    }

    /// Records `len` bytes: how many of them `id` still owns, and whether its
    /// range is finished.
    pub fn receive(&mut self, id: u64, len: u64, now: f64) -> (u64, bool) {
        self.settle(id);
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
        let mut conn = self.conns.remove(&id)?;
        if let Some(borrower) = self.conns.values_mut().find(|c| c.lender == Some(id)) {
            borrower.lender = None;
            if conn.pos <= borrower.pos {
                conn.end = borrower.pos;
            } else {
                borrower.end = borrower.pos;
            }
        }
        if conn.remaining() > 0 && conn.lender.is_none() {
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

    /// Connections the host has not answered for longer than it takes.
    pub fn ignored(&self, now: f64) -> usize {
        self.conns.values().filter(|c| self.late(c, now)).count()
    }

    /// Bytes nobody has delivered yet.
    pub fn remaining(&self) -> u64 {
        self.gaps.iter().map(|g| g.1 - g.0).sum::<u64>()
            + self
                .conns
                .values()
                .filter(|c| c.lender.is_none())
                .map(Conn::remaining)
                .sum::<u64>()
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
/// For how long the speed is watched once the number is settled.
const WATCH: f64 = 4.0;
/// For how long too few of them may deliver before the speed counts anyway:
/// a host can let some of them stall for good.
const SHORT: f64 = 5.0;
/// Slower than it was with fewer connections: fewer are tried, and kept when
/// they are about as fast as the many.
const SLUMP: f64 = 0.9;
const AS_FAST: f64 = 0.95;
/// Seconds until the next such try, or the next try with more, doubling while
/// it brings nothing: one bad moment must not decide a whole game.
const AGAIN_WAIT: f64 = 60.0;
const MAX_AGAIN_WAIT: f64 = 600.0;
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
    /// The most to ever ask for.
    limit: usize,
    growing: bool,
    /// The speed each number of connections reached.
    levels: Vec<(usize, f64)>,
    /// Since when the settled speed is watched, and the bytes received then.
    watched: Option<(f64, u64)>,
    /// While fewer are tried: the number and speed before.
    fewer: Option<(usize, f64)>,
    fewer_at: f64,
    fewer_wait: f64,
    more_at: f64,
    more_wait: f64,
    /// Since when too few of the wanted number deliver, or too many.
    short: Option<f64>,
    /// The clock at the last tick.
    now: f64,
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
            limit: fixed.unwrap_or(MAX_CONNECTIONS).max(1),
            growing: fixed.is_none(),
            levels: Vec::new(),
            watched: None,
            fewer: None,
            fewer_at: 0.0,
            fewer_wait: AGAIN_WAIT,
            more_at: f64::INFINITY,
            more_wait: AGAIN_WAIT,
            short: None,
            now: 0.0,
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
        let left = |at: f64| (at - self.now).max(0.0);
        Pace {
            window: None,
            before: None,
            watched: None,
            fewer: None,
            fewer_at: left(self.fewer_at),
            more_at: left(self.more_at),
            short: None,
            now: 0.0,
            retry_at: self.retry_at.map(left),
            refused_at: f64::NEG_INFINITY,
            ..self.clone()
        }
    }

    /// Whether one more may open. Ignored ones hold no place among as many as
    /// the host was seen to serve.
    pub fn has_place(&self, open: usize, ignored: usize) -> bool {
        open < self.connections() || open - ignored < self.connections().min(self.proven)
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
    /// Wanting fewer closes none: they are not replaced when their range is done.
    pub fn tick(&mut self, now: f64, receiving: usize, received: u64) {
        self.now = now;
        if receiving >= self.proven.max(1) {
            self.proven = receiving;
            self.passing = 0;
        }
        if self.growing {
            return self.grow(now, receiving, received);
        }
        self.watch(now, receiving, received);
        if self.fewer.is_some() {
            return;
        }
        if let Some(at) = self.retry_at {
            if now >= at && receiving >= self.want {
                if self.want < self.cap {
                    self.want += 1;
                    self.watched = None;
                    self.retry_at = Some(now + ACCEPTED_WAIT);
                } else {
                    // it takes them all again: the limit may have passed
                    self.retry_at = None;
                    self.more_at = now + self.more_wait;
                }
            }
        } else if now >= self.more_at && self.want < self.limit {
            self.cap = self.limit;
            self.growing = true;
            (self.before, self.window) = (None, None);
        }
    }

    /// A connection or two reconnecting must not stop the measurement; more
    /// than wanted are still finishing their ranges.
    fn measurable(&mut self, now: f64, receiving: usize) -> bool {
        if (self.want * 3).div_ceil(4) <= receiving && receiving <= self.want {
            self.short = None;
            return true;
        }
        now - *self.short.get_or_insert(now) > SHORT
    }

    /// Tries fewer connections when they were faster before.
    fn watch(&mut self, now: f64, receiving: usize, received: u64) {
        if !self.measurable(now, receiving) {
            self.watched = None;
            return;
        }
        let (since, bytes) = *self.watched.get_or_insert((now + SETTLE, received));
        if now < since {
            self.watched = Some((since, received));
            return;
        }
        if now - since < WATCH {
            return;
        }
        (self.watched, self.short) = (None, None);
        let speed = (received - bytes) as f64 / (now - since);
        if let Some((connections, before)) = self.fewer.take() {
            if speed < before * AS_FAST {
                self.want = connections;
            } else {
                self.fewer_wait = AGAIN_WAIT;
            }
            return;
        }
        let best = self
            .levels
            .iter()
            .filter(|(connections, _)| *connections < self.want)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .copied();
        let Some((connections, best)) = best else {
            return;
        };
        if speed >= best * SLUMP || now < self.fewer_at {
            return;
        }
        self.fewer = Some((self.want, speed));
        self.want = connections;
        self.fewer_at = now + self.fewer_wait;
        self.fewer_wait = (self.fewer_wait * 2.0).min(MAX_AGAIN_WAIT);
        self.retry_at = None;
        self.more_at = now + self.more_wait;
    }

    fn grow(&mut self, now: f64, receiving: usize, received: u64) {
        if !self.measurable(now, receiving) {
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
        let short = self.short.take().is_some();
        match self.before {
            Some((connections, before)) if speed < before * GROWTH_GAIN => {
                self.want = connections;
                self.growing = false;
                self.more_at = now + self.more_wait;
                self.more_wait = (self.more_wait * 2.0).min(MAX_AGAIN_WAIT);
            }
            _ if short || self.want >= self.cap => self.growing = false,
            before => {
                if before.is_some() {
                    self.more_wait = AGAIN_WAIT;
                }
                self.levels.retain(|level| level.0 != self.want);
                self.levels.push((self.want, speed));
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
        assert_eq!(p.place(0, 0, 0.0, 0.01), Some((0, 64 * MIB)));
        for id in 1..4 {
            p.assign(id, 0.0, true).unwrap();
        }
        assert!(p.conns.values().all(|c| c.remaining() == 16 * MIB));
        assert_eq!(p.remaining(), 64 * MIB);
    }

    #[test]
    fn ranges_of_connections_that_never_answer_are_taken_over() {
        let mut p = plan(8 * MIB);
        p.place(0, 0, 0.0, 0.01);
        p.assign(1, 0.0, true).unwrap();
        // the first delivers its half in half a second, the second never answers
        p.receive(0, 1, 0.01);
        p.receive(0, 4 * MIB - 1, 0.5);
        p.release(0, 0.5);
        // its unanswered range is split while that one may still answer
        let split = p.assign(2, 0.6, true).unwrap();
        assert_eq!(split.span, (6 * MIB, 8 * MIB));
        p.receive(2, 1, 0.7);
        // fetched by another when it is late, kept until that one delivers
        let late = p.assign(3, 1.1, true).unwrap();
        assert_eq!((late.span, late.evicted), ((4 * MIB, 6 * MIB), None));
        assert_eq!(p.conns[&1].remaining(), 2 * MIB);
        p.receive(3, 1, 1.2);
        assert_eq!(p.conns[&1].remaining(), 0);
        // the host still has its time to answer before that is a refusal
        assert!(p.needless(2.9).is_empty());
        assert_eq!(p.needless(3.1), vec![(1, true)]);
        // a request never answered is given up on in seconds
        p.assign(4, 1.3, true).unwrap();
        assert!(p.silent(6.2).is_empty());
        assert_eq!(p.silent(6.4), vec![4]);
    }

    #[test]
    fn a_slow_connection_keeps_only_what_it_can_finish() {
        let mut p = plan(64 * MIB);
        p.place(0, 0, 0.0, 0.01);
        p.assign(1, 0.0, true).unwrap();
        // one connection at 6 MiB/s, one at half a MiB/s
        for step in 1..=8 {
            let now = step as f64 * 0.5;
            p.receive(0, MIB / 4, now);
            p.receive(1, 3 * MIB, now);
            p.tick(now);
        }
        let before = p.conns[&0].remaining();
        p.assign(2, 4.0, true).unwrap();
        assert!(p.conns[&0].remaining() < before / 4);
    }

    #[test]
    fn a_stuck_tail_is_taken_over() {
        let mut p = plan(40 * MIB);
        p.place(0, 0, 0.0, 0.01);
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

    #[test]
    fn a_long_range_is_fetched_in_pieces() {
        let mut p = plan(800 * MIB);
        p.place(0, 0, 0.0, 0.01);
        assert_eq!(p.assign(1, 0.0, true).unwrap().span, (400 * MIB, 416 * MIB));
        assert_eq!(p.assign(2, 0.0, true).unwrap().span, (416 * MIB, 432 * MIB));
        // not from a host that counts requests
        let mut p = Plan::new(vec![(0, 800 * MIB)], Some(MIB));
        p.place(0, 0, 0.0, 0.01);
        assert_eq!(p.assign(1, 0.0, true).unwrap().span, (400 * MIB, 800 * MIB));
    }

    #[test]
    fn a_tail_stays_with_its_connection_until_another_delivers() {
        let steady = || {
            let mut p = plan(40 * MIB);
            p.place(0, 0, 0.0, 0.3);
            for step in 1..=8 {
                p.receive(0, 2 * MIB, step as f64 * 0.5);
                p.tick(step as f64 * 0.5);
            }
            let cut = p.assign(1, 4.0, true).unwrap().span.0;
            assert_eq!(p.remaining(), 24 * MIB);
            (p, cut)
        };
        // it answers: the rest is its own
        let (mut p, cut) = steady();
        assert_eq!(p.receive(1, MIB, 4.5), (MIB, false));
        assert_eq!(p.conns[&0].end, cut);
        assert_eq!(p.remaining(), 23 * MIB);
        // it never does: the first one finishes the file alone
        let (mut p, _) = steady();
        assert_eq!(p.receive(0, 24 * MIB, 6.0), (24 * MIB, true));
        p.release(0, 6.0);
        assert_eq!((p.remaining(), p.needless(6.0)), (0, vec![(1, false)]));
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
            let total = 1 + random(200 * MIB);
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
        let mut received = 0;
        for step in 0..1200 {
            received += pace.connections() as u64 * 500_000;
            pace.tick(now + step as f64 * 0.5, pace.connections(), received);
        }
        assert_eq!(pace.connections(), MAX_CONNECTIONS);
    }

    /// Runs the pace for `seconds`, with the speed for a time and a number.
    fn run(pace: &mut Pace, seconds: usize, speed: impl Fn(f64, usize) -> f64) {
        let mut received = 0.0;
        for step in 1..=seconds * 4 {
            let now = step as f64 * 0.25;
            received += speed(now, pace.connections()) * 0.25;
            pace.tick(now, pace.connections(), received as u64);
        }
    }

    #[test]
    fn too_many_connections_are_taken_back() {
        // it looked faster with 32 at first, then the host slows down
        let mut pace = Pace::new(None);
        run(&mut pace, 40, |now, n| {
            if n > 16 && now > 12.0 {
                27e6
            } else {
                (n as f64 * 3e6).min(60e6)
            }
        });
        assert_eq!(pace.connections(), 16);
        // the same when many of the 32 stall and never deliver
        let mut pace = Pace::new(None);
        let mut received = 0.0;
        for step in 1..=160 {
            let n = pace.connections();
            received += 0.25 * if n > 16 { 27e6 } else { n as f64 * 3e6 };
            pace.tick(step as f64 * 0.25, n.min(20), received as u64);
        }
        assert_eq!(pace.connections(), 16);
        // slower for another reason: fewer don't help, so it goes back
        let mut pace = Pace::new(None);
        run(&mut pace, 40, |now, n| {
            n as f64 * if now > 20.0 { 0.5e6 } else { 1e6 }
        });
        assert_eq!(pace.connections(), MAX_CONNECTIONS);
    }

    #[test]
    fn a_bad_moment_does_not_decide_the_whole_download() {
        let each = |now: f64, n: usize| {
            n as f64
                * if (4.0..20.0).contains(&now) {
                    0.5e6
                } else {
                    1e6
                }
        };
        let mut pace = Pace::new(None);
        run(&mut pace, 20, each);
        assert_eq!(pace.connections(), INITIAL_CONNECTIONS);
        run(&mut pace, 200, |_, n| n as f64 * 1e6);
        assert_eq!(pace.connections(), MAX_CONNECTIONS);
        // the same in parts shorter than the wait
        let mut pace = Pace::new(None);
        run(&mut pace, 20, each);
        for _ in 0..10 {
            pace = pace.carried_over();
            run(&mut pace, 20, |_, n| n as f64 * 1e6);
        }
        assert_eq!(pace.connections(), MAX_CONNECTIONS);
    }
}
