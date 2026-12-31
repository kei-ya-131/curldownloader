mod support;

use curl_downloader::model::{ProxyProtocol, TaskStatus};

#[test]
fn authenticated_proxy_password_never_leaves_allowed_stdin_path() {
    let proxy = support::TestProxy::http(b"proxied", Some("Basic YWxpY2U6czNjcmV0"));
    let mut harness = support::EngineHarness::new(2);
    let id = harness.add_with_proxy(
        "http://download.test/file",
        ProxyProtocol::Http,
        &proxy.address,
        "alice",
        "s3cret",
    );
    harness.start(id);
    harness.wait_for(
        id,
        TaskStatus::Completed,
        std::time::Duration::from_secs(60),
    );
    assert!(
        !std::fs::read_to_string(harness.state_path())
            .unwrap()
            .contains("s3cret")
    );
    assert!(!harness.last_diagnostic(id).contains("s3cret"));
    assert!(!harness.last_command_line().contains("s3cret"));
}

#[test]
fn socks5_and_socks5h_select_local_or_remote_dns() {
    let proxy = support::TestProxy::socks5(b"ok");
    for protocol in [ProxyProtocol::Socks5, ProxyProtocol::Socks5h] {
        let mut harness = support::EngineHarness::new(1);
        let id = harness.add_with_proxy("http://localhost/file", protocol, &proxy.address, "", "");
        harness.start(id);
        let completed = harness.wait_for(
            id,
            TaskStatus::Completed,
            std::time::Duration::from_secs(60),
        );
        assert_eq!(
            std::fs::read(completed.target_dir.join("file")).unwrap(),
            b"ok"
        );
    }
    let atypes = proxy.recorded_atyp();
    assert_eq!(atypes.len(), 4);
    assert!(atypes[..2].iter().all(|atype| matches!(atype, 0x01 | 0x04)));
    assert!(atypes[2..].iter().all(|atype| *atype == 0x03));
}

#[test]
fn tunnel_disconnect_is_not_a_source_response_and_never_switches_to_direct() {
    use curl_downloader::model::EngineCommand;
    use std::io::{BufRead, BufReader, Write};
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", proxy.local_addr().unwrap());
    let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    origin.set_nonblocking(true).unwrap();
    let url = format!("https://{}/file.bin", origin.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        for attempt in 0..2 {
            let (mut s, _) = proxy.accept().unwrap();
            let mut reader = BufReader::new(&s);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut request).unwrap(), 0);
            }
            assert!(request.starts_with("CONNECT "));
            if attempt == 0 {
                s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .unwrap();
                std::thread::sleep(std::time::Duration::from_millis(200));
            } else {
                s.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        }
    });
    let mut h = support::EngineHarness::new(1);
    let id = h.add_with_proxy(&url, ProxyProtocol::Http, &address, "", "");
    h.start(id);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
    loop {
        assert!(std::time::Instant::now() < deadline);
        if let Ok(curl_downloader::model::EngineEvent::Snapshot(tasks)) = h
            .engine
            .events
            .recv_timeout(std::time::Duration::from_millis(200))
            && let Some(t) = tasks.iter().find(|t| t.analysis.retries == 1)
        {
            assert_eq!(t.analysis.proxy_status, Some(200));
            assert_eq!(t.analysis.source_status, None);
            assert!(!t.analysis.confirm_restart);
            break;
        }
    }
    let t = h.wait_for(
        id,
        TaskStatus::NeedsProxyPassword,
        std::time::Duration::from_secs(10),
    );
    assert_eq!(t.analysis.proxy_status, Some(407));
    assert_eq!(t.analysis.source_status, None);
    assert_eq!(
        origin.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    h.engine.commands.send(EngineCommand::Cancel(id)).unwrap();
    worker.join().unwrap();
}
