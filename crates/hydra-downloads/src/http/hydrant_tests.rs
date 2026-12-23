//! The downloader against a local server that limits, refuses, cuts and hangs
//! connections. Every byte of the test file is derived from its offset, so a
//! byte in the wrong place shows.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::*;

const MIB: u64 = 1024 * 1024;

/// What happens to a connection over the limit.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Over {
    Status(u16),
    Reset,
    /// Accepts the request and never answers.
    Hang,
}

#[derive(Clone)]
struct Host {
    size: u64,
    etag: Option<&'static str>,
    /// Bytes per second of one connection.
    rate: u64,
    limit: Option<(usize, Over)>,
    /// Every n-th response breaks off after this many bytes.
    cut: Option<(usize, u64)>,
    /// The n-th response stops for good after this many bytes.
    freeze: Option<(usize, u64)>,
    /// Answers `bytes=0-` with the whole file.
    open_range_is_whole: bool,
    ranges: bool,
    /// Bytes from here on are not the file's.
    corrupt_from: Option<u64>,
    /// The most one response carries, whatever was asked.
    cap: Option<u64>,
    /// A query `sig` serves this many requests, then gets 403.
    sig_uses: Option<usize>,
    /// Content-Range names the file's end while the body is the range asked.
    range_header_to_file_end: bool,
}

impl Default for Host {
    fn default() -> Self {
        Host {
            size: 24 * MIB,
            etag: Some("\"v1\""),
            rate: 4 * MIB,
            limit: None,
            cut: None,
            freeze: None,
            open_range_is_whole: false,
            ranges: true,
            corrupt_from: None,
            cap: None,
            sig_uses: None,
            range_header_to_file_end: false,
        }
    }
}

struct Server {
    url: String,
    stats: Arc<Stats>,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
struct Stats {
    requests: AtomicUsize,
    serving: AtomicUsize,
    most: AtomicUsize,
    down: AtomicBool,
    cookies: AtomicUsize,
    sigs: std::sync::Mutex<std::collections::HashMap<String, usize>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn byte(offset: u64) -> u8 {
    (offset.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8
}

async fn serve(host: Host) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/game.bin", listener.local_addr().unwrap());
    let stats = Arc::new(Stats::default());
    let shared = stats.clone();
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (host, stats) = (host.clone(), shared.clone());
            tokio::spawn(async move {
                let _ = answer(stream, host, stats).await;
            });
        }
    });
    Server { url, stats, task }
}

