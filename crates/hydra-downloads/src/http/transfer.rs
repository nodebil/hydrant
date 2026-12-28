//! Moves a file's missing bytes over several connections.
//!
//! One loop owns the decisions ([`super::plan`]): it opens connections, drops
//! silent ones and looks again every quarter of a second, so no byte waits
//! for an event that never comes. A connection that fails costs only itself.
//! One thread writes to the disk, so a busy disk never blocks a connection
//! before the buffers are full.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hydra_core::repacks::Downloader;
use reqwest::Response;
use reqwest::header::{HeaderMap, HeaderValue};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use super::plan::{Pace, Plan, Span};
use super::*;
use crate::connections;
use crate::range_state::{self, RangeState};
use crate::throttle::Throttle;

/// Set from the "Use Hydrant's downloader" switch; read when a download's
/// options are made, so a change applies to the downloads started after it.
static HYDRA_ENGINE: AtomicBool = AtomicBool::new(false);

pub fn use_hydra_engine(on: bool) {
    HYDRA_ENGINE.store(on, Ordering::Relaxed);
}

pub(super) fn hydra_engine() -> bool {
    HYDRA_ENGINE.load(Ordering::Relaxed)
}

/// Hydra's connection limit for a host. Hydrant's downloader finds its own.
pub(crate) fn hydra_limit(downloader: Downloader) -> Option<usize> {
    hydra_engine().then(|| connections::most_for(downloader))
}

const TICK: Duration = Duration::from_millis(250);
/// Large writes keep the file in few pieces, which hard drives need; the
/// connections share this much memory for them.
const WRITE_BUDGET: usize = 64 * 1024 * 1024;
const MIN_WRITE_BYTES: usize = 512 * 1024;
const MAX_WRITE_BYTES: usize = 4 * 1024 * 1024;
const WRITE_AFTER: Duration = Duration::from_secs(1);
/// Received bytes are counted for the progress in batches this big.
const COUNT_BYTES: u64 = 256 * 1024;
/// Zeros a drive without sparse files gets at a time, between checks for a
/// pause.
const FILL_STEP: usize = 16 * 1024 * 1024;
/// Full buffers that may wait for the disk, on top of one per connection.
const QUEUED_WRITES: usize = 8;
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(5);
/// Seconds without a byte before the whole attempt fails (and the caller gets
/// a new link and retries).
const DEAD_AFTER: f64 = 5.0;
const RETRY_DELAY: f64 = 0.5;
/// A connection cut off this soon was turned away rather than broken.
const TURNED_AWAY_WITHIN: f64 = 3.0;
const REPLACE_INTERVAL: f64 = 10.0;
const MAX_REPLACEMENTS: usize = 8;

pub(super) const STALLED: &str = "The download server stopped sending data";

pub(super) struct Transfer {
    pub url: String,
    pub headers: HeaderMap,
    /// The answer to the request for the first gap.
    pub first: Response,
    /// The seconds the first answer took.
    pub first_took: f64,
    pub file: PathBuf,
    /// The file's size, identity and the ranges already saved.
    pub state: RangeState,
    pub pace: Pace,
    pub min_split: Option<u64>,
    pub max_requests: usize,
    pub token: CancellationToken,
    pub throttle: Arc<Throttle>,
    pub before_complete: Option<BeforeComplete>,
}

/// How a connection ended.
enum End {
    /// Its range is delivered, or somebody else has it now.
    Done,
    /// Without a single byte.
    Refused(Fail),
    /// After some bytes.
    Broken(Fail),
    Aborted,
    /// The disk writer is gone.
    Disk,
    /// The redirect's target refused it: the range goes to the link itself.
    Again,
}

struct Shared {
    url: String,
    headers: HeaderMap,
    /// Where the link redirected the first request, and the headers that may
    /// go there; asked directly while it answers.
    direct: Option<(String, HeaderMap)>,
    direct_works: AtomicBool,
    tag: String,
    total: u64,
    plan: Mutex<Plan>,
    started: Instant,
    token: CancellationToken,
    throttle: Arc<Throttle>,
    disk: mpsc::Sender<(u64, Vec<u8>)>,
}

impl Shared {
    fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    fn plan(&self) -> std::sync::MutexGuard<'_, Plan> {
        self.plan.lock().unwrap()
    }

    /// The bytes a connection collects before handing them to the disk.
    fn write_bytes(&self) -> usize {
        (WRITE_BUDGET / self.plan().conns.len().max(1)).clamp(MIN_WRITE_BYTES, MAX_WRITE_BYTES)
    }
}

