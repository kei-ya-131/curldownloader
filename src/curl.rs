use crate::model::{CurlSource, ProxyProtocol, ProxySettings};
use crate::request_context::RequestContext;
use sha2::{Digest, Sha256};
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

pub const CURL_BYTES: &[u8] = include_bytes!("../assets/curl.exe");
pub const CURL_EXE_SHA256: &str =
    "8d28c1093e0b6345917d2c1710c67f78f61834d76ef983ea9fb631c75e20312f";
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
static NEXT_RUNTIME_ID: AtomicU64 = AtomicU64::new(1);

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub struct CurlCommandSpec {
    pub args: Vec<OsString>,
    pub stdin_config: Option<Zeroizing<String>>,
}

impl CurlCommandSpec {
    pub fn base(proxy: &ProxySettings) -> Result<Self, String> {
        proxy.validate()?;
        let mut args = vec!["--disable".into()];
        let mut stdin_config = None;
        if !proxy.enabled {
            args.extend(["--noproxy".into(), "*".into()]);
        } else {
            let host = if proxy.host.contains(':') {
                format!("[{}]", proxy.host.trim_matches(['[', ']']))
            } else {
                proxy.host.clone()
            };
            args.extend([
                "--proxy".into(),
                format!("{}://{}:{}", proxy.protocol.scheme(), host, proxy.port).into(),
                "--noproxy".into(),
                "".into(),
            ]);
            match proxy.protocol {
                ProxyProtocol::Http | ProxyProtocol::Https => args.push("--proxy-anyauth".into()),
                ProxyProtocol::Socks5 | ProxyProtocol::Socks5h => {
                    if !proxy.username.is_empty() || proxy.password.is_some() {
                        args.push("--socks5-basic".into());
                    }
                }
            }
            if !proxy.username.is_empty() || proxy.password.is_some() {
                args.extend(["--config".into(), "-".into()]);
                let user = escape_config(&proxy.username)?;
                let pass =
                    escape_config(proxy.password.as_deref().map(String::as_str).unwrap_or(""))?;
                stdin_config = Some(Zeroizing::new(format!("proxy-user = \"{user}:{pass}\"\n")));
            }
        }
        Ok(Self { args, stdin_config })
    }