async fn answer(mut stream: TcpStream, host: Host, stats: Arc<Stats>) -> std::io::Result<()> {
    struct Serving(Arc<Stats>);
    impl Drop for Serving {
        fn drop(&mut self) {
            self.0.serving.fetch_sub(1, SeqCst);
        }
    }
    let mut head = Vec::new();
    loop {
        while !head.ends_with(b"\r\n\r\n") {
            let mut one = [0u8];
            if stream.read(&mut one).await? == 0 {
                return Ok(());
            }
            head.push(one[0]);
        }
        let request = String::from_utf8_lossy(&std::mem::take(&mut head)).to_lowercase();
        if stats.down.load(SeqCst) {
            return Ok(());
        }
        let number = stats.requests.fetch_add(1, SeqCst) + 1;
        if request.lines().any(|l| l.starts_with("cookie:")) {
            stats.cookies.fetch_add(1, SeqCst);
        }
        if let Some(uses) = host.sig_uses {
            let sig = request
                .split_once("sig=")
                .map(|(_, rest)| rest.split(' ').next().unwrap_or("").to_string())
                .unwrap_or_default();
            let used = {
                let mut sigs = stats.sigs.lock().unwrap();
                let used = sigs.entry(sig).or_default();
                *used += 1;
                *used
            };
            if used > uses {
                stream
                    .write_all(b"HTTP/1.1 403 Expired\r\ncontent-length: 0\r\n\r\n")
                    .await?;
                continue;
            }
        }
        let serving = stats.serving.fetch_add(1, SeqCst) + 1;
        let _serving = Serving(stats.clone());
        if let Some((limit, over)) = host.limit
            && serving > limit
        {
            match over {
                Over::Status(code) => {
                    let answer = format!("HTTP/1.1 {code} No\r\ncontent-length: 0\r\n\r\n");
                    stream.write_all(answer.as_bytes()).await?;
                    continue;
                }
                Over::Reset => return Ok(()),
                Over::Hang => {
                    drop(_serving);
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    return Ok(());
                }
            }
        }
        stats.most.fetch_max(serving, SeqCst);
        let range = request
            .lines()
            .find_map(|l| l.strip_prefix("range: bytes="))
            .filter(|r| host.ranges && !(host.open_range_is_whole && r.ends_with('-')))
            .and_then(|r| r.split_once('-'))
            .map(|(a, b)| (a.parse::<u64>().unwrap(), b.parse().unwrap_or(u64::MAX)));
        let (start, end) = range.unwrap_or((0, u64::MAX));
        let end = end.min(host.size - 1);
        let end = match (range, host.cap) {
            (Some(_), Some(cap)) => end.min(start + cap - 1),
            _ => end,
        };
        let mut answer = format!(
            "HTTP/1.1 {}\r\naccept-ranges: bytes\r\ncontent-length: {}\r\n",
            if range.is_some() {
                "206 Part"
            } else {
                "200 OK"
            },
            end + 1 - start
        );
        if range.is_some() {
            let named_end = if host.range_header_to_file_end {
                host.size - 1
            } else {
                end
            };
            answer += &format!("content-range: bytes {start}-{named_end}/{}\r\n", host.size);
        }
        if let Some(etag) = host.etag {
            answer += &format!("etag: {etag}\r\n");
        }
        stream.write_all((answer + "\r\n").as_bytes()).await?;
        let (began, mut at) = (Instant::now(), start);
        while at <= end {
            if stats.down.load(SeqCst) {
                return Ok(());
            }
            let sent = at - start;
            if host
                .cut
                .is_some_and(|(n, after)| number.is_multiple_of(n) && sent >= after)
            {
                return Ok(());
            }
            if host
                .freeze
                .is_some_and(|(n, after)| number == n && sent >= after)
            {
                tokio::time::sleep(Duration::from_secs(600)).await;
            }
            let next = (at + 32 * 1024).min(end + 1);
            let flip = u8::from(host.corrupt_from.is_some_and(|from| at >= from));
            let data: Vec<u8> = (at..next).map(|o| byte(o) ^ flip).collect();
            stream.write_all(&data).await?;
            at = next;
            let due = Duration::from_secs_f64((at - start) as f64 / host.rate as f64);
            tokio::time::sleep(due.saturating_sub(began.elapsed())).await;
        }
    }
}

fn folder() -> PathBuf {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let root = ROOT.get_or_init(|| {
        let root = std::env::temp_dir().join(format!("hydrant-http-{}", uuid::Uuid::new_v4()));
        range_state::configure_directory(root.join("state"));
        let _ = rustls::crypto::ring::default_provider().install_default();
        if std::env::var("DOWNLOAD_LOG").is_ok() {
            struct Print;
            impl log::Log for Print {
                fn enabled(&self, _: &log::Metadata) -> bool {
                    true
                }
                fn log(&self, record: &log::Record) {
                    eprintln!("{:?} {}", std::time::SystemTime::now(), record.args());
                }
                fn flush(&self) {}
            }
            let _ = log::set_logger(&Print);
            log::set_max_level(log::LevelFilter::Info);
        }
        root
    });
    root.join(uuid::Uuid::new_v4().to_string())
}

fn options(server: &Server, folder: &Path) -> Options {
    Options::new(&server.url, folder, Some("game.bin".into()))
}

/// The file is whole, in place and no longer sparse, and nothing is left.
fn assert_whole(folder: &Path, size: u64) {
    let file = folder.join("game.bin");
    let data = std::fs::read(&file).unwrap();
    assert_eq!(data.len() as u64, size);
    let wrong = (0..size).find(|o| data[*o as usize] != byte(*o));
    assert_eq!(wrong, None, "wrong byte");
    assert!(range_state::read(&file).unwrap().is_none());
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let sparse = std::fs::metadata(&file).unwrap().file_attributes() & 0x200;
        assert_eq!(sparse, 0, "still sparse");
    }
    let _ = std::fs::remove_dir_all(folder);
}

