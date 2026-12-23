//! Hydra's own way of starting and running a download over byte ranges, as
//! upstream has it: 8 MiB ranges, four at a time. Turning off
//! "Use Hydrant's downloader" brings it back; otherwise [`super::transfer`] runs.

use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Response, StatusCode};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::range_state::{self, RangeState};
use crate::throttle::Throttle;

/// Set from the "Use Hydrant's downloader" switch; read when a download's
/// options are made, so a change applies to the downloads started after it.
static HYDRA_ENGINE: AtomicBool = AtomicBool::new(false);

pub fn use_hydra_engine(on: bool) {
    HYDRA_ENGINE.store(on, Ordering::Relaxed);
}

pub(super) fn chosen() -> bool {
    HYDRA_ENGINE.load(Ordering::Relaxed)
}

const PARALLEL_RANGE_FAILURE_LIMIT: u32 = 2;
const MAX_PARALLEL_CONNECTIONS: usize = 16;
const RANGE_CHECKPOINT_INTERVAL: Duration = Duration::from_millis(1000);

impl HttpDownloader {
    /// Hydra's own start: 8 MiB ranges over a few connections.
    /// `None` once the file is done, else the response the single stream
    /// goes on with.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn hydra_ranges(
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
        let (use_ranges, saved) = {
            let s = self.lock();
            let use_ranges = s.saved_range_state.is_some()
                || (!s.parallel_ranges_disabled
                    && options.allow_parallel_ranges
                    && !s.verify_unvalidated_resume_overlap
                    && !(start_byte > 0 && options.verify_resume_prefix));
            (use_ranges, s.saved_range_state.clone())
        };

