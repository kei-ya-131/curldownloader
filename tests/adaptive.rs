mod support;

use curl_downloader::{curl::sha256_hex, model::TaskStatus};
use std::{
    io::Write,
    net::TcpStream,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use support::{EngineHarness, TestHttpServer};

const MIB: usize = 1024 * 1024;

fn payload(size: usize) -> &'static [u8] {
    let mut bytes = vec![0; size];
    for (n, chunk) in bytes.chunks_mut(4096).enumerate() {
        chunk.fill((n % 251) as u8);
    }
    bytes.leak()
}

fn headers(stream: &mut TcpStream, start: usize, len: usize, total: usize) -> bool {
    let status = if len == total {
        "200 OK".to_owned()
    } else {
        format!(
            "206 Partial Content\r\nContent-Range: bytes {start}-{}/{total}",
            start + len - 1
        )
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nETag: v1\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
    )
    .is_ok()
}

#[derive(Default)]
struct Traffic {
    active: AtomicUsize,
    peak: AtomicUsize,
    bytes: AtomicUsize,
    next: Mutex<Option<Instant>>,
}

impl Traffic {
    fn serve(self: &Arc<Self>, data: &'static [u8], shared: bool) -> TestHttpServer {
        let counts = self.clone();
        TestHttpServer::controlled(
            data,
            Arc::new(move |stream, start, body| {
                if !headers(stream, start, body.len(), data.len()) {
                    return;
                }
                let active = counts.active.fetch_add(1, Ordering::SeqCst) + 1;
                counts.peak.fetch_max(active, Ordering::SeqCst);
                let mut when = Instant::now();
                for chunk in body.chunks(32 * 1024) {
                    if shared {
                        let mut next = counts.next.lock().unwrap();
                        when = next.unwrap_or(when).max(when);
                        *next = Some(when + Duration::from_millis(8));
                    }
                    thread::sleep(when.saturating_duration_since(Instant::now()));
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                    counts.bytes.fetch_add(chunk.len(), Ordering::Relaxed);
                    when += Duration::from_millis(8);
                }
                counts.active.fetch_sub(1, Ordering::SeqCst);
            }),
        )
    }
}

#[test]
fn native_parallel_ranges_share_a_process() {
    let data = payload(4 * MIB);
    let counts = Arc::new(Traffic::default());
    let server = counts.serve(data, false);
    let mut h = EngineHarness::new(4);
    let id = h.add_and_start(format!("{}/file.bin", server.base_url), 4);
    let task = h.wait_for(id, TaskStatus::Completed, Duration::from_secs(60));
    assert_eq!(
        sha256_hex(&std::fs::read(task.target_dir.join(task.filename)).unwrap()),
        sha256_hex(data)
    );
    assert_eq!(counts.peak.load(Ordering::SeqCst), 4);
    assert_eq!(h.max_observed_processes(), 1);
    assert_eq!(
        task.curl_source,
        curl_downloader::model::CurlSource::Embedded
    );
}

#[test]
#[ignore = "run explicitly to compare builds on the same host"]
fn local_throughput() {
    let data = payload(32 * MIB);
    let expected = sha256_hex(data);
    for (shared, segments) in [(false, 1), (false, 4), (true, 4)] {
        let counts = Arc::new(Traffic::default());
        let server = counts.serve(data, shared);
        let mut h = EngineHarness::new(4);
        let now = Instant::now();
        let id = h.add_and_start(format!("{}/file.bin", server.base_url), segments);
        let task = h.wait_for(id, TaskStatus::Completed, Duration::from_secs(90));
        let secs = now.elapsed().as_secs_f64();
        eprintln!(
            "shared={shared} requested={segments} seconds={secs:.3} MiB/s={:.2} processes={} overlap={}",
            32.0 / secs,
            h.max_observed_processes(),
            counts.peak.load(Ordering::SeqCst)
        );
        assert_eq!(
            sha256_hex(&std::fs::read(task.target_dir.join(task.filename)).unwrap()),
            expected
        );
        assert_eq!(counts.bytes.load(Ordering::Relaxed), data.len());
    }
}

