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
