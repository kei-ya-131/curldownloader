use serde::{Deserialize, Serialize};
use std::{fmt, path::PathBuf, sync::mpsc::Sender};
use url::Host;
use zeroize::Zeroizing;

use crate::request_context::{PreparedRequestContext, SourceAuthorization, StoredRequestContext};

pub type TaskId = u64;

pub fn domain_for(value: &str) -> Option<String> {
    let url = url::Url::parse(value).ok()?;
    url.host_str().map(str::to_owned)
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum ProxyProtocol {
    #[default]
    Http,
    Https,
    Socks5,
    Socks5h,
}

impl ProxyProtocol {
    pub fn scheme(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Socks5 => "socks5",
            Self::Socks5h => "socks5h",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Self::Http | Self::Https => 8080,
            Self::Socks5 | Self::Socks5h => 1080,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct ProxySettings {
    pub enabled: bool,
    pub protocol: ProxyProtocol,
    pub host: String,
    pub port: u16,
    pub username: String,
    #[serde(skip, default)]
    pub password: Option<Zeroizing<String>>,
    pub requires_password: bool,
}

impl Default for ProxySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            protocol: ProxyProtocol::Http,
            host: String::new(),
            port: 8080,
            username: String::new(),
            password: None,
            requires_password: false,
        }
    }
}

impl fmt::Debug for ProxySettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxySettings")
            .field("enabled", &self.enabled)
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("requires_password", &self.requires_password)
            .finish()
    }
}