/// The redirect target of the first response, with the headers reqwest itself
/// would send there: credentials stay with their own host.
fn redirect_target(
    url: &str,
    first: &Response,
    headers: &HeaderMap,
) -> Option<(String, HeaderMap)> {
    let link = reqwest::Url::parse(url).ok()?;
    let target = first.url();
    if target.as_str() == url {
        return None;
    }
    let mut headers = headers.clone();
    let same_host = link.host_str() == target.host_str()
        && link.port_or_known_default() == target.port_or_known_default();
    if !same_host {
        for name in [
            "authorization",
            "cookie",
            "proxy-authorization",
            "www-authenticate",
        ] {
            headers.remove(name);
        }
    }
    Some((target.to_string(), headers))
}

impl HttpDownloader {
    /// Downloads every missing byte. `Ok` only once the whole file is on the
    /// disk; whatever arrived before an error is saved. The pace comes back
    /// for the host's next file.
    pub(super) async fn transfer(&self, job: Transfer) -> (Pace, Result<(), Fail>) {
        let Transfer {
            url,
            headers,
            first,
            first_took,
            file: path,
            state,
            mut pace,
            min_split,
            max_requests,
            token,
            throttle,
            before_complete,
        } = job;
        let (file, sparse) = match open_for_ranges(&path) {
            Ok((file, sparse)) => (Arc::new(file), sparse),
            Err(error) => return (pace, Err(Fail::Other(error.to_string()))),
        };
        let gaps = range_state::missing(&state)
            .into_iter()
            .map(|[start, end]| (start, end))
            .collect::<Vec<Span>>();
        let first_start = gaps.first().map_or(0, |gap| gap.0);
        let (disk, writes) = mpsc::channel(QUEUED_WRITES);
        let direct = redirect_target(&url, &first, &headers);
        let shared = Arc::new(Shared {
            direct_works: AtomicBool::new(direct.is_some()),
            direct,
            url,
            headers,
            tag: state.validator.clone(),
            total: state.total,
            plan: Mutex::new(Plan::new(gaps, min_split)),
            started: Instant::now(),
            token: token.clone(),
            throttle,
            disk,
        });
        let saved = Arc::new(Mutex::new(state));
        // before the first write: a file this long must never look complete
        if let Err(error) = checkpoint(&file, &path, &saved) {
            return (pace, Err(Fail::Other(error)));
        }
        let writer = {
            let (file, saved, token) = (file.clone(), saved.clone(), token.clone());
            tokio::task::spawn_blocking(move || write_ranges(&file, writes, &saved, sparse, &token))
        };

        let result = self
            .run_transfer(
                &shared,
                (first, first_took),
                first_start,
                &mut pace,
                max_requests,
                &|| {
                    let (file, path, saved) = (file.clone(), path.clone(), saved.clone());
                    tokio::task::spawn_blocking(move || {
                        if let Err(error) = checkpoint(&file, &path, &saved) {
                            log::warn!(
                                "[JsHttpDownloader] Could not save the download's progress: {error}"
                            );
                        }
                    })
                },
            )
            .await;
        // the last sender goes: the writer finishes what is queued
        drop(shared);
        let written = writer
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| format!("Could not write the downloaded file: {e}")));
        let finish = {
            let (file, path, saved) = (file.clone(), path.clone(), saved.clone());
            tokio::task::spawn_blocking(move || checkpoint(&file, &path, &saved)).await
        };
        let finished = finish.map_err(|e| e.to_string()).and_then(|r| r);
        if let Err(error) = written.and(finished) {
            return (pace, Err(Fail::Other(error)));
        }
        if let Err(error) = result {
            return (pace, Err(error));
        }
        if !range_state::missing(&saved.lock().unwrap()).is_empty() {
            return (
                pace,
                Err(Fail::Retryable(
                    "The download ended with bytes missing".into(),
                )),
            );
        }
        // closed first: closing can still change the times a receipt records
        drop(file);
        finish_sparse(&path);
        if let Some(hook) = before_complete
            && let Err(error) = hook(&path)
        {
            return (pace, Err(Fail::Other(error)));
        }
        range_state::remove(&path);
        (pace, Ok(()))
    }

    async fn run_transfer(
        &self,
        shared: &Arc<Shared>,
        (first, first_took): (Response, f64),
        first_start: u64,
        pace: &mut Pace,
        max_requests: usize,
        save: &(dyn Fn() -> JoinHandle<()> + Send + Sync),
    ) -> Result<(), Fail> {
        let mut set: JoinSet<(u64, End)> = JoinSet::new();
        let mut stops: HashMap<u64, CancellationToken> = HashMap::new();
        let mut silenced: HashSet<u64> = HashSet::new();
        let mut last_error: Option<Fail> = None;
        let mut failure: Option<Fail> = None;
        let mut open_at = 0.0;
        let (mut next_id, mut requests, mut most) = (1u64, 1usize, 1usize);
        let (mut replaced_at, mut replacements) = (0.0, 0);
        let (mut saving, mut saved_at, mut saved_bytes) =
            (None::<JoinHandle<()>>, Instant::now(), 0);
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let spawn = |set: &mut JoinSet<(u64, End)>,
                     stops: &mut HashMap<u64, CancellationToken>,
                     id: u64,
                     span: Span,
                     first: Option<Response>| {
            let stop = CancellationToken::new();
            stops.insert(id, stop.clone());
            let (this, shared) = (self.clone(), shared.clone());
            set.spawn(async move { (id, this.fetch_range(&shared, id, span, first, stop).await) });
        };
        let placed = shared.plan().place(0, first_start, 0.0, first_took);
        if let Some(span) = placed {
            spawn(&mut set, &mut stops, 0, span, Some(first));
        }

        loop {
            let stopping = failure.is_some() || shared.token.is_cancelled();
            for (id, ignored) in shared.plan().needless(shared.now()) {
                if let Some(stop) = stops.get(&id) {
                    if ignored {
                        silenced.insert(id);
                    }
                    stop.cancel();
                }
            }
            while !stopping
                && shared.now() >= open_at
                && pace.has_place(set.len(), shared.plan().ignored(shared.now()))
            {
                let now = shared.now();
                let Some(work) = shared.plan().assign(next_id, now, requests < max_requests) else {
                    break;
                };
                if let Some(id) = work.evicted
                    && let Some(stop) = stops.get(&id)
                {
                    // never answered: the host is ignoring it, a refusal
                    if shared
                        .plan()
                        .conns
                        .get(&id)
                        .is_some_and(|c| c.first_byte_at.is_none())
                    {
                        silenced.insert(id);
                    }
                    stop.cancel();
                }
                spawn(&mut set, &mut stops, next_id, work.span, None);
                next_id += 1;
                requests += 1;
                most = most.max(set.len());
            }
            if set.is_empty() && (stopping || shared.plan().remaining() == 0) {
                break;
            }

            tokio::select! {
                Some(joined) = set.join_next() => {
                    let (id, end) = match joined {
                        Ok(ended) => ended,
                        // its range would stay reserved: end the attempt
                        Err(error) => {
                            failure.get_or_insert(Fail::Retryable(error.to_string()));
                            shared.token.cancel();
                            continue;
                        }
                    };
                    stops.remove(&id);
                    let now = shared.now();
                    let (conn, others_deliver, answering) = {
                        let mut plan = shared.plan();
                        let conn = plan.release(id, now);
                        (conn, plan.receiving() > 0 && now - plan.last_byte_at < 2.0, plan.receiving())
                    };
                    let timed_out = silenced.remove(&id);
                    let first_byte_at = conn.and_then(|c| c.first_byte_at);
                    let end = match end {
                        End::Done if timed_out => {
                            let stalled = Fail::Retryable(STALLED.into());
                            if first_byte_at.is_some() { End::Broken(stalled) } else { End::Refused(stalled) }
                        }
                        end => end,
                    };
                    match end {
                        End::Done | End::Aborted | End::Again => {}
                        // the writer stops filling for a pause or a reconnect
                        End::Disk if shared.token.is_cancelled() => {}
                        End::Disk => {
                            // the writer's own error is the one to show
                            failure.get_or_insert(Fail::other("Could not write the downloaded file"));
                            shared.token.cancel();
                        }
                        End::Refused(error) | End::Broken(error) => {
                            let young = first_byte_at.is_none_or(|at| now - at < TURNED_AWAY_WITHIN);
                            let answered = matches!(error, Fail::RangeStatus { .. } | Fail::RangeUnsupported(_));
                            // With everything down it is the network, not a limit.
                            if !set.is_empty() && young && (answered || others_deliver) {
                                let after = match &error {
                                    Fail::RangeStatus { retry_after, .. } => parse_retry_after(retry_after.as_deref())
                                        .map(|d| d.min(MAX_RETRY_AFTER).as_secs_f64()),
                                    _ => None,
                                };
                                // what the host takes is what it answers, when it ignores the rest
                                let open = if timed_out && first_byte_at.is_none() { answering } else { set.len() };
                                log::info!("[JsHttpDownloader] Connection refused ({}); {open} answered", error.message());
                                open_at = now + pace.refused(now, open, after);
                            } else {
                                log::info!("[JsHttpDownloader] Connection lost ({}); {} stay open", error.message(), set.len());
                                if !others_deliver {
                                    open_at = now + RETRY_DELAY;
                                }
                            }
                            // nobody left, and the server said no
                            if set.is_empty() && answered {
                                failure = Some(error.clone());
                            }
                            last_error = Some(error);
                        }
                    }
                }
                _ = ticker.tick() => {
                    let now = shared.now();
                    let mut plan = shared.plan();
                    plan.tick(now);
                    let idle = now - plan.last_byte_at;
                    for id in plan.silent(now) {
                        if let Some(stop) = stops.get(&id) && silenced.insert(id) {
                            stop.cancel();
                        }
                    }
                    if replacements < MAX_REPLACEMENTS && requests < max_requests
                        && now - replaced_at > REPLACE_INTERVAL
                        && let Some(id) = plan.crawling(now)
                        && let Some(stop) = stops.get(&id)
                    {
                        log::info!("[JsHttpDownloader] Replacing a connection far slower than the others");
                        stop.cancel();
                        replaced_at = now;
                        replacements += 1;
                    }
                    pace.tick(now, plan.receiving(), plan.received);
                    if idle < DEAD_AFTER {
                        // data since the last error: it is history
                        if idle < 1.0 { last_error = None; }
                    } else if failure.is_none() && plan.remaining() > 0
                        && plan.conns.values().all(|c| !c.held)
                        && let Some(error) = last_error.take()
                    {
                        failure = Some(error);
                        shared.token.cancel();
                    }
                    let received = plan.received;
                    drop(plan);
                    if saved_at.elapsed() >= CHECKPOINT_INTERVAL && received > saved_bytes
                        && saving.as_ref().is_none_or(JoinHandle::is_finished)
                    {
                        (saving, saved_at, saved_bytes) = (Some(save()), Instant::now(), received);
                    }
                }
            }
        }
        if let Some(saving) = saving {
            let _ = saving.await;
        }
        if let Some(error) = failure {
            return Err(error);
        }
        if shared.token.is_cancelled() {
            return Err(Fail::Aborted);
        }
        let (seconds, received) = (shared.now().max(0.001), shared.plan().received);
        log::info!(
            "[JsHttpDownloader] Received {received} bytes in {seconds:.1}s ({:.1} MB/s): {requests} requests, up to {most} connections",
            received as f64 / seconds / 1e6
        );
        Ok(())
    }

    /// One request: `span` was assigned to `id`, but others may take its tail.
    async fn fetch_range(
        &self,
        shared: &Shared,
        id: u64,
        span: Span,
        first: Option<Response>,
        stop: CancellationToken,
    ) -> End {
        let direct = shared
            .direct
            .as_ref()
            .filter(|_| shared.direct_works.load(Ordering::Relaxed));
        let mut response = match first {
            Some(response) => response,
            None => {
                let (url, mut headers) = match direct {
                    Some((url, headers)) => (url, headers.clone()),
                    None => (&shared.url, shared.headers.clone()),
                };
                let range = format!("bytes={}-{}", span.0, span.1 - 1);
                headers.insert("range", HeaderValue::from_str(&range).unwrap());
                if !is_weak(&shared.tag)
                    && let Ok(tag) = HeaderValue::from_str(&shared.tag)
                {
                    headers.insert("if-range", tag);
                }
                let request = self.inner.client.get(url).headers(headers).send();
                let response = tokio::select! {
                    biased;
                    _ = shared.token.cancelled() => return End::Aborted,
                    _ = stop.cancelled() => return End::Done,
                    r = request => match r {
                        Ok(response) => response,
                        Err(error) => return End::Refused(network(error)),
                    },
                };
                let code = response.status().as_u16();
                let matches = same_resource(&shared.tag, &response)
                    && range_served(&response, span.0, span.1 - 1)
                        .is_some_and(|(_, total)| total == shared.total);
                // a signed target may expire, or serve once, before the link
                // does; a busy one is only busy
                let expired = matches!(code, 401 | 403 | 404 | 410) || (code < 400 && !matches);
                if direct.is_some() && expired {
                    log::info!(
                        "[JsHttpDownloader] The redirect target stopped answering (HTTP {}); asking the link",
                        response.status().as_u16()
                    );
                    shared.direct_works.store(false, Ordering::Relaxed);
                    return End::Again;
                }
                if response.status().as_u16() >= 400 {
                    return End::Refused(Fail::RangeStatus {
                        code: response.status().as_u16(),
                        retry_after: header(&response, "retry-after").map(str::to_string),
                    });
                }
                if !same_resource(&shared.tag, &response) {
                    log::info!(
                        "[JsHttpDownloader] Unexpected answer: {}",
                        describe(&response)
                    );
                    return End::Refused(Fail::RangeUnsupported(
                        "The download server stopped serving matching byte ranges".into(),
                    ));
                }
                response
            }
        };
        // where the server stops, which may be short of the range
        let served_end = match range_served(&response, span.0, span.1 - 1) {
            Some((end, total)) if total == shared.total => end,
            _ => {
                log::info!(
                    "[JsHttpDownloader] Unexpected answer: {}",
                    describe(&response)
                );
                return End::Refused(Fail::RangeUnsupported(
                    "The download server stopped serving matching byte ranges".into(),
                ));
            }
        };

        let (mut at, mut got, mut uncounted) = (span.0, span.0, 0);
        let mut buffer: Vec<u8> = Vec::new();
        let mut write_bytes = MIN_WRITE_BYTES;
        let mut write_at = tokio::time::Instant::now();
        let end = loop {
            let chunk = tokio::select! {
                biased;
                _ = shared.token.cancelled() => break End::Aborted,
                _ = stop.cancelled() => break End::Done,
                chunk = response.chunk() => chunk,
                _ = tokio::time::sleep_until(write_at), if !buffer.is_empty() => {
                    if !self.hand_over(shared, id, &mut at, &mut buffer).await {
                        break End::Disk;
                    }
                    continue;
                }
            };
            let chunk = match chunk {
                Ok(Some(chunk)) => chunk,
                // all the server said it would send: the rest is a gap again
                Ok(None) if got == served_end => break End::Done,
                Ok(None) => {
                    break End::Broken(Fail::Retryable(
                        "Byte range ended before its expected size".into(),
                    ));
                }
                Err(error) => break End::Broken(network(error)),
            };
            got += chunk.len() as u64;
            let (usable, done) = shared.plan().receive(id, chunk.len() as u64, shared.now());
            if usable > 0 {
                if buffer.is_empty() {
                    write_at = tokio::time::Instant::now() + WRITE_AFTER;
                    write_bytes = shared.write_bytes();
                    buffer.reserve_exact(write_bytes.max(usable as usize));
                }
                buffer.extend_from_slice(&chunk[..usable as usize]);
                uncounted += usable;
                if uncounted >= COUNT_BYTES {
                    self.count_received(std::mem::take(&mut uncounted));
                }
            }
            if done {
                break End::Done;
            }
            if shared.throttle.is_limited() {
                shared.plan().hold(id, true, shared.now());
                shared.throttle.wait(usable as usize, &shared.token).await;
                shared.plan().hold(id, false, shared.now());
            }
            if buffer.len() >= write_bytes
                && !self.hand_over(shared, id, &mut at, &mut buffer).await
            {
                break End::Disk;
            }
        };
        self.count_received(uncounted);
        // every counted byte reaches the disk, however the connection ended
        if !self.hand_over(shared, id, &mut at, &mut buffer).await {
            return End::Disk;
        }
        if matches!(end, End::Done) && got == served_end {
            // reading to the end lets the next request reuse the connection
            let _ = tokio::time::timeout(Duration::from_millis(50), response.chunk()).await;
        }
        end
    }

    /// Starts the download over several connections when it is worth it.
    /// `None` once the file is done, else the response the single stream
    /// goes on with.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn ranges(
        &self,
        url: String,
        request_headers: HeaderMap,
        file: PathBuf,
        start_byte: u64,
        save_path: PathBuf,
        used_fallback: bool,
        token: CancellationToken,
        options: &Options,
    ) -> Result<Option<Response>, Fail> {
        let saved = self.lock().saved_range_state.clone();
        let disabled = self.lock().parallel_ranges_disabled;
        let several = !disabled
            && options.allow_parallel_ranges
            && options.parallel_range_connections != Some(1);
        let mut use_ranges = saved.is_some() || several;
        // Saved bytes the server can't vouch for are compared with its own.
        let saved_end = match saved.as_ref() {
            Some(saved) if is_weak(&saved.validator) => saved.ranges.first().copied(),
            None if use_ranges && start_byte > 0 => Some([0, start_byte]),
            _ => None,
        };
        if let Some(range) = saved_end {
            let total = saved.as_ref().map(|s| s.total);
            let verified = self
                .saved_bytes_match(&url, &request_headers, &file, range, total, &token)
                .await?;
            if !verified && saved.is_some() {
                return Err(Fail::other(CANNOT_RESUME_RANGES));
            }
            use_ranges = verified;
        }

        let mut response;
        let if_range = request_headers
            .get("if-range")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if use_ranges {
            let first_gap = saved
                .as_ref()
                .and_then(|s| range_state::missing(s).first().copied());
            let range_end = first_gap.map_or(MAX_SAFE_INTEGER, |gap| gap[1] - 1);
            let requested = match first_gap {
                Some(_) => format!("bytes={start_byte}-{range_end}"),
                None => format!("bytes={start_byte}-"),
            };
            let mut headers = request_headers.clone();
            headers.insert("range", HeaderValue::from_str(&requested).unwrap());
            let mut asked = Instant::now();
            response = self.fetch(&url, &headers, &token).await?;
            let mut first_took = asked.elapsed().as_secs_f64();
            // Some servers answer an open range with the whole file and only
            // honor one with an end.
            if response.status() == StatusCode::OK
                && start_byte == 0
                && header(&response, "accept-ranges").is_some_and(|r| r.trim() == "bytes")
                && let Some(length) = response
                    .content_length()
                    .filter(|l| *l >= MIN_PARALLEL_BYTES)
            {
                let bounded = format!("bytes=0-{}", length - 1);
                headers.insert("range", HeaderValue::from_str(&bounded).unwrap());
                asked = Instant::now();
                if let Ok(second) = self.fetch(&url, &headers, &token).await
                    && range_total(&second, 0, length - 1) == Some(length)
                {
                    first_took = asked.elapsed().as_secs_f64();
                    response = second;
                }
            }
            self.track_resume_capability(&response, Some(&requested), if_range.as_deref());
            let served = range_served(&response, start_byte, range_end);
            let total = served.map(|(_, total)| total);
            // all the rest in this response: the single stream can use it
            let full_range_response = served.is_some_and(|(stop, total)| stop == total);
            if let Some(saved) = saved.as_ref()
                && (total != Some(saved.total) || !same_resource(&saved.validator, &response))
            {
                log::info!(
                    "[JsHttpDownloader] Unexpected answer on resume: {}",
                    describe(&response)
                );
                if response.status().as_u16() >= 400 {
                    return Err(status_error(&response));
                }
                return Err(Fail::other(CANNOT_RESUME_RANGES));
            }
            if let Some(total) = total
                && (saved.is_some() || total - start_byte >= MIN_PARALLEL_BYTES)
                && !is_html(&response)
            {
                if options.expected_size.is_some_and(|e| e != total) {
                    return Err(Fail::other(
                        "The download server returned a different file size. Keeping the partial file.",
                    ));
                }
                let fresh = start_byte == 0 && saved.is_none();
                let actual = self.resolve_output_path(
                    &response,
                    &file,
                    &save_path,
                    used_fallback,
                    fresh,
                    options,
                );
                self.persist_resource_identity(&actual)?;
                if fresh {
                    std::fs::write(&actual, b"").map_err(|e| Fail::Other(e.to_string()))?;
                }
                let state = saved.unwrap_or_else(|| {
                    transfer::fresh_state(
                        &response,
                        total,
                        start_byte,
                        options.resource_id.as_deref(),
                    )
                });
                let previous_bytes = {
                    let mut s = self.lock();
                    s.file_size = total;
                    s.resource_validator =
                        Some(state.validator.clone()).filter(|tag| !is_weak(tag));
                    s.bytes_downloaded
                };
                let host = response.url().host_str().unwrap_or_default().to_string();
                let (min_split, connections, max_requests) = tuning(options, total);
                let pace = self.pace_for(&host, connections, disabled);
                log::info!(
                    "[JsHttpDownloader] Downloading {total} bytes over {} connections",
                    pace.connections()
                );
                let (pace, result) = Box::pin(
                    self.transfer(Transfer {
                        url,
                        headers: request_headers,
                        first: response,
                        first_took,
                        file: actual.clone(),
                        state,
                        pace,
                        min_split,
                        max_requests,
                        token,
                        throttle: options
                            .throttle
                            .clone()
                            .unwrap_or_else(|| self.inner.throttle.clone()),
                        before_complete: options.before_complete.clone(),
                    }),
                )
                .await;
                // an expired link refuses everybody: that says nothing about
                // the host's limit
                let expired = matches!(
                    result,
                    Err(Fail::RangeStatus {
                        code: 401 | 403 | 404 | 410,
                        ..
                    })
                );
                if !disabled && connections.is_none() {
                    *self.inner.pace.lock().unwrap() =
                        (!expired).then(|| (host, pace.carried_over()));
                }
                if let Err(error) = result {
                    let committed = range_state::downloaded_bytes(&actual).unwrap_or(0);
                    let saved = range_state::read(&actual).ok().flatten();
                    let mut s = self.lock();
                    s.bytes_downloaded = committed;
                    s.saved_range_state = saved;
                    s.attempt_bytes_received = committed.saturating_sub(previous_bytes);
                    s.reset_speed_tracking();
                    return Err(error);
                }
                self.lock().mark_complete();
                return Ok(None);
            }
            if response.status() == StatusCode::PARTIAL_CONTENT
                && (!full_range_response || saved_end.is_some())
            {
                response = self.fetch(&url, &request_headers, &token).await?;
                let range = request_headers
                    .get("range")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                self.track_resume_capability(&response, range.as_deref(), if_range.as_deref());
            }
        } else {
            response = self.fetch(&url, &request_headers, &token).await?;
            let range = request_headers
                .get("range")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            self.track_resume_capability(&response, range.as_deref(), if_range.as_deref());
        }
        Ok(Some(response))
    }

    /// The connections to start with: the host's own limit, what it took for
    /// the previous file, or the default.
    fn pace_for(&self, host: &str, connections: Option<usize>, disabled: bool) -> Pace {
        if disabled {
            return Pace::new(Some(1));
        }
        if let Some(connections) = connections {
            return Pace::new(Some(connections));
        }
        match self.inner.pace.lock().unwrap().as_ref() {
            Some((known, pace)) if known == host => pace.clone(),
            _ => Pace::new(None),
        }
    }

    /// Whether the end of a saved range is what the server has there; false
    /// when the server can't tell (it serves no ranges).
    async fn saved_bytes_match(
        &self,
        url: &str,
        request_headers: &HeaderMap,
        file: &Path,
        [start, end]: range_state::SavedRange,
        expected_total: Option<u64>,
        token: &CancellationToken,
    ) -> Result<bool, Fail> {
        let from = end.saturating_sub(RESUME_OVERLAP_BYTES).max(start);
        let mut headers = request_headers.clone();
        headers.remove("if-range");
        headers.insert(
            "range",
            HeaderValue::from_str(&format!("bytes={from}-{}", end - 1)).unwrap(),
        );
        let mut response = self.fetch(url, &headers, token).await?;
        if response.status().as_u16() >= 400 && response.status().as_u16() != 416 {
            return Err(status_error(&response));
        }
        let Some(total) = range_total(&response, from, end - 1) else {
            return Ok(false);
        };
        if expected_total.is_some_and(|e| e != total) {
            return Err(Fail::other(CANNOT_RESUME_RANGES));
        }
        // a whole file without saved ranges is the single stream's to finish
        if expected_total.is_none() && total <= end {
            return Ok(false);
        }
        let mut saved = File::open(file).map_err(|e| Fail::Other(e.to_string()))?;
        let mut offset = from;
        while offset < end {
            self.lock().pending_read_since = Some(Instant::now());
            let chunk = tokio::select! {
                c = response.chunk() => c.map_err(network),
                _ = token.cancelled() => Err(Fail::Aborted),
            };
            self.lock().pending_read_since = None;
            let Some(chunk) = chunk? else {
                return Err(Fail::Retryable(
                    "Byte range ended before its expected size".into(),
                ));
            };
            verify_prefix_chunk(&mut saved, &chunk, offset)?;
            offset += chunk.len() as u64;
        }
        Ok(true)
    }

    /// Queues the buffer for the disk; false when the writer is gone.
    async fn hand_over(
        &self,
        shared: &Shared,
        id: u64,
        at: &mut u64,
        buffer: &mut Vec<u8>,
    ) -> bool {
        if buffer.is_empty() {
            return true;
        }
        let data = std::mem::take(buffer);
        let offset = *at;
        *at += data.len() as u64;
        match shared.disk.try_send((offset, data)) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => false,
            Err(mpsc::error::TrySendError::Full(write)) => {
                shared.plan().hold(id, true, shared.now());
                let sent = shared.disk.send(write).await.is_ok();
                shared.plan().hold(id, false, shared.now());
                sent
            }
        }
    }

    fn count_received(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let mut s = self.lock();
        s.url_refresh_attempted = false;
        s.attempt_bytes_received += bytes;
        s.bytes_downloaded += bytes;
        s.is_reconnecting = false;
        s.update_speed();
    }
}

