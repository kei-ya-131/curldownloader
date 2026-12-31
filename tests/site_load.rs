mod support;
use curl_downloader::{
    curl::sha256_hex,
    model::{DownloadMode, EngineCommand, TaskStatus},
};
use std::{
    io::Write,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use support::{EngineHarness, TestHttpServer};

#[test]
#[ignore = "compare the 220.10 MiB fixture on the same host and build profile"]
fn site_load_220_mib() {
    let data: &'static [u8] = vec![0u8; 220 * 1024 * 1024 + 104858].leak();
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = events.clone();
    let server = TestHttpServer::controlled(
        data,
        Arc::new(move |s, start, body| {
            seen.lock().unwrap().push((start, body.len()));
            let status = if body.len() == data.len() {
                "200 OK".into()
            } else {
                format!(
                    "206 Partial Content\r\nContent-Range: bytes {start}-{}/{}",
                    start + body.len() - 1,
                    data.len()
                )
            };
            write!(
                s,
                "HTTP/1.1 {status}\r\nETag: v1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            s.write_all(body).unwrap();
        }),
    );
    let mut h = EngineHarness::new(2);
    let id = h.add_batch(&[format!("{}/file.bin", server.base_url)])[0].id;
    h.engine
        .commands
        .send(EngineCommand::SetConcurrency {
            id,
            mode: DownloadMode::Capped,
            limit: 1,
        })
        .unwrap();
    let now = Instant::now();
    h.start(id);
    let t = h.wait_for(id, TaskStatus::Completed, Duration::from_secs(120));
    let elapsed = now.elapsed().as_secs_f64();
    let mut offset = 0;
    let calls = events.lock().unwrap();
    for &(start, len) in calls.iter() {
        assert_eq!(start, offset);
        offset += len;
    }
    assert_eq!(offset, data.len());
    eprintln!(
        "seconds={elapsed:.3} MiB/s={:.2} GET={} bytes={offset} peak_children={}",
        offset as f64 / 1048576.0 / elapsed,
        calls.len(),
        h.max_observed_processes()
    );
    assert_eq!(
        sha256_hex(&std::fs::read(t.target_dir.join(t.filename)).unwrap()),
        sha256_hex(data)
    );
    assert_eq!(calls.len(), 1);
}

#[test]
#[ignore = "run with and without SITE_LOAD_SHARED, on an otherwise idle host"]
fn controlled_bandwidth() {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        thread,
    };
    let shared = std::env::var_os("SITE_LOAD_SHARED").is_some();
    let data: &'static [u8] = vec![77; 80 * 1024 * 1024].leak();
    let traffic = Arc::new((
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        Mutex::new(Instant::now()),
    ));
    let tx = traffic.clone();
    let server = TestHttpServer::controlled(
        data,
        Arc::new(move |s, start, body| {
            tx.0.fetch_add(1, Ordering::Relaxed);
            let status = if body.len() == data.len() {
                "200 OK".into()
            } else {
                format!(
                    "206 Partial Content\r\nContent-Range: bytes {start}-{}/{}",
                    start + body.len() - 1,
                    data.len()
                )
            };
            if write!(
                s,
                "HTTP/1.1 {status}\r\nETag: v1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .is_err()
            {
                return;
            }
            let mut next = Instant::now();
            for chunk in body.chunks(32768) {
                if shared {
                    let mut slot = tx.2.lock().unwrap();
                    next = next.max(*slot);
                    *slot = next + Duration::from_millis(8);
                }
                thread::sleep(next.saturating_duration_since(Instant::now()));
                if s.write_all(chunk).is_err() {
                    break;
                }
                tx.1.fetch_add(chunk.len(), Ordering::Relaxed);
                next += Duration::from_millis(8);
            }
        }),
    );
    let mut h = EngineHarness::new(4);
    let id = h.add_batch(&[format!("{}/file.bin", server.base_url)])[0].id;
    let now = Instant::now();
    h.start(id);
    let t = h.wait_for(id, TaskStatus::Completed, Duration::from_secs(100));
    let elapsed = now.elapsed().as_secs_f64();
    eprintln!(
        "shared={shared} seconds={elapsed:.3} MiB/s={:.2} GET={} server_bytes={} peak_children={}",
        80.0 / elapsed,
        traffic.0.load(Ordering::Relaxed),
        traffic.1.load(Ordering::Relaxed),
        h.max_observed_processes()
    );
    assert_eq!(
        sha256_hex(&std::fs::read(t.target_dir.join(t.filename)).unwrap()),
        sha256_hex(data)
    );
}