#[test]
fn new_desktop_download_uses_size_based_ranges() {
    let data = payload(32 * MIB);
    let counts = Arc::new(Traffic::default());
    let server = counts.serve(data, false);
    let mut h = EngineHarness::new(4);
    let id = h.add_batch(&[format!("{}/file.bin", server.base_url)])[0].id;
    h.start(id);
    let task = h.wait_for(id, TaskStatus::Completed, Duration::from_secs(60));
    assert_eq!(task.actual_segments, 16);
    assert_eq!(task.segments[0].end, 2 * MIB as u64 - 1);
    assert_eq!(
        sha256_hex(&std::fs::read(task.target_dir.join(task.filename)).unwrap()),
        sha256_hex(data)
    );
    assert_eq!(counts.bytes.load(Ordering::Relaxed), data.len());
}

use curl_downloader::model::{DownloadMode, EngineCommand};
fn set_mode(h: &EngineHarness, id: u64, mode: DownloadMode, limit: u16) {
    h.engine
        .commands
        .send(EngineCommand::SetConcurrency { id, mode, limit })
        .unwrap();
}

#[test]
fn fixed_concurrency_is_not_the_process_limit() {
    let data = payload(24 * MIB);
    let counts = Arc::new(Traffic::default());
    let server = counts.serve(data, false);
    let mut h = EngineHarness::new(2);
    let id = h.add_batch(&[format!("{}/file.bin", server.base_url)])[0].id;
    set_mode(&h, id, DownloadMode::Fixed, 20);
    h.start(id);
    let task = h.wait_for(id, TaskStatus::Completed, Duration::from_secs(60));
    assert_eq!(task.actual_segments, 24);
    assert_eq!(counts.peak.load(Ordering::SeqCst), 20);
    assert!(h.max_observed_processes() <= 2);
    assert_eq!(
        sha256_hex(&std::fs::read(task.target_dir.join(task.filename)).unwrap()),
        sha256_hex(data)
    );
}