        let mut response;
        let if_range = request_headers
            .get("if-range")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if use_ranges {
            let range_size = if self.lock().parallel_ranges_disabled {
                MAX_SAFE_INTEGER
            } else {
                options.parallel_range_size.unwrap_or(PARALLEL_RANGE_SIZE)
            };
            let first_gap = saved
                .as_ref()
                .and_then(|s| range_state::missing(s).first().copied());
            let unbounded_probe = options.probe_unbounded_range && saved.is_none();
            let gap_end = first_gap.map_or(MAX_SAFE_INTEGER, |g| g[1] - 1);
            let range_end = if unbounded_probe {
                MAX_SAFE_INTEGER
            } else {
                (start_byte + range_size - 1).min(gap_end)
            };
            let requested = if unbounded_probe {
                format!("bytes={start_byte}-")
            } else {
                format!("bytes={start_byte}-{range_end}")
            };
            let mut headers = request_headers.clone();
            headers.insert("range", HeaderValue::from_str(&requested).unwrap());
            response = self.fetch(&url, &headers, &token).await?;
            self.track_resume_capability(&response, Some(&requested), if_range.as_deref());
            let total = range_total(&response, start_byte, range_end);
            let validator = strong_validator(&response);
            let full_range_response = total.is_some_and(|t| range_end >= t - 1);
            if let Some(saved) = saved.as_ref()
                && (total != Some(saved.total)
                    || validator.as_deref() != Some(saved.validator.as_str()))
            {
                if response.status().as_u16() >= 400 {
                    return Err(status_error(&response));
                }
                return Err(Fail::other(
                    "The server cannot safely resume the saved byte ranges. Keeping the partial file.",
                ));
            }
            let resource_validator = self.lock().resource_validator.clone();
            if let (Some(total), Some(validator)) = (total, validator.clone())
                && (start_byte == 0 || resource_validator.as_deref() == Some(validator.as_str()))
                && (saved.is_some() || total - start_byte >= range_size.saturating_mul(2))
                && !is_html(&response)
            {
                if options.expected_size.is_some_and(|e| e != total) {
                    return Err(Fail::other(
                        "The download server returned a different file size. Keeping the partial file.",
                    ));
                }
                if unbounded_probe {
                    let end = (start_byte + range_size - 1).min(total - 1);
                    let mut headers = request_headers.clone();
                    headers.insert(
                        "range",
                        HeaderValue::from_str(&format!("bytes={start_byte}-{end}")).unwrap(),
                    );
                    response = self.fetch(&url, &headers, &token).await?;
                    if range_total(&response, start_byte, end) != Some(total)
                        || strong_validator(&response).as_deref() != Some(validator.as_str())
                    {
                        if response.status().as_u16() >= 400 {
                            return Err(status_error(&response));
                        }
                        return Err(Fail::other(
                            "The download resource changed during range preparation. Keeping the partial file.",
                        ));
                    }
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
                {
                    let mut s = self.lock();
                    s.file_size = total;
                    s.resource_validator = Some(validator.clone());
                }
                log::info!("[JsHttpDownloader] Downloading {total} bytes with saved byte ranges");
                let previous_bytes = self.lock().bytes_downloaded;
                let disabled = self.lock().parallel_ranges_disabled;
                let result = self
                    .download_parallel_ranges(ParallelRanges {
                        url: url.clone(),
                        headers: request_headers.clone(),
                        first: response,
                        file: actual.clone(),
                        start_byte,
                        total,
                        range_size,
                        resource_id: options.resource_id.clone(),
                        connections: if disabled {
                            1
                        } else {
                            options
                                .parallel_range_connections
                                .unwrap_or(PARALLEL_RANGE_COUNT)
                        },
                        max_ranges: if disabled {
                            usize::MAX
                        } else {
                            options.max_parallel_ranges.unwrap_or(usize::MAX)
                        },
                        token: token.clone(),
                        throttle: options
                            .throttle
                            .clone()
                            .unwrap_or_else(|| self.inner.throttle.clone()),
                        before_complete: options.before_complete.clone(),
                    })
                    .await;
                self.lock().pending_range_reads.clear();
                let complete = match result {
                    Ok(complete) => complete,
                    Err(error) => {
                        let mut s = self.lock();
                        if !s.is_paused
                            && !s.is_reconnect_retry
                            && !matches!(error, Fail::RangeUnsupported(_))
                            && (s.is_stall_retry || is_retryable(&error))
                        {
                            s.parallel_range_failures += 1;
                            if s.parallel_range_failures >= PARALLEL_RANGE_FAILURE_LIMIT {
                                s.parallel_ranges_disabled = true;
                            }
                        }
                        drop(s);
                        let committed = range_state::downloaded_bytes(&actual).unwrap_or(0);
                        let saved = range_state::read(&actual).ok().flatten();
                        let mut s = self.lock();
                        s.bytes_downloaded = committed;
                        s.saved_range_state = saved;
                        s.attempt_bytes_received = committed.saturating_sub(previous_bytes);
                        s.reset_speed_tracking();
                        return Err(error);
                    }
                };
                if complete {
                    self.lock().mark_complete();
                    return Ok(None);
                }
                if token.is_cancelled() {
                    return Err(Fail::Aborted);
                }
                let saved = range_state::read(&actual)
                    .map_err(Fail::Other)?
                    .ok_or_else(|| Fail::other("The saved byte ranges are missing."))?;
                let next_byte = range_state::missing(&saved)[0][0];
                let headers = {
                    let mut s = self.lock();
                    s.saved_range_state = Some(saved.clone());
                    s.parallel_ranges_disabled = true;
                    s.bytes_downloaded = range_state::saved_bytes(&saved);
                    s.reset_speed_tracking();
                    build_request_headers(&s, &header_pairs(&request_headers), next_byte)
                };
                return Box::pin(
                    self.execute(url, headers, actual, next_byte, save_path, false, token),
                )
                .await
                .map(|()| None);
            }
            if response.status() == StatusCode::PARTIAL_CONTENT && !full_range_response {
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

    async fn download_parallel_ranges(&self, job: ParallelRanges) -> Result<bool, Fail> {
        let ParallelRanges {
            url,
            headers,
            first,
            file,
            start_byte,
            total,
            range_size,
            resource_id,
            connections,
            max_ranges,
            token,
            throttle,
            before_complete,
        } = job;
        let Some(validator) = strong_validator(&first) else {
            return Err(Fail::RangeUnsupported(
                "The download server did not provide a byte-range validator".into(),
            ));
        };
        let saved = range_state::read(&file).map_err(Fail::Other)?;
        let resource = range_state::resource_id(resource_id.as_deref());
        if let Some(saved) = saved.as_ref()
            && (saved.total != total
                || saved.validator != validator
                || saved.resource_id != resource)
        {
            return Err(Fail::other(
                "The download resource changed. Keeping the saved partial file.",
            ));
        }
        if range_size == 0
            || range_size > MAX_SAFE_INTEGER
            || connections == 0
            || connections > MAX_PARALLEL_CONNECTIONS
            || max_ranges == 0
        {
            return Err(Fail::other("Invalid parallel download limits"));
        }
        let state = saved.unwrap_or(RangeState {
            version: 1,
            total,
            validator: validator.clone(),
            resource_id: resource,
            ranges: if start_byte > 0 {
                vec![[0, start_byte]]
            } else {
                Vec::new()
            },
        });
        let mut jobs: Vec<(u64, u64)> = Vec::new();
        'gaps: for [start, end] in range_state::missing(&state) {
            let mut offset = start;
            while offset < end {
                if jobs.len() >= max_ranges {
                    break 'gaps;
                }
                let next = (offset + range_size).min(end);
                jobs.push((offset, next - 1));
                offset = next;
            }
        }
        let handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file)
            .map_err(|e| Fail::Other(e.to_string()))?;
        let shared = Arc::new(RangeShared {
            state: Mutex::new(state),
            file: Mutex::new(handle),
            path: file.clone(),
            last_checkpoint: Mutex::new(Instant::now()),
            checkpoint: tokio::sync::Mutex::new(()),
            first: Mutex::new(Some(first)),
            next_job: AtomicUsize::new(0),
            jobs,
            url,
            headers,
            validator,
            total,
        });
        let result = async {
            shared.persist().await?;
            let workers = connections.min(shared.jobs.len());
            let mut set = tokio::task::JoinSet::new();
            for _ in 0..workers {
                let shared = shared.clone();
                let this = self.clone();
                let token = token.clone();
                let throttle = throttle.clone();
                set.spawn(async move {
                    loop {
                        if token.is_cancelled() {
                            return Err(Fail::Aborted);
                        }
                        let index = shared.next_job.fetch_add(1, Ordering::SeqCst);
                        let Some(&(start, end)) = shared.jobs.get(index) else {
                            return Ok(());
                        };
                        this.run_range_retrying_refusals(&shared, start, end, &token, &throttle)
                            .await?;
                    }
                });
            }
            let mut first_error = None;
            while let Some(joined) = set.join_next().await {
                let outcome = joined.unwrap_or_else(|e| Err(Fail::Other(e.to_string())));
                if let Err(error) = outcome
                    && first_error.is_none()
                {
                    // the other ranges stop too
                    token.cancel();
                    first_error = Some(error);
                }
            }
            match first_error {
                Some(error) => Err(error),
                None => Ok(range_state::missing(&shared.state.lock().unwrap()).is_empty()),
            }
        }
        .await;
        let persisted = shared.persist().await;
        let done = range_state::missing(&shared.state.lock().unwrap()).is_empty();
        let complete = match (result, persisted) {
            (Err(error), _) => return Err(error),
            (Ok(_), Err(error)) => return Err(error),
            (Ok(complete), Ok(())) => complete,
        };
        if done {
            transfer::finish_sparse(&file);
            if let Some(hook) = before_complete {
                hook(&file).map_err(Fail::Other)?;
            }
            range_state::remove(&file);
        }
        Ok(complete)
    }

    async fn run_range_retrying_refusals(
        &self,
        shared: &RangeShared,
        start: u64,
        end: u64,
        token: &CancellationToken,
        throttle: &Throttle,
    ) -> Result<(), Fail> {
        let mut refused = 0;
        loop {
            match self.run_range(shared, start, end, token, throttle).await {
                Err(Fail::RangeStatus { code, retry_after })
                    if is_retryable_status(code) && refused < MAX_STATUS_RETRY_ATTEMPTS =>
                {
                    refused += 1;
                    let backoff = Duration::from_millis(INITIAL_RETRY_DELAY_MS << (refused - 1));
                    let delay = parse_retry_after(retry_after.as_deref())
                        .map_or(backoff, |d| d.clamp(backoff, MAX_RETRY_AFTER));
                    log::info!(
                        "[JsHttpDownloader] Range {start}-{end} refused (HTTP {code}). Retry {refused}/{MAX_STATUS_RETRY_ATTEMPTS} in {}ms; other ranges continue",
                        delay.as_millis()
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = token.cancelled() => return Err(Fail::Aborted),
                    }
                }
                result => return result,
            }
        }
    }

    async fn run_range(
        &self,
        shared: &RangeShared,
        start: u64,
        end: u64,
        token: &CancellationToken,
        throttle: &Throttle,
    ) -> Result<(), Fail> {
        if token.is_cancelled() {
            return Err(Fail::Aborted);
        }
        let first = {
            let mut first = shared.first.lock().unwrap();
            let matches = first
                .as_ref()
                .is_some_and(|f| range_total(f, start, end) == Some(shared.total));
            if matches { first.take() } else { None }
        };
        let mut response = match first {
            Some(response) => response,
            None => {
                let mut headers = shared.headers.clone();
                headers.insert(
                    "range",
                    HeaderValue::from_str(&format!("bytes={start}-{end}")).unwrap(),
                );
                headers.insert(
                    "if-range",
                    HeaderValue::from_str(&shared.validator)
                        .map_err(|e| Fail::Other(e.to_string()))?,
                );
                self.lock()
                    .pending_range_reads
                    .insert(start, Instant::now());
                let sent = tokio::select! {
                    r = self.inner.client.get(&shared.url).headers(headers).send() => r.map_err(network),
                    _ = token.cancelled() => Err(Fail::Aborted),
                };
                self.lock().pending_range_reads.remove(&start);
                sent?
            }
        };
        if range_total(&response, start, end) != Some(shared.total)
            || strong_validator(&response).as_deref() != Some(shared.validator.as_str())
        {
            if response.status().as_u16() >= 400 {
                return Err(Fail::RangeStatus {
                    code: response.status().as_u16(),
                    retry_after: header(&response, "retry-after").map(str::to_string),
                });
            }
            return Err(Fail::RangeUnsupported(
                "The download server stopped serving matching byte ranges".into(),
            ));
        }
        let expected = end - start + 1;
        let mut received: u64 = 0;
        loop {
            self.lock()
                .pending_range_reads
                .insert(start, Instant::now());
            let chunk = tokio::select! {
                c = response.chunk() => c.map_err(network),
                _ = token.cancelled() => Err(Fail::Aborted),
            };
            self.lock().pending_range_reads.remove(&start);
            let Some(chunk) = chunk? else { break };
            if received + chunk.len() as u64 > expected {
                return Err(Fail::RangeUnsupported(
                    "The server sent more data than the requested byte range".into(),
                ));
            }
            if !self.lock().is_paused {
                throttle.wait(chunk.len(), token).await;
            }
            if token.is_cancelled() {
                return Err(Fail::Aborted);
            }
            let offset = start + received;
            {
                let mut file = shared.file.lock().unwrap();
                file.seek(SeekFrom::Start(offset))
                    .map_err(|e| Fail::Other(e.to_string()))?;
                file.write_all(&chunk)
                    .map_err(|_| Fail::other("Could not write the downloaded byte range"))?;
            }
            range_state::mark_saved(
                &mut shared.state.lock().unwrap(),
                offset,
                offset + chunk.len() as u64,
            );
            received += chunk.len() as u64;
            {
                let mut s = self.lock();
                s.url_refresh_attempted = false;
                s.attempt_bytes_received += chunk.len() as u64;
                s.bytes_downloaded += chunk.len() as u64;
                s.is_reconnecting = false;
                s.update_speed();
            }
            let due = {
                let mut last = shared.last_checkpoint.lock().unwrap();
                if last.elapsed() >= RANGE_CHECKPOINT_INTERVAL {
                    *last = Instant::now();
                    true
                } else {
                    false
                }
            };
            if due {
                shared.persist().await?;
            }
            if token.is_cancelled() {
                return Err(Fail::Aborted);
            }
        }
        if received != expected {
            return Err(Fail::Retryable(
                "Byte range ended before its expected size".into(),
            ));
        }
        Ok(())
    }
}

struct ParallelRanges {
    url: String,
    headers: HeaderMap,
    first: Response,
    file: PathBuf,
    start_byte: u64,
    total: u64,
    range_size: u64,
    resource_id: Option<String>,
    connections: usize,
    max_ranges: usize,
    token: CancellationToken,
    throttle: Arc<Throttle>,
    before_complete: Option<BeforeComplete>,
}

struct RangeShared {
    state: Mutex<RangeState>,
    file: Mutex<File>,
    path: PathBuf,
    last_checkpoint: Mutex<Instant>,
    /// Checkpoints run one at a time.
    checkpoint: tokio::sync::Mutex<()>,
    first: Mutex<Option<Response>>,
    next_job: AtomicUsize,
    jobs: Vec<(u64, u64)>,
    url: String,
    headers: HeaderMap,
    validator: String,
    total: u64,
}

impl RangeShared {
    /// fsync the file, then save the ranges written so far.
    async fn persist(&self) -> Result<(), Fail> {
        let _serial = self.checkpoint.lock().await;
        let snapshot = self.state.lock().unwrap().clone();
        self.sync_without_file_lock().await?;
        range_state::save(&self.path, &snapshot).map_err(Fail::Other)
    }

    async fn sync_without_file_lock(&self) -> Result<(), Fail> {
        let file = self.file.lock().unwrap().try_clone();
        let file = file.map_err(|e| Fail::Other(e.to_string()))?;
        tokio::task::spawn_blocking(move || file.sync_data())
            .await
            .map_err(|e| Fail::Other(e.to_string()))?
            .map_err(|e| Fail::Other(e.to_string()))
    }
}

fn header_pairs(map: &HeaderMap) -> Vec<(String, String)> {
    map.iter()
        .filter(|(name, _)| *name != "range" && *name != "if-range")
        .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_string())))
        .collect()
}