async fn download(server: &Server, folder: &Path) -> (Result<(), String>, f64) {
    let began = Instant::now();
    let http = HttpDownloader::new();
    let result = tokio::time::timeout(Duration::from_secs(60), http.start(options(server, folder)))
        .await
        .expect("the download got stuck");
    if result.is_ok() {
        assert_eq!(http.status().unwrap().phase, Phase::Complete);
    }
    (result, began.elapsed().as_secs_f64())
}

#[tokio::test(flavor = "multi_thread")]
async fn several_connections_share_a_file() {
    let (server, folder) = (serve(Host::default()).await, folder());
    let (result, seconds) = download(&server, &folder).await;
    result.unwrap();
    assert_whole(&folder, 24 * MIB);
    // one connection would need six seconds
    assert!(seconds < 2.5, "{seconds}s");
    assert!(server.stats.most.load(SeqCst) >= 8);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_takes_three_connections_gets_three() {
    for over in [
        Over::Status(503),
        Over::Status(429),
        Over::Status(403),
        Over::Reset,
        Over::Hang,
    ] {
        let host = Host {
            limit: Some((3, over)),
            ..Host::default()
        };
        let (server, folder) = (serve(host).await, folder());
        let (result, seconds) = download(&server, &folder).await;
        assert_eq!(result, Ok(()), "{over:?}");
        assert_whole(&folder, 24 * MIB);
        // Three connections need two seconds, one needs six. Hung ones only
        // show by their silence, which must not cost a whole timeout.
        let most = if over == Over::Hang { 8.0 } else { 4.5 };
        assert!(seconds < most, "{over:?}: {seconds}s");
        let requests = server.stats.requests.load(SeqCst);
        assert!(requests < 40, "{over:?}: {requests} requests");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn broken_connections_cost_only_themselves() {
    let host = Host {
        cut: Some((2, MIB)),
        ..Host::default()
    };
    let (server, folder) = (serve(host).await, folder());
    let (result, seconds) = download(&server, &folder).await;
    result.unwrap();
    assert_whole(&folder, 24 * MIB);
    assert!(seconds < 5.0, "{seconds}s");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_bytes_are_not_left_to_a_frozen_connection() {
    for frozen in [1, 4] {
        let host = Host {
            freeze: Some((frozen, MIB / 2)),
            ..Host::default()
        };
        let (server, folder) = (serve(host).await, folder());
        let (result, seconds) = download(&server, &folder).await;
        result.unwrap();
        assert_whole(&folder, 24 * MIB);
        assert!(seconds < 8.0, "connection {frozen}: {seconds}s");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_without_a_validator_still_gets_several_connections() {
    for etag in [None, Some("W/\"v1\"")] {
        let host = Host {
            etag,
            open_range_is_whole: true,
            ..Host::default()
        };
        let (server, folder) = (serve(host).await, folder());
        let (result, seconds) = download(&server, &folder).await;
        result.unwrap();
        assert_whole(&folder, 24 * MIB);
        assert!(seconds < 3.0, "{seconds}s");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_without_ranges_is_one_stream() {
    let host = Host {
        ranges: false,
        size: 5 * MIB,
        ..Host::default()
    };
    let (server, folder) = (serve(host).await, folder());
    download(&server, &folder).await.0.unwrap();
    assert_whole(&folder, 5 * MIB);
}

/// Downloads for a moment, then pauses; the bytes saved by then.
async fn pause_midway(server: &Server, folder: &Path) -> u64 {
    let http = HttpDownloader::new();
    let run = {
        let (http, options) = (http.clone(), options(server, folder));
        tokio::spawn(async move { http.start(options).await })
    };
    tokio::time::sleep(Duration::from_millis(700)).await;
    http.pause();
    run.await.unwrap().unwrap();
    assert_eq!(http.status().unwrap().phase, Phase::Paused);
    range_state::downloaded_bytes(&folder.join("game.bin")).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_keeps_what_arrived() {
    for etag in [Some("\"v1\""), None] {
        let host = Host {
            etag,
            ..Host::default()
        };
        let (server, folder) = (serve(host).await, folder());
        let saved = pause_midway(&server, &folder).await;
        assert!(saved > 4 * MIB && saved < 24 * MIB, "{saved} saved");
        let http = HttpDownloader::new();
        http.start(options(&server, &folder)).await.unwrap();
        assert_whole(&folder, 24 * MIB);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_file_is_not_mixed_with_the_saved_one() {
    for (before, after) in [(Some("\"v1\""), Some("\"v2\"")), (None, None)] {
        let first = serve(Host {
            etag: before,
            ..Host::default()
        })
        .await;
        let folder = folder();
        let saved = pause_midway(&first, &folder).await;
        let second = serve(Host {
            etag: after,
            corrupt_from: Some(0),
            ..Host::default()
        })
        .await;
        assert!(download(&second, &folder).await.0.is_err());
        let kept = range_state::downloaded_bytes(&folder.join("game.bin")).unwrap();
        assert_eq!(kept, saved);
        let _ = std::fs::remove_dir_all(folder);
    }
}

/// What the old engine or a single stream left: a plain beginning of the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_partial_file_continues_over_several_connections() {
    for saved in [10 * MIB, 23 * MIB, 24 * MIB] {
        let (server, folder) = (serve(Host::default()).await, folder());
        std::fs::create_dir_all(&folder).unwrap();
        let start: Vec<u8> = (0..saved).map(byte).collect();
        std::fs::write(folder.join("game.bin"), start).unwrap();
        download(&server, &folder).await.0.unwrap();
        assert_whole(&folder, 24 * MIB);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_outage_continues_where_it_stopped() {
    let (server, folder) = (serve(Host::default()).await, folder());
    let stats = server.stats.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        stats.down.store(true, SeqCst);
        tokio::time::sleep(Duration::from_secs(2)).await;
        stats.down.store(false, SeqCst);
    });
    let (result, seconds) = download(&server, &folder).await;
    result.unwrap();
    assert_whole(&folder, 24 * MIB);
    // back to several connections afterwards
    assert!(seconds < 6.0, "{seconds}s");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_speed_limit_covers_all_connections() {
    let (server, folder) = (serve(Host::default()).await, folder());
    let http = HttpDownloader::new();
    http.set_max_download_speed(Some(8 * MIB));
    let began = Instant::now();
    http.start(options(&server, &folder)).await.unwrap();
    let seconds = began.elapsed().as_secs_f64();
    assert!((2.0..4.5).contains(&seconds), "{seconds}s");
    assert_whole(&folder, 24 * MIB);
}

/// The app is killed: no pause, no last save. What the last checkpoint says
/// is on the disk must be.
#[tokio::test(flavor = "multi_thread")]
async fn a_crash_resumes_from_the_last_checkpoint() {
    for killed_after in [Duration::from_millis(300), Duration::from_millis(5600)] {
        let host = Host {
            rate: MIB / 2,
            ..Host::default()
        };
        let (server, folder) = (serve(host).await, folder());
        let run = {
            let options = options(&server, &folder);
            tokio::spawn(async move { HttpDownloader::new().start(options).await })
        };
        tokio::time::sleep(killed_after).await;
        run.abort();
        let _ = run.await;
        // the disk writer finishes what it was handed
        tokio::time::sleep(Duration::from_millis(300)).await;
        let saved = range_state::downloaded_bytes(&folder.join("game.bin")).unwrap();
        if killed_after.as_secs() >= 5 {
            assert!(saved > 0, "nothing checkpointed");
        }
        let http = HttpDownloader::new();
        http.start(options(&server, &folder)).await.unwrap();
        assert_whole(&folder, 24 * MIB);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_sends_less_than_asked_still_gets_there() {
    let host = Host {
        cap: Some(3 * MIB),
        ..Host::default()
    };
    let (server, folder) = (serve(host).await, folder());
    let (result, seconds) = download(&server, &folder).await;
    result.unwrap();
    assert_whole(&folder, 24 * MIB);
    assert!(seconds < 3.0, "{seconds}s");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_range_header_naming_the_file_end_still_gets_several_connections() {
    let host = Host {
        range_header_to_file_end: true,
        ..Host::default()
    };
    let (server, fresh) = (serve(host.clone()).await, folder());
    let (result, seconds) = download(&server, &fresh).await;
    result.unwrap();
    assert_whole(&fresh, 24 * MIB);
    assert!(seconds < 2.5, "{seconds}s");
    assert!(server.stats.most.load(SeqCst) >= 8);

    let (server, folder) = (serve(host).await, folder());
    let saved = pause_midway(&server, &folder).await;
    assert!(saved > 4 * MIB && saved < 24 * MIB, "{saved} saved");
    HttpDownloader::new()
        .start(options(&server, &folder))
        .await
        .unwrap();
    assert_whole(&folder, 24 * MIB);
}

/// Answers every request with a redirect to the file host, each with a fresh
/// signature.
async fn redirector(target: String) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/link", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let counted = count.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (target, count) = (target.clone(), counted.clone());
            tokio::spawn(async move {
                let mut head = Vec::new();
                loop {
                    while !head.ends_with(b"\r\n\r\n") {
                        let mut one = [0u8];
                        if stream.read(&mut one).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(one[0]);
                    }
                    head.clear();
                    let n = count.fetch_add(1, SeqCst);
                    let answer = format!(
                        "HTTP/1.1 302 Found\r\nlocation: {target}?sig={n}\r\ncontent-length: 0\r\n\r\n"
                    );
                    if stream.write_all(answer.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, count)
}

#[tokio::test(flavor = "multi_thread")]
async fn ranges_go_straight_to_the_redirect_target_while_it_answers() {
    for uses in [usize::MAX, 3] {
        let host = Host {
            sig_uses: Some(uses),
            ..Host::default()
        };
        let (server, folder) = (serve(host).await, folder());
        let (link, redirects) = redirector(server.url.clone()).await;
        let mut options = Options::new(&link, &folder, Some("game.bin".into()));
        options.headers = vec![("cookie".into(), "session=secret".into())];
        HttpDownloader::new().start(options).await.unwrap();
        assert_whole(&folder, 24 * MIB);
        // the link's credentials never reach the other host
        assert_eq!(server.stats.cookies.load(SeqCst), 0);
        let redirects = redirects.load(SeqCst);
        if uses == usize::MAX {
            assert_eq!(redirects, 1, "every range went through the link");
        } else {
            assert!(redirects > 1, "the expired target was used on");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_switch_brings_back_hydras_own_ranges() {
    let (server, folder) = (serve(Host::default()).await, folder());
    let mut options = options(&server, &folder);
    options.hydra_engine = true;
    let http = HttpDownloader::new();
    http.start(options).await.unwrap();
    assert_whole(&folder, 24 * MIB);
    // 8 MiB ranges, four at a time, as upstream has them
    assert!(server.stats.most.load(SeqCst) <= 4);
    assert_eq!(server.stats.requests.load(SeqCst), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sparse_file_ends_normal_whoever_finishes_it() {
    let (server, folder) = (serve(Host::default()).await, folder());
    pause_midway(&server, &folder).await;
    let mut hydra = options(&server, &folder);
    hydra.hydra_engine = true;
    HttpDownloader::new().start(hydra).await.unwrap();
    assert_whole(&folder, 24 * MIB);

    // paused after the last byte
    pause_midway(&server, &folder).await;
    let file = folder.join("game.bin");
    let data: Vec<u8> = (0..24 * MIB).map(byte).collect();
    std::fs::write(&file, data).unwrap();
    let mut state = range_state::read(&file).unwrap().unwrap();
    state.ranges = vec![[0, 24 * MIB]];
    range_state::save(&file, &state).unwrap();
    let http = HttpDownloader::new();
    http.start(options(&server, &folder)).await.unwrap();
    assert_whole(&folder, 24 * MIB);
}

#[test]
fn hosts_that_count_requests_get_no_more_requests_than_hydra_makes() {
    use super::transfer::tuning;
    let mut options = Options::new("http://h/f", Path::new("."), None);
    // VikingFile: 1 GiB ranges, so 30 requests for 30 GiB, 8 at least
    options.parallel_range_size = Some(1024 * MIB);
    assert_eq!(
        tuning(&options, 30 * 1024 * MIB),
        (Some(64 * MIB), None, 30)
    );
    assert_eq!(tuning(&options, 500 * MIB), (Some(64 * MIB), None, 8));
    // TorBox's request budget is a limit on requests, kept as it is
    options.max_parallel_ranges = Some(256);
    assert_eq!(
        tuning(&options, 30 * 1024 * MIB),
        (Some(1024 * MIB), None, 256)
    );
    let plain = Options::new("http://h/f", Path::new("."), None);
    assert_eq!(tuning(&plain, MIB), (None, None, usize::MAX));
}