/// The smallest range worth a request, the connections a host allows and the
/// requests a file may take, from the options Hydra makes for the host.
/// Hydra gives a host that counts requests (VikingFile, GoFile) ranges far
/// bigger than its usual ones; such a file gets no more requests than Hydra
/// would make for it, or a few, over as many connections as the host takes.
pub(super) fn tuning(options: &Options, total: u64) -> (Option<u64>, Option<usize>, usize) {
    const FEWEST_REQUESTS: u64 = 8;
    match options.parallel_range_size {
        Some(size) if size > PARALLEL_RANGE_SIZE && options.max_parallel_ranges.is_none() => (
            Some(size / 16),
            options.parallel_range_connections,
            total.div_ceil(size).max(FEWEST_REQUESTS) as usize,
        ),
        size => (
            size,
            options.parallel_range_connections,
            options.max_parallel_ranges.unwrap_or(usize::MAX),
        ),
    }
}

/// Writes what the connections hand over until the last of them is gone.
fn write_ranges(
    file: &File,
    mut writes: mpsc::Receiver<(u64, Vec<u8>)>,
    saved: &Mutex<RangeState>,
    sparse: bool,
    token: &CancellationToken,
) -> std::io::Result<()> {
    let mut length = file.metadata()?.len();
    while let Some((offset, data)) = writes.blocking_recv() {
        // A drive without sparse files writes zeros up to any write past the
        // end, inside that one call: minutes for a far write. Written here,
        // they can stop for a pause. What is queued then is lost, and not
        // marked saved.
        while !sparse && length < offset {
            if token.is_cancelled() {
                return Ok(());
            }
            let step = (offset - length).min(FILL_STEP as u64) as usize;
            write_at(file, &vec![0; step], length)?;
            length += step as u64;
        }
        write_at(file, &data, offset)?;
        length = length.max(offset + data.len() as u64);
        range_state::mark_saved(
            &mut saved.lock().unwrap(),
            offset,
            offset + data.len() as u64,
        );
    }
    Ok(())
}