#[test]
fn transient_response_waits_before_retrying_and_keeps_the_payload() {
    let data = payload(32 * 1024);
    let times = Arc::new(Mutex::new(vec![]));
    let seen = times.clone();
    let server = TestHttpServer::controlled(
        data,
        Arc::new(move |stream, start, body| {
            let attempt = {
                let mut log = seen.lock().unwrap();
                log.push(Instant::now());
                log.len()
            };
            if attempt == 1 {
                write!(
                    stream,
                    "HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            } else if headers(stream, start, body.len(), data.len()) {
                stream.write_all(body).unwrap();
            }
        }),
    );
    let mut h = EngineHarness::new(1);
    let id = h.add_and_start(format!("{}/file.bin", server.base_url), 1);
    let task = h.wait_for(id, TaskStatus::Completed, Duration::from_secs(30));
    let log = times.lock().unwrap();
    assert_eq!(log.len(), 2);
    assert!(log[1].duration_since(log[0]) >= Duration::from_secs(2));
    assert_eq!(
        std::fs::read(task.target_dir.join(task.filename)).unwrap(),
        data
    );
}

#[test]
fn smart_download_ramps_up_but_stops_at_a_shared_bottleneck() {
    let data = payload(48 * MIB);
    let mut peaks = vec![];
    for shared in [false, true] {
        let counts = Arc::new(Traffic::default());
        let server = counts.serve(data, shared);
        let mut h = EngineHarness::new(4);
        let id = h.add_batch(&[format!("{}/file.bin", server.base_url)])[0].id;
        h.start(id);
        let task = h.wait_for(id, TaskStatus::Completed, Duration::from_secs(90));
        assert_eq!(
            sha256_hex(&std::fs::read(task.target_dir.join(task.filename)).unwrap()),
            sha256_hex(data)
        );
        peaks.push(counts.peak.load(Ordering::SeqCst));
    }
    assert!(peaks[0] > peaks[1], "unlimited vs shared {peaks:?}");
}

#[test]
fn same_site_files_share_capacity_and_both_finish() {
    use curl_downloader::model::ProxySettings;
    let data = payload(8 * MIB);
    let counts = Arc::new(Traffic::default());
    let server = counts.serve(data, false);
    let mut h = EngineHarness::new(4);
    let url = format!("{}/file.bin", server.base_url);
    let tasks = h.add_batch(&[url.clone(), url]);
    for t in &tasks {
        h.engine
            .commands
            .send(EngineCommand::UpdateDraft {
                id: t.id,
                url: t.original_url.clone(),
                filename: format!("file-{}.bin", t.id),
                target_dir: t.target_dir.clone(),
                requested_segments: 4,
                proxy: ProxySettings::default(),
            })
            .unwrap();
        set_mode(&h, t.id, DownloadMode::Fixed, 4);
    }
    h.engine.commands.send(EngineCommand::StartAll).unwrap();
    for t in tasks {
        let task = h.wait_for(t.id, TaskStatus::Completed, Duration::from_secs(40));
        assert_eq!(
            sha256_hex(&std::fs::read(task.target_dir.join(task.filename)).unwrap()),
            sha256_hex(data)
        );
    }
    assert!(counts.peak.load(Ordering::SeqCst) <= 4);
}

#[test]
fn site_history_is_private_and_can_be_cleared() {
    let data = payload(12 * MIB);
    let counts = Arc::new(Traffic::default());
    let server = counts.serve(data, false);
    let mut h = EngineHarness::new(2);
    let id = h.add_batch(&[format!(
        "{}/file.bin?token=not-a-real-secret",
        server.base_url
    )])[0]
        .id;
    h.start(id);
    h.wait_for(id, TaskStatus::Completed, Duration::from_secs(40));
    let history = h.state_path().with_file_name("speed-history.json");
    let contents = std::fs::read_to_string(&history).unwrap();
    assert!(!contents.contains("not-a-real-secret") && !contents.contains("file.bin"));
    assert!(contents.contains("recommended"));
    h.engine
        .commands
        .send(EngineCommand::ClearSpeedHistory)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while history.exists() && Instant::now() < deadline {
        h.poll_once(Duration::from_millis(50));
    }
    assert!(!history.exists());
}

#[test]
fn slow_last_range_only_redistributes_unfinished_bytes() {
    check_tail_recovery(false);
}

#[test]
fn rate_limit_after_tail_handoff_keeps_the_verified_prefix() {
    check_tail_recovery(true);
}

fn check_tail_recovery(throttle: bool) {
    let data = payload(4 * MIB);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let ranges = requests.clone();
    let server = TestHttpServer::controlled(
        data,
        Arc::new(move |stream, start, body| {
            let first_retry_range = {
                let mut observed = ranges.lock().unwrap();
                let first = start > 0
                    && start < MIB
                    && !observed
                        .iter()
                        .any(|&(offset, _)| offset > 0 && offset < MIB);
                observed.push((start, body.len()));
                first
            };
            if throttle && first_retry_range {
                let _ = write!(
                    stream,
                    "HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                return;
            }
            if headers(stream, start, body.len(), data.len()) {
                for chunk in body.chunks(16 * 1024) {
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                    if start == 0 {
                        thread::sleep(Duration::from_millis(90));
                    }
                }
            }
        }),
    );
    let mut h = EngineHarness::new(2);
    let id = h.add_batch(&[format!("{}/file.bin", server.base_url)])[0].id;
    set_mode(&h, id, DownloadMode::Fixed, 4);
    h.start(id);
    let task = h.wait_for(id, TaskStatus::Completed, Duration::from_secs(40));
    assert_eq!(
        sha256_hex(&std::fs::read(task.target_dir.join(task.filename)).unwrap()),
        sha256_hex(data)
    );
    assert_eq!(task.analysis.limited, throttle);
    assert!(task.segments.len() > 4);
    assert!(
        task.segments
            .windows(2)
            .all(|pair| pair[0].end + 1 == pair[1].start)
    );
    let ranges = requests.lock().unwrap();
    assert!(
        ranges
            .iter()
            .filter(|(start, _)| *start > 0 && *start < MIB)
            .count()
            >= 2
    );
    assert_eq!(ranges.iter().filter(|(start, _)| *start == 0).count(), 1);
}

#[test]
fn mode_changes_keep_ranges_across_restart() {
    let data = payload(16 * MIB + 777);
    let counts = Arc::new(Traffic::default());
    let server = counts.serve(data, false);
    let mut h = EngineHarness::new(2);
    let id = h.add_batch(&[format!("{}/file.bin", server.base_url)])[0].id;
    h.start(id);
    h.wait_until_downloaded(id, MIB as u64, Duration::from_secs(15));
    set_mode(&h, id, DownloadMode::Fixed, 4);
    h.wait_until_downloaded(id, 4 * MIB as u64, Duration::from_secs(15));
    set_mode(&h, id, DownloadMode::Capped, 1);
    h.engine.commands.send(EngineCommand::Pause(id)).unwrap();
    let paused = h.wait_for(id, TaskStatus::Paused, Duration::from_secs(5));
    assert_eq!(paused.segments.last().unwrap().start, 16 * MIB as u64);
    let dir = h.download_dir().to_owned();
    let path = h.shutdown_keep_files();
    let mut restarted = EngineHarness::from_state(path, dir);
    counts.peak.store(0, Ordering::SeqCst);
    restarted.resume(id);
    let task = restarted.wait_for(id, TaskStatus::Completed, Duration::from_secs(45));
    assert_eq!(task.mode, DownloadMode::Capped);
    assert_eq!(task.requested_segments, 1);
    assert_eq!(counts.peak.load(Ordering::SeqCst), 1);
    assert_eq!(
        sha256_hex(&std::fs::read(task.target_dir.join(task.filename)).unwrap()),
        sha256_hex(data)
    );
}

#[test]
fn range_ignored_after_probe_restarts_in_single_mode() {
    let data = payload(4 * MIB);
    let server = TestHttpServer::controlled(
        data,
        Arc::new(move |stream, _, _| {
            if headers(stream, 0, data.len(), data.len()) {
                let _ = stream.write_all(data);
            }
        }),
    );
    let mut h = EngineHarness::new(2);
    let id = h.add_batch(&[format!("{}/file.bin", server.base_url)])[0].id;
    h.start(id);
    let task = h.wait_for(id, TaskStatus::Completed, Duration::from_secs(15));
    assert_eq!(task.actual_segments, 1);
    assert_eq!(
        sha256_hex(&std::fs::read(task.target_dir.join(task.filename)).unwrap()),
        sha256_hex(data)
    );
}

#[test]
fn retry_after_is_honoured_and_cancel_stops_pending_retries() {
    let data = payload(8192);
    let times = Arc::new(Mutex::new(vec![]));
    let seen = times.clone();
    let server = TestHttpServer::controlled(
        data,
        Arc::new(move |stream, _, _| {
            seen.lock().unwrap().push(Instant::now());
            let _ = write!(
                stream,
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }),
    );
    let mut h = EngineHarness::new(2);
    let id = h.add_and_start(format!("{}/file.bin", server.base_url), 1);
    let deadline = Instant::now() + Duration::from_secs(12);
    while times.lock().unwrap().len() < 2 && Instant::now() < deadline {
        h.poll_once(Duration::from_millis(50));
    }
    h.engine.commands.send(EngineCommand::Cancel(id)).unwrap();
    h.wait_for(id, TaskStatus::Cancelled, Duration::from_secs(5));
    thread::sleep(Duration::from_millis(4200));
    let log = times.lock().unwrap();
    assert_eq!(log.len(), 2);
    assert!(log[1].duration_since(log[0]) >= Duration::from_secs(3));
}

#[test]
fn interrupted_transfer_stops_after_five_retries() {
    let data = payload(4096);
    let times = Arc::new(Mutex::new(vec![]));
    let seen = times.clone();
    let server = TestHttpServer::controlled(
        data,
        Arc::new(move |stream, start, body| {
            seen.lock().unwrap().push(Instant::now());
            headers(stream, start, body.len(), data.len());
        }),
    );
    let mut h = EngineHarness::new(1);
    let id = h.add_and_start(format!("{}/file.bin", server.base_url), 1);
    h.wait_for(id, TaskStatus::Failed, Duration::from_secs(90));
    let log = times.lock().unwrap();
    assert_eq!(log.len(), 6);
    for (n, pair) in log.windows(2).enumerate() {
        assert!(pair[1].duration_since(pair[0]) >= Duration::from_secs(2 << n));
    }
}

#[test]
fn resume_more_than_255_ranges_without_fetching_the_prefix() {
    use curl_downloader::{
        download::split_ranges,
        model::{RangeSupport, SegmentState},
        storage,
    };
    let data = payload(257 * 16384);
    let counts = Arc::new(Traffic::default());
    let server = counts.serve(data, false);
    let mut h = EngineHarness::new(2);
    let id = h.add_batch(&[format!("{}/file.bin", server.base_url)])[0].id;
    let dir = h.download_dir().to_owned();
    let state_path = h.shutdown_keep_files();
    let mut state = storage::load_state(&state_path).unwrap();
    let t = &mut state.tasks[0];
    t.mode = DownloadMode::Fixed;
    t.requested_segments = 12;
    t.range_support = RangeSupport::Supported;
    t.total_size = Some(data.len() as u64);
    t.actual_segments = 257;
    t.etag = Some("v1".into());
    t.segments = split_ranges(data.len() as u64, 257)
        .into_iter()
        .enumerate()
        .map(|(n, (start, end))| SegmentState {
            index: n as u32,
            start,
            end,
            downloaded: 0,
            started_unix_ms: None,
            completed_unix_ms: None,
            active_millis: 0,
        })
        .collect();
    storage::ensure_task_work_dir(t).unwrap();
    let prefix = 4096;
    t.segments[0].downloaded = prefix as u64;
    std::fs::write(
        storage::task_work_dir(t).join("segment-0.part"),
        &data[..prefix],
    )
    .unwrap();
    storage::save_state(&state_path, &state).unwrap();
    let mut restarted = EngineHarness::from_state(state_path, dir);
    restarted.resume(id);
    let task = restarted.wait_for(id, TaskStatus::Completed, Duration::from_secs(60));
    assert_eq!(task.actual_segments, 257);
    assert_eq!(task.segments.last().unwrap().index, 256);
    assert_eq!(counts.bytes.load(Ordering::Relaxed), data.len() - prefix);
    assert_eq!(
        sha256_hex(&std::fs::read(task.target_dir.join(task.filename)).unwrap()),
        sha256_hex(data)
    );
    let saved = storage::load_state(&restarted.shutdown_keep_files()).unwrap();
    assert_eq!(saved.tasks[0].segments.len(), 257);
    let _cleanup = EngineHarness::from_state(
        restarted.state_path().to_owned(),
        restarted.download_dir().to_owned(),
    );
}

#[test]
fn private_firefox_download_does_not_write_speed_history() {
    use curl_downloader::request_context::{WireRequestContext, WireRequestHeader};
    let data = payload(4 * MIB);
    let counts = Arc::new(Traffic::default());
    let server = counts.serve(data, false);
    let mut h = EngineHarness::new(2);
    let url = format!("{}/file.bin", server.base_url);
    let context = WireRequestContext {
        headers: vec![WireRequestHeader::new("Cookie", "session=fictional")],
        source_page_url: None,
        initial_url: url.clone(),
        final_url: url.clone(),
        incognito: true,
        cookie_store_id: None,
    };
    let id = h.add_firefox_configured_with_context_segments(url, "file.bin", context, 4);
    let task = h.wait_for(id, TaskStatus::Completed, Duration::from_secs(20));
    assert!(task.analysis.verified > 0);
    assert!(!h.state_path().with_file_name("speed-history.json").exists());
    assert_eq!(
        sha256_hex(&std::fs::read(task.target_dir.join(task.filename)).unwrap()),
        sha256_hex(data)
    );
}

#[test]
#[ignore = "controlled same-host speed comparison, run in isolation"]
fn smart_vs_one_transfer() {
    let data = payload(128 * MIB);
    let expected = sha256_hex(data);
    let mut runs = vec![];
    for mode in [DownloadMode::Capped, DownloadMode::Smart] {
        let counts = Arc::new(Traffic::default());
        let server = counts.serve(data, false);
        let mut h = EngineHarness::new(4);
        let id = h.add_batch(&[format!("{}/file.bin", server.base_url)])[0].id;
        set_mode(&h, id, mode, 1);
        let start = Instant::now();
        h.start(id);
        let task = h.wait_for(id, TaskStatus::Completed, Duration::from_secs(100));
        let elapsed = start.elapsed();
        let peak = counts.peak.load(Ordering::SeqCst);
        eprintln!(
            "{mode:?} {elapsed:?} peak={peak} analysis={:?}",
            task.analysis
        );
        assert_eq!(
            sha256_hex(&std::fs::read(task.target_dir.join(task.filename)).unwrap()),
            expected
        );
        assert_eq!(counts.bytes.load(Ordering::Relaxed), data.len());
        runs.push((elapsed, peak));
    }
    assert_eq!(runs[0].1, 1);
    assert!(runs[1].1 > 16 && runs[1].0 < runs[0].0);
}

#[test]
fn single_stream_measures_the_whole_response_even_after_progress_ticks() {
    let data = payload(3 * MIB);
    let counts = Arc::new(Traffic::default());
    let server = counts.serve(data, false);
    let mut h = EngineHarness::new(1);
    let id = h.add_batch(&[format!("{}/file.bin", server.base_url)])[0].id;
    h.start(id);
    let task = h.wait_for(id, TaskStatus::Completed, Duration::from_secs(20));
    assert_eq!(task.analysis.verified, 1);
    let bytes = task.analysis.single_bps.unwrap() * task.segments[0].active_millis as f64 / 1000.0;
    assert!(
        (bytes - data.len() as f64).abs() < 0.02 * data.len() as f64,
        "{bytes}"
    );
    assert_eq!(
        sha256_hex(&std::fs::read(task.target_dir.join(task.filename)).unwrap()),
        sha256_hex(data)
    );
}

#[test]
fn changed_validator_prevents_publication_even_when_length_matches() {
    let data = payload(4 * MIB);
    let server = TestHttpServer::controlled(
        data,
        Arc::new(move |stream, start, body| {
            let response = if body.len() == data.len() {
                "200 OK".to_string()
            } else {
                format!(
                    "206 Partial Content\r\nContent-Range: bytes {start}-{}/{}",
                    start + body.len() - 1,
                    data.len()
                )
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {response}\r\nETag: v2\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body);
        }),
    );
    for n in [4, 1] {
        let mut h = EngineHarness::new(2);
        let id = h.add_and_start(format!("{}/file.bin", server.base_url), n);
        let task = h.wait_for(id, TaskStatus::Failed, Duration::from_secs(8));
        assert_eq!(
            task.error.unwrap().kind,
            curl_downloader::model::ErrorKind::SourceChanged
        );
        assert!(!task.target_dir.join(task.filename).exists());
    }
}

#[test]
fn tail_handoff_survives_pause_and_restart_or_cancel() {
    let data = payload(4 * MIB);
    for cancel in [false, true] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ranges = requests.clone();
        let server = TestHttpServer::controlled(
            data,
            Arc::new(move |stream, start, body| {
                ranges.lock().unwrap().push(start);
                if headers(stream, start, body.len(), data.len()) {
                    for chunk in body.chunks(8192) {
                        if stream.write_all(chunk).is_err() {
                            break;
                        }
                        if start < MIB {
                            thread::sleep(Duration::from_millis(80));
                        }
                    }
                }
            }),
        );
        let mut h = EngineHarness::new(2);
        let id = h.add_batch(&[format!("{}/file.bin", server.base_url)])[0].id;
        set_mode(&h, id, DownloadMode::Fixed, 4);
        h.start(id);
        h.wait_for_segment(id, Duration::from_secs(15), |seg| {
            seg.index >= 4 && seg.downloaded > 0 && seg.active
        });
        let dir = h.download_dir().to_owned();
        if cancel {
            h.engine.commands.send(EngineCommand::Cancel(id)).unwrap();
            h.wait_for(id, TaskStatus::Cancelled, Duration::from_secs(5));
            let path = h.shutdown_keep_files();
            let mut restarted = EngineHarness::from_state(path, dir.clone());
            restarted.wait_for(id, TaskStatus::Cancelled, Duration::from_secs(5));
            assert!(!dir.join("file.bin").exists());
        } else {
            h.engine.commands.send(EngineCommand::Pause(id)).unwrap();
            h.wait_for(id, TaskStatus::Paused, Duration::from_secs(5));
            let path = h.shutdown_keep_files();
            let mut restarted = EngineHarness::from_state(path, dir);
            restarted.resume(id);
            let done = restarted.wait_for(id, TaskStatus::Completed, Duration::from_secs(40));
            assert!(done.segments.windows(2).all(|p| p[0].end + 1 == p[1].start));
            assert_eq!(
                sha256_hex(&std::fs::read(done.target_dir.join(done.filename)).unwrap()),
                sha256_hex(data)
            );
        }
        assert_eq!(
            requests
                .lock()
                .unwrap()
                .iter()
                .filter(|&&start| start == 0)
                .count(),
            1
        );
    }
}

#[test]
fn small_files_finish_while_a_large_download_is_active() {
    let large = payload(16 * MIB);
    let small = payload(65536);
    let busy = Arc::new(Traffic::default());
    let big = busy.serve(large, false);
    let tiny = Arc::new(Traffic::default()).serve(small, false);
    let mut h = EngineHarness::new(1);
    let tasks = h.add_batch(&[
        format!("{}/file.bin", big.base_url),
        format!("{}/file.bin", tiny.base_url),
        format!("{}/file.bin", tiny.base_url),
    ]);
    for t in &tasks {
        h.engine
            .commands
            .send(EngineCommand::UpdateDraft {
                id: t.id,
                url: t.original_url.clone(),
                filename: format!("file-{}.bin", t.id),
                target_dir: t.target_dir.clone(),
                requested_segments: 2,
                proxy: Default::default(),
            })
            .unwrap();
    }
    h.engine.commands.send(EngineCommand::StartAll).unwrap();
    for t in &tasks[1..] {
        let done = h.wait_for(t.id, TaskStatus::Completed, Duration::from_secs(20));
        assert!(busy.bytes.load(Ordering::Relaxed) < large.len());
        assert_eq!(
            sha256_hex(&std::fs::read(done.target_dir.join(done.filename)).unwrap()),
            sha256_hex(small)
        );
    }
    let done = h.wait_for(tasks[0].id, TaskStatus::Completed, Duration::from_secs(30));
    assert_eq!(
        sha256_hex(&std::fs::read(done.target_dir.join(done.filename)).unwrap()),
        sha256_hex(large)
    );
}