impl ProxySettings {
    pub fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        if self.host.is_empty() || self.host.contains(['\0', '\r', '\n']) {
            return Err("Proxy 主機含有不允許字元".into());
        }
        if self.host.contains("://")
            || self.host.contains(['/', '?', '#', '@'])
            || Host::parse(self.host.trim_matches(['[', ']'])).is_err()
        {
            return Err("Proxy 主機格式無效".into());
        }
        if self.port == 0 {
            return Err("Proxy 連接埠必須介乎 1 至 65535".into());
        }
        if self.username.contains(['\0', '\r', '\n', ':']) {
            return Err("Proxy 帳號含有不允許字元".into());
        }
        if self
            .password
            .as_deref()
            .is_some_and(|password| password.contains(['\0', '\r', '\n']))
        {
            return Err("Proxy 密碼含有不允許字元".into());
        }
        Ok(())
    }

    pub fn set_password(&mut self, password: String) -> Result<(), String> {
        if password.contains(['\0', '\r', '\n']) {
            return Err("Proxy 密碼含有不允許字元".into());
        }
        self.requires_password = !password.is_empty();
        self.password = (!password.is_empty()).then(|| Zeroizing::new(password));
        Ok(())
    }

    pub fn set_password_secret(&mut self, password: Zeroizing<String>) -> Result<(), String> {
        if password.contains(['\0', '\r', '\n']) {
            return Err("Proxy 密碼含有不允許字元".into());
        }
        self.requires_password = !password.is_empty();
        self.password = (!password.is_empty()).then_some(password);
        Ok(())
    }

    pub fn clear_password(&mut self) {
        self.password = None;
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum TaskStatus {
    Queued,
    Probing,
    Downloading,
    Pausing,
    Paused,
    NeedsProxyPassword,
    NeedsFirefoxAuthorization,
    AwaitingFileDecision,
    Finalizing,
    Completed,
    Failed,
    Cancelled,
    #[serde(other)]
    Unknown,
}

/// Where a task was created.  The origin is persisted for recovery and for
/// future UI routing decisions.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum TaskOrigin {
    #[default]
    Gui,
    Firefox,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FileDecision {
    Overwrite,
    Cancel,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TargetFingerprint {
    pub length: u64,
    #[serde(default)]
    pub modified_unix_nanos: Option<u128>,
    /// Stable file identity when the platform exposes one.  This catches a
    /// replacement with identical size and timestamps without hashing the
    /// entire file during task creation.
    #[serde(default)]
    pub file_identity: Option<[u64; 2]>,
    #[serde(default)]
    pub content_digest: Option<[u8; 32]>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum RangeSupport {
    #[default]
    Unknown,
    Supported,
    Unsupported,
}

pub const CURRENT_SCHEMA_VERSION: u32 = 5;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadMode {
    #[default]
    Legacy,
    Smart,
    Capped,
    Fixed,
    Single,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SiteRule {
    pub mode: DownloadMode,
    pub limit: u16,
    pub per_second: Option<u16>,
}
pub type SiteRules = std::collections::BTreeMap<String, SiteRule>;
fn legacy_explicit() -> bool {
    true
}

impl DownloadMode {
    pub fn single(self, limit: u16) -> bool {
        self == Self::Single || (matches!(self, Self::Capped | Self::Fixed) && limit == 1)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Legacy => "舊版分段",
            Self::Smart => "智能",
            Self::Capped => "智能＋指定上限",
            Self::Fixed => "手動固定",
            Self::Single => "單線下載",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SegmentState {
    pub index: u32,
    pub start: u64,
    pub end: u64,
    pub downloaded: u64,
    #[serde(default)]
    pub started_unix_ms: Option<u64>,
    #[serde(default)]
    pub completed_unix_ms: Option<u64>,
    #[serde(default)]
    pub active_millis: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SegmentSnapshot {
    pub index: u32,
    pub start: u64,
    pub end: u64,
    pub downloaded: u64,
    pub started_unix_ms: Option<u64>,
    pub completed_unix_ms: Option<u64>,
    pub active_millis: u64,
    pub active: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ErrorKind {
    Input,
    Proxy,
    Network,
    Http,
    Disk,
    Curl,
    SourceChanged,
    Internal,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TaskError {
    pub kind: ErrorKind,
    pub summary: String,
    pub code: Option<i32>,
    pub diagnostic: String,
    pub action: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DownloadTask {
    #[serde(default)]
    pub recheck: bool,
    #[serde(default)]
    pub confirmation: bool,
    #[serde(default)]
    pub generation: u32,
    #[serde(default)]
    pub retained: u64,
    #[serde(default = "legacy_explicit")]
    pub explicit_mode: bool,
    #[serde(default)]
    pub traffic: TrafficTotals,
    pub id: TaskId,
    pub original_url: String,
    pub effective_url: Option<String>,
    pub filename: String,
    pub target_dir: PathBuf,
    pub requested_segments: u16,
    #[serde(default)]
    pub mode: DownloadMode,
    pub actual_segments: u32,
    pub total_size: Option<u64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub range_support: RangeSupport,
    pub proxy: ProxySettings,
    pub status: TaskStatus,
    #[serde(default)]
    pub request_context: StoredRequestContext,
    #[serde(default)]
    pub authorization: SourceAuthorization,
    #[serde(default)]
    pub reauthorization_requested: bool,
    #[serde(default)]
    pub origin: TaskOrigin,
    /// Native-messaging request id used to make Firefox retries idempotent.
    #[serde(default)]
    pub external_request_id: Option<String>,
    #[serde(default)]
    pub overwrite_approval: Option<FileDecision>,
    #[serde(default)]
    pub pending_target_fingerprint: Option<TargetFingerprint>,
    pub segments: Vec<SegmentState>,
    pub active_millis: u64,
    pub created_unix_ms: u64,
    #[serde(default)]
    pub completed_unix_ms: Option<u64>,
    pub last_error: Option<TaskError>,
}

impl DownloadTask {
    pub(crate) fn validator(&self) -> Option<&str> {
        self.etag
            .as_deref()
            .filter(|v| !v.trim().is_empty() && !v.starts_with("W/"))
            .or_else(|| {
                self.last_modified
                    .as_deref()
                    .filter(|v| !v.trim().is_empty())
            })
    }

    pub fn new(id: TaskId, url: &str, filename: String, target_dir: PathBuf) -> Self {
        Self::new_with_origin(id, url, filename, target_dir, TaskOrigin::Gui)
    }

    pub fn new_with_origin(
        id: TaskId,
        url: &str,
        filename: String,
        target_dir: PathBuf,
        origin: TaskOrigin,
    ) -> Self {
        Self {
            id,
            original_url: url.into(),
            effective_url: None,
            filename,
            target_dir,
            recheck: false,
            confirmation: false,
            generation: 0,
            retained: 0,
            explicit_mode: true,
            traffic: TrafficTotals::default(),
            requested_segments: 4,
            mode: DownloadMode::Legacy,
            actual_segments: 1,
            total_size: None,
            etag: None,
            last_modified: None,
            range_support: RangeSupport::Unknown,
            proxy: ProxySettings::default(),
            status: TaskStatus::Queued,
            request_context: StoredRequestContext::default(),
            authorization: SourceAuthorization::Public,
            reauthorization_requested: false,
            origin,
            external_request_id: None,
            overwrite_approval: None,
            pending_target_fingerprint: None,
            segments: Vec::new(),
            active_millis: 0,
            created_unix_ms: 0,
            completed_unix_ms: None,
            last_error: None,
        }
    }

    pub fn recover_after_load(&mut self) {
        self.proxy.password = None;
        self.status = if self.proxy.enabled && self.proxy.requires_password {
            TaskStatus::NeedsProxyPassword
        } else if self.status == TaskStatus::Completed {
            TaskStatus::Completed
        } else if self.status == TaskStatus::Cancelled {
            TaskStatus::Cancelled
        } else if self.status == TaskStatus::AwaitingFileDecision {
            TaskStatus::AwaitingFileDecision
        } else if self.status == TaskStatus::NeedsFirefoxAuthorization {
            TaskStatus::NeedsFirefoxAuthorization
        } else {
            TaskStatus::Paused
        };
    }

    pub fn sanitize_persisted_filename(&mut self) {
        let safe = crate::filename::sanitize_filename(&self.filename, self.id);
        if safe != self.filename {
            self.filename = safe;
            self.overwrite_approval = None;
            self.pending_target_fingerprint = None;
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GlobalSettings {
    pub last_download_dir: PathBuf,
    pub max_curl_processes: u8,
    pub next_task_id: TaskId,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PersistedState {
    pub schema_version: u32,
    pub settings: GlobalSettings,
    pub tasks: Vec<DownloadTask>,
}

#[derive(Clone, Debug)]
pub struct ProxySnapshot {
    pub enabled: bool,
    pub protocol: ProxyProtocol,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub requires_password: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CurlSource {
    #[default]
    NotStarted,
    Local,
    Embedded,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TrafficTotals {
    pub requests: u64,
    pub received: u64,
    pub duplicate: u64,
    #[serde(default)]
    pub retained_ranges: Vec<(u64, u64)>,
}
impl TrafficTotals {
    pub(crate) fn record(&mut self, s: &SegmentState, len: u64) {
        let delta = len.saturating_sub(s.downloaded);
        if delta == 0 {
            return;
        }
        self.received = self.received.saturating_add(delta);
        let left = s.start.saturating_add(s.downloaded);
        let right = s.start.saturating_add(len);
        for &(start, end) in &self.retained_ranges {
            self.duplicate = self
                .duplicate
                .saturating_add(right.min(end).saturating_sub(left.max(start)));
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct DownloadAnalysis {
    pub policy: String,
    pub requests: u64,
    pub received: u64,
    pub duplicate: u64,
    pub proxy_status: Option<u16>,
    pub source_status: Option<u16>,
    pub curl_code: Option<i32>,
    pub retries: usize,
    pub wait_seconds: u64,
    pub stalled: bool,
    pub confirm_restart: bool,
    pub retained: u64,
    pub recommended: usize,
    pub verified: usize,
    pub single_bps: Option<f64>,
    pub peak_bps: f64,
    pub limited: bool,
    pub reason: String,
}

#[derive(Clone, Debug)]
pub struct TaskSnapshot {
    pub analysis: DownloadAnalysis,
    pub id: TaskId,
    pub original_url: String,
    pub effective_url: Option<String>,
    pub filename: String,
    pub target_dir: PathBuf,
    pub status: TaskStatus,
    pub authorization: SourceAuthorization,
    pub reauthorization_requested: bool,
    pub origin: TaskOrigin,
    pub requested_segments: u16,
    pub mode: DownloadMode,
    pub actual_segments: u32,
    pub segments: Vec<SegmentSnapshot>,
    pub downloaded: u64,
    pub total_size: Option<u64>,
    pub range_support: RangeSupport,
    pub current_bps: f64,
    pub average_bps: f64,
    pub eta_seconds: Option<u64>,
    pub active_millis: u64,
    pub created_unix_ms: u64,
    pub completed_unix_ms: Option<u64>,
    pub proxy: ProxySnapshot,
    pub error: Option<TaskError>,
    pub curl_source: CurlSource,
}

pub struct NewTask {
    pub url: String,
    pub target_dir: PathBuf,
}

pub struct ConfiguredTask {
    pub inherit_site: bool,
    pub mode: DownloadMode,
    pub url: String,
    pub filename: String,
    pub target_dir: PathBuf,
    pub requested_segments: u16,
    pub proxy: ProxySettings,
    pub request_id: Option<String>,
    pub request_context: Option<PreparedRequestContext>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConfiguredTaskAcceptance {
    pub task_id: TaskId,
    pub awaiting_file_decision: bool,
}

pub enum EngineCommand {
    SetSiteRule {
        host: String,
        rule: Option<SiteRule>,
        response: Sender<Result<(), String>>,
    },
    GetSites {
        response: Sender<(SiteRules, Vec<String>)>,
    },
    LookupSite {
        host: String,
        destination: Option<String>,
        response: Sender<Option<SiteRule>>,
    },
    Add(NewTask),
    AddBatch(Vec<NewTask>),
    AddConfigured {
        task: ConfiguredTask,
        response: Sender<Result<TaskId, String>>,
    },
    AddConfiguredWithOrigin {
        task: ConfiguredTask,
        origin: TaskOrigin,
        response: Sender<Result<ConfiguredTaskAcceptance, String>>,
    },
    RefreshFirefoxAuthorization {
        id: TaskId,
        request_context: PreparedRequestContext,
        response: Sender<Result<(), String>>,
    },
    ResolveFileConflict {
        id: TaskId,
        decision: FileDecision,
        response: Sender<Result<(), String>>,
    },
    Start(TaskId),
    ConfirmRestart(TaskId),
    Pause(TaskId),
    Cancel(TaskId),
    CancelWithResponse {
        id: TaskId,
        response: Sender<Result<(), String>>,
    },
    Remove(TaskId),
    ClearHistory,
    StartAll,
    PauseAll,
    SetConcurrency {
        id: TaskId,
        mode: DownloadMode,
        limit: u16,
    },
    UpdateDraft {
        id: TaskId,
        url: String,
        filename: String,
        target_dir: PathBuf,
        requested_segments: u16,
        proxy: ProxySettings,
    },
    UpdateProxy {
        ids: Vec<TaskId>,
        proxy: ProxySettings,
    },
    SetProxyPassword {
        id: TaskId,
        password: Zeroizing<String>,
    },
    SetLastDownloadDir(PathBuf),
    ClearSpeedHistory,
    SetMaxProcesses(u8),
    Shutdown,
}

pub enum EngineEvent {
    Snapshot(Vec<TaskSnapshot>),
    BatchProxyApplied { applied: usize, skipped: usize },
    Fatal(String),
    ShutdownComplete,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_proxy_and_redacts_password() {
        let mut proxy = ProxySettings::default();
        proxy.enabled = true;
        proxy.host = "127.0.0.1".into();
        proxy.port = 8080;
        proxy.username = "alice".into();
        proxy.set_password("secret".into()).unwrap();
        assert!(proxy.validate().is_ok());
        assert!(!format!("{proxy:?}").contains("secret"));
    }

    #[test]
    fn rejects_proxy_config_injection() {
        let proxy = ProxySettings {
            enabled: true,
            host: "proxy.local\noutput=stolen".into(),
            port: 8080,
            ..ProxySettings::default()
        };
        assert_eq!(proxy.validate().unwrap_err(), "Proxy 主機含有不允許字元");
    }

    #[test]
    fn restored_authenticated_task_requires_password() {
        let mut task = DownloadTask::new(
            7,
            "https://example.test/a.bin",
            "a.bin".into(),
            "C:\\Downloads".into(),
        );
        task.proxy.enabled = true;
        task.proxy.requires_password = true;
        task.recover_after_load();
        assert_eq!(task.status, TaskStatus::NeedsProxyPassword);
    }

    #[test]
    fn legacy_segment_defaults_history_fields() {
        let segment: SegmentState = serde_json::from_value(serde_json::json!({
            "index": 0,
            "start": 0,
            "end": 99,
            "downloaded": 100
        }))
        .unwrap();

        assert_eq!(segment.started_unix_ms, None);
        assert_eq!(segment.completed_unix_ms, None);
        assert_eq!(segment.active_millis, 0);
    }

    #[test]
    fn legacy_task_defaults_to_gui_without_file_decision() {
        let mut value = serde_json::to_value(DownloadTask::new(
            1,
            "https://example.test/file.bin",
            "file.bin".into(),
            "C:\\Downloads".into(),
        ))
        .unwrap();
        value.as_object_mut().unwrap().remove("origin");
        value.as_object_mut().unwrap().remove("overwrite_approval");
        value
            .as_object_mut()
            .unwrap()
            .remove("pending_target_fingerprint");
        let task: DownloadTask = serde_json::from_value(value).unwrap();
        assert_eq!(task.origin, TaskOrigin::Gui);
        assert_eq!(task.overwrite_approval, None);
        assert_eq!(task.pending_target_fingerprint, None);
    }

    #[test]
    fn waiting_file_decision_survives_state_recovery() {
        let mut task = DownloadTask::new(
            1,
            "https://example.test/file.bin",
            "file.bin".into(),
            "C:\\Downloads".into(),
        );
        task.status = TaskStatus::AwaitingFileDecision;
        task.recover_after_load();
        assert_eq!(task.status, TaskStatus::AwaitingFileDecision);
    }

    #[test]
    fn segment_history_round_trips() {
        let original = SegmentState {
            index: 2,
            start: 200,
            end: 299,
            downloaded: 100,
            started_unix_ms: Some(1_000),
            completed_unix_ms: Some(1_750),
            active_millis: 650,
        };
        let restored: SegmentState =
            serde_json::from_value(serde_json::to_value(&original).unwrap()).unwrap();
        assert_eq!(restored, original);
    }
}