#[cfg(windows)]
fn write_at(file: &File, mut data: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        let written = file.seek_write(data, offset)?;
        if written == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        data = &data[written..];
        offset += written as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn write_at(file: &File, data: &[u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, data, offset)
}

/// fsyncs the file, then saves the ranges that were in it by then.
fn checkpoint(file: &File, path: &Path, saved: &Mutex<RangeState>) -> Result<(), String> {
    let snapshot = saved.lock().unwrap().clone();
    file.sync_data().map_err(|e| e.to_string())?;
    range_state::save(path, &snapshot)
}

/// NTFS fills the space before a write past the end with zeros, gigabytes of
/// them when connections start across the file. A sparse file skips that;
/// the flag says whether the drive has them.
/// shortcut: on Linux and macOS every drive counts as sparse; exFAT and FAT
/// there still fill inside the far write, measure the allocation if that
/// shows.
fn open_for_ranges(path: &Path) -> std::io::Result<(File, bool)> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let sparse = set_sparse(&file, true);
    Ok((file, sparse))
}

/// A whole file needs no sparse flag, and Windows does not mount an ISO that
/// has one.
pub(super) fn finish_sparse(path: &Path) {
    if let Ok(file) = OpenOptions::new().write(true).open(path) {
        let _ = set_sparse(&file, false);
    }
}