    pub fn arguments_text(&self) -> String {
        self.args
            .iter()
            .map(|argument| argument.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn escape_config(value: &str) -> Result<String, String> {
    if value.contains(['\0', '\r', '\n']) {
        return Err("Proxy 認證含有不允許字元".into());
    }
    Ok(value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn add_request_context(
    spec: &mut CurlCommandSpec,
    request_context: Option<&RequestContext>,
    request_url: &str,
) -> Result<(), String> {
    let Some(request_context) = request_context else {
        return Ok(());
    };
    let actual = url::Url::parse(request_url).map_err(|_| "下載網址無效".to_owned())?;
    let captured = url::Url::parse(request_context.final_url())
        .map_err(|_| "Firefox 授權網址無效".to_owned())?;
    if actual.origin() != captured.origin() {
        return Err("下載來源與 Firefox 授權來源不同，請在 Firefox 重新授權".into());
    }
    // curl scopes Cookie/Authorization across redirects, but forwards custom
    // headers. Never forward an unknown secret to an uncaptured destination.
    if request_context.iter_headers().any(|(name, value)| {
        crate::request_context::sensitive_header(name, value)
            && !matches!(
                name.to_ascii_lowercase().as_str(),
                "cookie" | "authorization"
            )
    }) {
        spec.args.extend(["--max-redirs".into(), "0".into()]);
    }
    let config = spec
        .stdin_config
        .get_or_insert_with(|| Zeroizing::new(String::new()));
    if !spec.args.iter().any(|argument| argument == "--config") {
        spec.args.extend(["--config".into(), "-".into()]);
    }
    for (name, value) in request_context.iter_headers() {
        let name = escape_config(name).map_err(|_| "請求標頭含有不允許字元".to_owned())?;
        let value = escape_config(value).map_err(|_| "請求標頭含有不允許字元".to_owned())?;
        config.push_str("header = \"");
        config.push_str(&name);
        config.push_str(": ");
        config.push_str(&value);
        config.push_str("\"\n");
    }
    Ok(())
}

pub struct CurlRuntime {
    pub exe: PathBuf,
    root: PathBuf,
}

impl CurlRuntime {
    pub fn extract() -> io::Result<Self> {
        match Self::extract_embedded() {
            Ok(runtime) if curl_is_usable(&runtime.exe) => Ok(runtime),
            result => {
                let exe = find_usable_curl_from_path(std::env::var_os("PATH").as_deref())
                    .ok_or_else(|| {
                        result
                            .err()
                            .unwrap_or_else(|| io::Error::other("無法啟動 curl"))
                    })?;
                Ok(Self {
                    exe,
                    root: PathBuf::new(),
                })
            }
        }
    }

    fn extract_embedded() -> io::Result<Self> {
        if sha256_hex(CURL_BYTES) != CURL_EXE_SHA256 {
            return Err(io::Error::other("內嵌 curl 校驗失敗"));
        }
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis();
        let runtime_id = NEXT_RUNTIME_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "CurlDownloader-{}-{millis}-{runtime_id}",
            std::process::id()
        ));
        fs::create_dir(&root)?;
        let exe = root.join("curl.exe");
        fs::write(&exe, CURL_BYTES)?;
        if sha256_hex(&fs::read(&exe)?) != CURL_EXE_SHA256 {
            return Err(io::Error::other("解壓 curl 校驗失敗"));
        }
        Ok(Self { exe, root })
    }

    pub fn source(&self) -> CurlSource {
        if self.root.as_os_str().is_empty() {
            CurlSource::Local
        } else {
            CurlSource::Embedded
        }
    }

    pub fn spawn(&self, spec: &mut CurlCommandSpec, stdout: Stdio) -> io::Result<Child> {
        let mut command = Command::new(&self.exe);
        command
            .args(&spec.args)
            .stdin(if spec.stdin_config.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(stdout)
            .stderr(Stdio::piped());
        hide_console_window(&mut command);
        let mut child = command.spawn()?;
        if let (Some(config), Some(mut stdin)) = (spec.stdin_config.take(), child.stdin.take()) {
            if let Err(error) = stdin
                .write_all(config.as_bytes())
                .and_then(|_| stdin.flush())
            {
                drop(stdin);
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
        Ok(child)
    }
}

impl Drop for CurlRuntime {
    fn drop(&mut self) {
        if !self.root.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn find_usable_curl_from_path(path_value: Option<&OsStr>) -> Option<PathBuf> {
    let path_value = path_value?;
    for directory in std::env::split_paths(path_value).filter(|path| !path.as_os_str().is_empty()) {
        let candidate = directory.join(if cfg!(target_os = "windows") {
            "curl.exe"
        } else {
            "curl"
        });
        let Ok(candidate) = fs::canonicalize(candidate) else {
            continue;
        };
        if candidate.is_file() && curl_is_usable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn curl_is_usable(executable: &Path) -> bool {
    let mut command = Command::new(executable);
    command
        .args(["--disable", "--version"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    hide_console_window(&mut command);
    let Ok(output) = command.output() else {
        return false;
    };
    let info = String::from_utf8_lossy(&output.stdout);
    // %{json} requires curl 7.70.0. The compatibility path needs HTTP(S),
    // byte ranges and stdin config but never assumes --parallel support.
    let version = info.split_whitespace().nth(1).and_then(|version| {
        let mut fields = version.split('.');
        Some((
            fields.next()?.parse::<u32>().ok()?,
            fields.next()?.parse::<u32>().ok()?,
        ))
    });
    output.status.success()
        && version >= Some((7, 70))
        && info.lines().any(|line| {
            line.starts_with("Protocols:")
                && ["http", "https"]
                    .iter()
                    .all(|p| line.split_whitespace().any(|v| v == *p))
        })
}

fn hide_console_window(command: &mut Command) {
    #[cfg(target_os = "windows")]
    command.creation_flags(CREATE_NO_WINDOW);
}

#[derive(Clone, Debug, Default)]
pub struct ProbeMetadata {
    pub effective_url: String,
    pub http_code: u16,
    pub total_size: Option<u64>,
    pub range_support: crate::model::RangeSupport,
    pub content_disposition: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

#[derive(Debug)]
pub struct CurlOutcome {
    pub exit_code: i32,
    pub stderr: String,
    pub headers: String,
}

fn add_transfer_defaults(spec: &mut CurlCommandSpec) {
    spec.args.extend(
        [
            "--fail",
            "--show-error",
            "--silent",
            "--connect-timeout",
            "30",
            "--globoff",
        ]
        .into_iter()
        .map(Into::into),
    );
}

pub fn build_head_probe(
    proxy: &ProxySettings,
    request_context: Option<&RequestContext>,
    url: &str,
    headers: &Path,
) -> Result<CurlCommandSpec, String> {
    let mut spec = CurlCommandSpec::base(proxy)?;
    add_request_context(&mut spec, request_context, url)?;
    add_transfer_defaults(&mut spec);
    spec.args.extend([
        "--head".into(),
        "--dump-header".into(),
        headers.as_os_str().into(),
        "--output".into(),
        "NUL".into(),
        "--write-out".into(),
        "{\"http_code\":%{response_code}}".into(),
        url.into(),
    ]);
    Ok(spec)
}

pub fn build_range_probe(
    proxy: &ProxySettings,
    request_context: Option<&RequestContext>,
    url: &str,
    headers: &Path,
) -> Result<CurlCommandSpec, String> {
    let mut spec = CurlCommandSpec::base(proxy)?;
    add_request_context(&mut spec, request_context, url)?;
    add_transfer_defaults(&mut spec);
    spec.args.extend([
        "--range".into(),
        "0-0".into(),
        "--max-filesize".into(),
        "1".into(),
        "--dump-header".into(),
        headers.as_os_str().into(),
        "--output".into(),
        "NUL".into(),
        "--write-out".into(),
        "{\"http_code\":%{response_code}}".into(),
        url.into(),
    ]);
    Ok(spec)
}

fn add_if_range(spec: &mut CurlCommandSpec, validator: Option<&str>) -> Result<(), String> {
    if let Some(value) = validator {
        if value.contains(['\0', '\r', '\n']) {
            return Err("來源驗證值含有不允許字元".into());
        }
        spec.args
            .extend(["--header".into(), format!("If-Range: {value}").into()]);
    }
    Ok(())
}

pub fn build_single_transfer(
    proxy: &ProxySettings,
    request_context: Option<&RequestContext>,
    url: &str,
    output: &Path,
    existing: u64,
    if_range: Option<&str>,
    headers: &Path,
) -> Result<CurlCommandSpec, String> {
    let mut spec = CurlCommandSpec::base(proxy)?;
    add_request_context(&mut spec, request_context, url)?;
    add_transfer_defaults(&mut spec);
    spec.args.extend([
        "--dump-header".into(),
        headers.as_os_str().into(),
        "--output".into(),
        output.as_os_str().into(),
    ]);
    if existing > 0 {
        spec.args.extend(["--continue-at".into(), "-".into()]);
    }
    if existing > 0 {
        add_if_range(&mut spec, if_range)?;
    }
    spec.args.push(url.into());
    Ok(spec)
}

#[allow(clippy::too_many_arguments)]
pub fn build_segment_transfer(
    proxy: &ProxySettings,
    request_context: Option<&RequestContext>,
    url: &str,
    start: u64,
    end: u64,
    existing: u64,
    if_range: Option<&str>,
    headers: &Path,
) -> Result<CurlCommandSpec, String> {
    let length = end
        .checked_sub(start)
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| "分段範圍無效".to_owned())?;
    if existing > length {
        return Err("分段部分檔超出範圍".into());
    }
    let adjusted_start = start
        .checked_add(existing)
        .ok_or_else(|| "分段續傳偏移無效".to_owned())?;
    let remaining = length - existing;
    let mut spec = CurlCommandSpec::base(proxy)?;
    add_request_context(&mut spec, request_context, url)?;
    add_transfer_defaults(&mut spec);
    add_if_range(&mut spec, if_range)?;
    spec.args.extend([
        "--range".into(),
        format!("{adjusted_start}-{end}").into(),
        "--max-filesize".into(),
        remaining.to_string().into(),
        "--dump-header".into(),
        headers.as_os_str().into(),
        "--output".into(),
        "-".into(),
        url.into(),
    ]);
    Ok(spec)
}

// All URLs, per-transfer paths and credentials travel through stdin. Each
// --next resets curl's local options, so every transfer gets its own config.
pub fn parallel_segments(
    task: &crate::model::DownloadTask,
    context: Option<&RequestContext>,
    work: &Path,
    segments: &[&crate::model::SegmentState],
) -> Result<CurlCommandSpec, String> {
    let url = task.effective_url.as_deref().unwrap_or(&task.original_url);
    let mut config = Zeroizing::new(String::new());
    for (position, segment) in segments.iter().enumerate() {
        if position != 0 {
            config.push_str("next\n");
        }
        let index = segment.index;
        let headers = work.join(format!("headers-segment-{index}.txt"));
        let spec = build_segment_transfer(
            &task.proxy,
            context,
            url,
            segment.start,
            segment.end,
            0,
            task.etag.as_deref().or(task.last_modified.as_deref()),
            &headers,
        )?;
        if let Some(credentials) = spec.stdin_config {
            config.push_str(&credentials);
        }
        let mut args = spec.args.iter().skip(1).peekable();
        while let Some(arg) = args.next() {
            let option = arg.to_str().ok_or("無效的 curl 參數")?;
            if args.peek().is_none() {
                config.push_str(&format!("url = \"{}\"\n", escape_config(url)?));
                break;
            }
            match option {
                "--config" => {
                    args.next();
                }
                "--output" => {
                    args.next();
                    let path = work.join(format!("segment-{index}.part"));
                    config.push_str(&format!(
                        "output = \"{}\"\n",
                        escape_config(path.to_str().ok_or("無效的分段路徑")?)?
                    ));
                }
                "--show-error" => {} // Per-transfer errors use write-out, never fill the stderr pipe.
                "--globoff" | "--location" | "--fail" | "--silent" | "--proxy-anyauth"
                | "--socks5-basic" => {
                    config.push_str(option.trim_start_matches('-'));
                    config.push('\n');
                }
                _ => {
                    let val = args
                        .next()
                        .and_then(|v| v.to_str())
                        .ok_or("缺少 curl 參數")?;
                    config.push_str(&format!(
                        "{} = \"{}\"\n",
                        option.trim_start_matches('-'),
                        escape_config(val)?
                    ));
                }
            }
        }
        config.push_str(&format!("write-out = \"{index} %{{exitcode}} %{{time_starttransfer}} %{{time_total}} %{{size_download}}\\n\"\n"));
    }
    Ok(CurlCommandSpec {
        args: vec![
            "--disable".into(),
            "--parallel".into(),
            // With HTTP/1.1, waiting for multiplexing can serialize the whole
            // batch. The engine has already admitted every request here.
            "--parallel-immediate".into(),
            "--parallel-max".into(),
            segments.len().to_string().into(),
            "--config".into(),
            "-".into(),
        ],
        stdin_config: Some(config),
    })
}

pub fn parse_probe(headers: &str, fallback_url: &str) -> Result<ProbeMetadata, String> {
    let normalized = headers.replace("\r\n", "\n");
    let blocks: Vec<&str> = normalized.split("\n\n").collect();
    let block = blocks
        .iter()
        .rev()
        .find(|candidate| candidate.trim_start().starts_with("HTTP/"))
        .ok_or_else(|| "找不到 HTTP 探測回應標頭".to_owned())?;
    let mut meta = ProbeMetadata {
        effective_url: fallback_url.to_owned(),
        ..ProbeMetadata::default()
    };
    let mut content_range = None;
    for (index, line) in block.lines().enumerate() {
        if index == 0 {
            let mut parts = line.split_whitespace();
            let _version = parts.next();
            meta.http_code = parts
                .next()
                .ok_or_else(|| "HTTP 狀態列缺少狀態碼".to_owned())?
                .parse()
                .map_err(|_| "HTTP 狀態碼無效".to_owned())?;
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                if meta.total_size.is_none() {
                    meta.total_size = value.parse().ok();
                }
            }
            "content-range" => {
                content_range = parse_content_range(value);
                if let Some((_, _, total)) = content_range {
                    meta.total_size = Some(total);
                }
            }
            "content-disposition" => meta.content_disposition = Some(value.to_owned()),
            "etag" => meta.etag = Some(value.to_owned()),
            "last-modified" => meta.last_modified = Some(value.to_owned()),
            _ => {}
        }
    }
    if meta.http_code == 206 && content_range.is_some() && meta.total_size.is_some() {
        meta.range_support = crate::model::RangeSupport::Supported;
    } else {
        meta.range_support = crate::model::RangeSupport::Unsupported;
    }
    if let Some(json) = normalized.lines().find_map(|line| {
        let line = line.trim();
        line.starts_with('{')
            .then(|| serde_json::from_str::<serde_json::Value>(line).ok())
            .flatten()
    }) {
        if let Some(url) = json.get("url_effective").and_then(|value| value.as_str()) {
            meta.effective_url = url.to_owned();
        }
        if let Some(code) = json.get("http_code").and_then(|value| value.as_u64()) {
            meta.http_code = code as u16;
        }
    }
    Ok(meta)
}

pub fn parse_last_http_status(headers: &str) -> Option<u16> {
    headers
        .replace("\r\n", "\n")
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let version = parts.next()?;
            if !version.starts_with("HTTP/") {
                return None;
            }
            let status = parts.next()?.parse().ok()?;
            let tunnel = status == 200
                && parts
                    .next()
                    .is_some_and(|v| v.eq_ignore_ascii_case("connection"))
                && parts
                    .next()
                    .is_some_and(|v| v.eq_ignore_ascii_case("established"));
            Some((!tunnel).then_some(status))
        })
        .next_back()
        .flatten()
}

fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()?, total.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;
    use crate::request_context::{WireRequestContext, WireRequestHeader, prepare};

    #[test]
    fn embedded_curl_has_pinned_hash() {
        assert_eq!(sha256_hex(CURL_BYTES), CURL_EXE_SHA256);
    }

    #[test]
    fn direct_mode_ignores_environment_proxy() {
        let spec = CurlCommandSpec::base(&ProxySettings::default()).unwrap();
        assert_eq!(spec.args[0], "--disable");
        assert!(spec.arguments_text().contains("--noproxy *"));
    }

    #[test]
    fn password_only_enters_stdin_config() {
        let mut proxy = ProxySettings {
            enabled: true,
            protocol: ProxyProtocol::Socks5h,
            host: "proxy.test".into(),
            port: 1080,
            username: "alice".into(),
            ..ProxySettings::default()
        };
        proxy.set_password("s3cret".into()).unwrap();
        let spec = CurlCommandSpec::base(&proxy).unwrap();
        assert!(!spec.arguments_text().contains("s3cret"));
        assert!(
            spec.stdin_config
                .as_deref()
                .unwrap()
                .contains("alice:s3cret")
        );
    }

    #[test]
    fn socks_protocols_are_selected_per_task() {
        let mut proxy = ProxySettings {
            enabled: true,
            protocol: ProxyProtocol::Socks5,
            host: "127.0.0.1".into(),
            port: 1080,
            ..ProxySettings::default()
        };
        let socks5 = CurlCommandSpec::base(&proxy).unwrap();
        assert!(socks5.arguments_text().contains("socks5://127.0.0.1:1080"));
        proxy.protocol = ProxyProtocol::Socks5h;
        let socks5h = CurlCommandSpec::base(&proxy).unwrap();
        assert!(
            socks5h
                .arguments_text()
                .contains("socks5h://127.0.0.1:1080")
        );
    }

    #[test]
    fn parses_last_redirect_header_block() {
        let headers = "HTTP/1.1 302 Found\r\nLocation: /file\r\n\r\nHTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/1000\r\nContent-Disposition: attachment; filename=real.bin\r\nETag: \"v1\"\r\n\r\n";
        let meta = parse_probe(headers, "https://example.test/file").unwrap();
        assert_eq!(meta.total_size, Some(1000));
        assert_eq!(meta.range_support, crate::model::RangeSupport::Supported);
        assert_eq!(
            meta.content_disposition.as_deref(),
            Some("attachment; filename=real.bin")
        );
    }

    #[test]
    fn parses_last_http_status_from_redirects_and_metadata() {
        let headers = "HTTP/1.1 302 Found\r\nLocation: /login\r\n\r\nHTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n{\"http_code\":403}\n";
        assert_eq!(parse_last_http_status(headers), Some(403));
        assert_eq!(parse_last_http_status("{\"http_code\":403}\n"), None);
    }

    #[test]
    fn segment_resume_uses_adjusted_range_without_continue_at() {
        let proxy = ProxySettings::default();
        let spec = build_segment_transfer(
            &proxy,
            None,
            "https://example.test/a",
            100,
            199,
            25,
            Some("\"v1\""),
            std::path::Path::new("headers.txt"),
        )
        .unwrap();
        let args = spec.arguments_text();
        assert!(args.contains("--range 125-199"));
        assert!(!args.contains("--continue-at"));
        assert!(args.contains("If-Range: \"v1\""));
    }

    #[test]
    fn authorization_headers_are_scoped_to_the_captured_origin() {
        let context = prepare(WireRequestContext {
            headers: vec![WireRequestHeader::new("Cookie", "session=secret")],
            source_page_url: None,
            initial_url: "https://origin.test/start".into(),
            final_url: "https://cdn.test/file".into(),
            incognito: false,
            cookie_store_id: None,
        })
        .unwrap();
        for target in [
            "https://origin.test/start",
            "https://cdn.test:8443/file",
            "http://cdn.test/file",
        ] {
            assert!(
                build_head_probe(
                    &ProxySettings::default(),
                    Some(&context.runtime),
                    target,
                    Path::new("headers.txt")
                )
                .is_err()
            );
        }
        assert!(
            build_head_probe(
                &ProxySettings::default(),
                Some(&context.runtime),
                "https://cdn.test/file",
                Path::new("headers.txt")
            )
            .is_ok()
        );
    }

    #[test]
    fn custom_secrets_cannot_follow_a_new_redirect() {
        let context = prepare(WireRequestContext {
            headers: vec![WireRequestHeader::new("X-Session-Token", "secret")],
            source_page_url: None,
            initial_url: "https://files.test/file".into(),
            final_url: "https://files.test/file".into(),
            incognito: false,
            cookie_store_id: None,
        })
        .unwrap();
        let spec = build_head_probe(
            &ProxySettings::default(),
            Some(&context.runtime),
            "https://files.test/file",
            Path::new("headers.txt"),
        )
        .unwrap();
        assert!(spec.arguments_text().contains("--max-redirs 0"));
    }

    #[test]
    fn request_context_headers_are_written_only_to_stdin_config() {
        let context = prepare(WireRequestContext {
            headers: vec![
                WireRequestHeader::new("Cookie", "session=secret"),
                WireRequestHeader::new("Referer", "https://app.test/page"),
                WireRequestHeader::new("Accept-Encoding", "gzip"),
            ],
            source_page_url: Some("https://app.test/page".into()),
            initial_url: "https://files.test/a.pdf".into(),
            final_url: "https://files.test/a.pdf".into(),
            incognito: false,
            cookie_store_id: Some("firefox-default".into()),
        })
        .unwrap();
        let spec = build_single_transfer(
            &ProxySettings::default(),
            Some(&context.runtime),
            "https://files.test/a.pdf",
            std::path::Path::new("payload.part"),
            0,
            None,
            std::path::Path::new("headers.txt"),
        )
        .unwrap();
        let args = spec.arguments_text();
        assert!(!args.contains("session=secret"));
        let config = spec.stdin_config.as_deref().unwrap();
        assert!(config.contains("Cookie: session=secret"));
        assert!(config.contains("Referer: https://app.test/page"));
        assert!(!config.contains("Accept-Encoding"));
    }

    #[test]
    fn prefers_a_usable_local_curl_from_path() {
        let first = test_dir("local-curl-first");
        let second = test_dir("local-curl-second");
        let first_exe = first.join("curl.exe");
        let second_exe = second.join("curl.exe");
        fs::write(&first_exe, CURL_BYTES).unwrap();
        fs::write(&second_exe, CURL_BYTES).unwrap();
        let path = std::env::join_paths([&first, &second]).unwrap();
        let expected = fs::canonicalize(&first_exe).unwrap();

        assert_eq!(
            find_usable_curl_from_path(Some(path.as_os_str())),
            Some(expected)
        );

        let _ = fs::remove_dir_all(first);
        let _ = fs::remove_dir_all(second);
    }

    #[test]
    fn ignores_a_local_curl_that_cannot_start() {
        let directory = test_dir("local-curl-invalid");
        let executable = directory.join("curl.exe");
        fs::write(&executable, b"not a Windows executable").unwrap();
        let path = std::env::join_paths([&directory]).unwrap();

        assert_eq!(find_usable_curl_from_path(Some(path.as_os_str())), None);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn embedded_runtime_reuses_one_executable_for_multiple_jobs() {
        let runtime = CurlRuntime::extract_embedded().unwrap();
        assert_eq!(runtime.source(), crate::model::CurlSource::Embedded);
        let mut spec = CurlCommandSpec {
            args: vec!["--version".into()],
            stdin_config: None,
        };
        let mut child = runtime.spawn(&mut spec, Stdio::null()).unwrap();
        assert!(child.wait().unwrap().success());
        let files = fs::read_dir(&runtime.root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(files, vec![OsString::from("curl.exe")]);
    }

    fn test_dir(label: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("curl-downloader-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }
}