#[cfg(windows)]
fn set_sparse(file: &File, sparse: bool) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{FILE_SET_SPARSE_BUFFER, FSCTL_SET_SPARSE};
    let buffer = FILE_SET_SPARSE_BUFFER { SetSparse: sparse };
    let mut returned = 0;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as _,
            FSCTL_SET_SPARSE,
            &buffer as *const _ as *const _,
            std::mem::size_of::<FILE_SET_SPARSE_BUFFER>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        log::info!(
            "[JsHttpDownloader] Could not set the file's sparse flag to {sparse}: {}",
            std::io::Error::last_os_error()
        );
    }
    ok != 0
}

#[cfg(not(windows))]
fn set_sparse(_file: &File, _sparse: bool) -> bool {
    true
}

/// The tag a fresh download saves for its response.
pub(super) fn fresh_state(
    response: &Response,
    total: u64,
    saved_prefix: u64,
    resource_id: Option<&str>,
) -> RangeState {
    RangeState {
        version: 1,
        total,
        validator: resource_tag(response),
        resource_id: range_state::resource_id(resource_id),
        ranges: if saved_prefix > 0 {
            vec![[0, saved_prefix]]
        } else {
            Vec::new()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(path: &Path, sparse: bool, token: &CancellationToken, writes: &[(u64, u8)]) {
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let saved = Mutex::new(RangeState {
            version: 1,
            total: 64 * 1024 * 1024,
            validator: "\"v\"".into(),
            resource_id: None,
            ranges: Vec::new(),
        });
        let (tx, rx) = mpsc::channel(8);
        for (offset, byte) in writes {
            tx.try_send((*offset, vec![*byte; 1024])).unwrap();
        }
        drop(tx);
        write_ranges(&file, rx, &saved, sparse, token).unwrap();
    }

    #[test]
    fn a_drive_without_sparse_files_gets_its_zeros_written_ahead() {
        let path = std::env::temp_dir().join(format!("hydrant-fill-{}", uuid::Uuid::new_v4()));
        let far = 40 * 1024 * 1024;
        written(&path, false, &CancellationToken::new(), &[(far, 2), (0, 1)]);
        let data = std::fs::read(&path).unwrap();
        assert_eq!(data.len() as u64, far + 1024);
        assert!(data[..1024].iter().all(|b| *b == 1));
        assert!(data[1024..far as usize].iter().all(|b| *b == 0));
        assert!(data[far as usize..].iter().all(|b| *b == 2));
        // a pause stops the filling, and the far write is not made
        let paused = CancellationToken::new();
        paused.cancel();
        written(&path, false, &paused, &[(0, 1), (far, 2)]);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 1024);
        let _ = std::fs::remove_file(path);
    }
}
