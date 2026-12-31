mod adaptive;
mod history;
mod layout;
mod recovery;
mod sites;
mod tail;
use crate::{
    curl::{self, CurlCommandSpec, CurlOutcome, CurlRuntime},
    filename,
    model::*,
    request_context::{self, RequestContext, SourceAuthorization},
    storage,
};
use adaptive::Control;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

pub struct EngineHandle {
    pub commands: Sender<EngineCommand>,
    pub events: Receiver<EngineEvent>,
    metrics: Arc<EngineMetrics>,
}

impl EngineHandle {
    pub fn max_observed_processes(&self) -> usize {
        self.metrics.max.load(Ordering::Acquire)
    }

    pub fn last_command_line(&self) -> String {
        self.metrics
            .last_command
            .lock()
            .map(|line| line.clone())
            .unwrap_or_default()
    }

    pub fn into_channels(self) -> (Sender<EngineCommand>, Receiver<EngineEvent>) {
        (self.commands, self.events)
    }
}

#[derive(Default)]
struct EngineMetrics {
    active: AtomicUsize,
    max: AtomicUsize,
    last_command: Mutex<String>,
}

impl EngineMetrics {
    fn started(&self) {
        let active = self.active.fetch_add(1, Ordering::AcqRel) + 1;
        let mut previous = self.max.load(Ordering::Acquire);
        while active > previous {
            match self
                .max
                .compare_exchange(previous, active, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(current) => previous = current,
            }
        }
    }

    fn finished(&self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn spawn_engine(state_path: PathBuf, state: PersistedState) -> Result<EngineHandle, String> {
    let (command_tx, command_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    let metrics = Arc::new(EngineMetrics::default());
    let thread_metrics = Arc::clone(&metrics);
    thread::Builder::new()
        .name("download-engine".into())
        .spawn(move || Engine::new(state_path, state, event_tx, thread_metrics).run(command_rx))
        .map_err(|error| error.to_string())?;
    Ok(EngineHandle {
        commands: command_tx,
        events: event_rx,
        metrics,
    })
}

pub fn split_ranges(total: u64, requested: u32) -> Vec<(u64, u64)> {
    if total == 0 {
        return Vec::new();
    }
    let count = u64::from(requested.max(1)).min(total);
    let base = total / count;
    let extra = total % count;
    let mut start = 0;
    (0..count)
        .map(|index| {
            let length = base + u64::from(index < extra);
            let range = (start, start + length - 1);
            start += length;
            range
        })
        .collect()
}

fn initial_ranges(
    total: u64,
    support: RangeSupport,
    mode: DownloadMode,
    requested: u16,
) -> Vec<(u64, u64)> {
    if total == 0
        || support != RangeSupport::Supported
        || mode.single(requested)
        || matches!(mode, DownloadMode::Smart | DownloadMode::Capped)
    {
        return vec![(0, total.saturating_sub(1))];
    }
    split_ranges(total, requested.into())
}

pub fn resume_offset(start: u64, end: u64, existing: u64) -> io::Result<Option<(u64, u64)>> {
    let length = end
        .checked_sub(start)
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "分段範圍無效"))?;
    if existing > length {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "分段部分檔超出範圍",
        ));
    }
    if existing == length {
        return Ok(None);
    }
    let adjusted = start
        .checked_add(existing)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "分段續傳偏移無效"))?;
    Ok(Some((adjusted, end)))
}

#[derive(Default)]
pub struct ProgressMeter {
    samples: VecDeque<(u64, u64)>,
    first_ms: Option<u64>,
    paused_at: Option<u64>,
    active_ms: u64,
    last_wall_ms: Option<u64>,
    latest_bytes: u64,
}

impl ProgressMeter {
    pub fn sample(&mut self, now_ms: u64, bytes: u64) {
        if let Some(previous) = self.last_wall_ms {
            if self.paused_at.is_none() {
                self.active_ms = self
                    .active_ms
                    .saturating_add(now_ms.saturating_sub(previous));
            }
        }
        self.last_wall_ms = Some(now_ms);
        self.first_ms.get_or_insert(self.active_ms);
        self.latest_bytes = bytes;
        self.samples.push_back((self.active_ms, bytes));
        while self
            .samples
            .front()
            .is_some_and(|(timestamp, _)| self.active_ms.saturating_sub(*timestamp) > 2_000)
        {
            self.samples.pop_front();
        }
    }

    pub fn pause(&mut self, now_ms: u64) {
        if self.paused_at.is_none() {
            self.paused_at = Some(now_ms);
        }
    }

    pub fn resume(&mut self, now_ms: u64) {
        if self.paused_at.take().is_some() {
            self.last_wall_ms = Some(now_ms);
        }
    }

    pub fn current_bps(&self) -> f64 {
        match (self.samples.front(), self.samples.back()) {
            (Some((first_time, first_bytes)), Some((last_time, last_bytes)))
                if last_time > first_time =>
            {
                last_bytes.saturating_sub(*first_bytes) as f64 * 1000.0
                    / (last_time - first_time) as f64
            }
            _ => 0.0,
        }
    }

    pub fn average_bps(&self) -> f64 {
        let Some(first) = self.first_ms else {
            return 0.0;
        };
        let active = self.active_ms.saturating_sub(first);
        if active == 0 {
            0.0
        } else {
            self.latest_bytes as f64 * 1000.0 / active as f64
        }
    }

    pub fn eta_seconds(&self, total: Option<u64>) -> Option<u64> {
        let speed = self.current_bps();
        let remaining = total?.saturating_sub(self.latest_bytes);
        (speed >= 1.0).then(|| (remaining as f64 / speed).ceil() as u64)
    }
}

pub fn validate_segment(path: &Path, start: u64, end: u64) -> io::Result<()> {
    let expected = end
        .checked_sub(start)
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "分段範圍無效"))?;
    let actual = fs::metadata(path)?.len();
    if actual == expected {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("分段大小錯誤：預期 {expected}，實際 {actual}"),
        ))
    }
}

pub fn merge_segments(parts: &[PathBuf], output: &Path, expected: u64) -> io::Result<()> {
    merge_segments_cancellable(parts, output, expected, None)
}

fn merge_segments_cancellable(
    parts: &[PathBuf],
    output: &Path,
    expected: u64,
    cancelled: Option<&Mutex<FinalizationControl>>,
) -> io::Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)?;
    let result = (|| {
        let mut writer = BufWriter::new(file);
        let mut buffer = vec![0; 1024 * 1024];
        for part in parts {
            let mut reader = BufReader::new(File::open(part)?);
            loop {
                if cancelled.is_some_and(|cancel| {
                    cancel
                        .lock()
                        .map(|control| control.cancelled)
                        .unwrap_or(true)
                }) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "整合已取消"));
                }
                let count = reader.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                writer.write_all(&buffer[..count])?;
            }
        }
        writer.flush()?;
        writer.get_ref().sync_all()?;
        if fs::metadata(output)?.len() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "整合後檔案大小錯誤",
            ));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(output);
    }
    result
}

pub fn finalize_file(merged: &Path, target: &Path) -> io::Result<()> {
    if target.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "目標檔案已存在",
        ));
    }
    fs::rename(merged, target)
}

/// Commit a fully validated temporary file to its destination.  The platform
/// replacement primitive keeps the old file in place until the replacement is
/// committed atomically; a crash cannot leave the destination missing.
pub fn replace_file(merged: &Path, target: &Path) -> io::Result<()> {
    if !target.exists() {
        match fs::rename(merged, target) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            Err(_) => {}
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };

        let target_w: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
        let merged_w: Vec<u16> = merged.as_os_str().encode_wide().chain(Some(0)).collect();
        let replaced = unsafe {
            MoveFileExW(
                merged_w.as_ptr(),
                target_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if replaced == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        fs::rename(merged, target)
    }
}

fn replace_file_if_unchanged_guarded(
    target: &Path,
    expected: &Option<TargetFingerprint>,
    mut allow_commit: impl FnMut() -> io::Result<bool>,
) -> io::Result<bool> {
    let current = storage::target_fingerprint_with_digest(target)?;
    if !fingerprints_match(expected.as_ref(), current.as_ref()) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "目標檔案在整合期間已變更，拒絕覆蓋",
        ));
    }
    allow_commit()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JobKind {
    HeadProbe,
    RangeProbe,
    Single,
    Segment,
}

struct ActiveJob {
    task_id: TaskId,
    segment: Option<u32>,
    response_range: Option<(u64, u64)>,
    initial_payload_bytes: u64,
    kind: JobKind,
    batch: Vec<u32>,
    tail: Option<u32>,
    split: bool,
    progress: HashMap<u32, (u64, Instant)>,
    timeout: bool,
    child: Child,
    header_path: PathBuf,
    metadata_path: Option<PathBuf>,
    stop: bool,
    started_at: Instant,
    started_unix_ms: u64,
}

enum FinalizationOutcome {
    Completed,
    AwaitingDecision(Option<TargetFingerprint>),
    Cancelled,
    Failed(io::Error),
}

struct FinalizationComplete {
    task_id: TaskId,
    outcome: FinalizationOutcome,
}

struct FinalizationRequest {
    work: PathBuf,
    target: PathBuf,
    segmented: bool,
    parts: Vec<PathBuf>,
    expected_size: Option<u64>,
    approved_target: Option<TargetFingerprint>,
    overwrite_approved: bool,
    cancelled: Arc<Mutex<FinalizationControl>>,
}

#[derive(Default)]
struct FinalizationControl {
    cancelled: bool,
    committed: bool,
}

struct Engine {
    small_since: Option<Instant>,
    rules: SiteRules,
    history: history::History,
    state_path: PathBuf,
    settings: GlobalSettings,
    tasks: Vec<DownloadTask>,
    runtime_contexts: HashMap<TaskId, RequestContext>,
    active: HashMap<u64, ActiveJob>,
    next_job_id: u64,
    queue: VecDeque<TaskId>,
    range_probe: HashSet<TaskId>,
    pending_start: HashSet<TaskId>,
    pending_work_cleanup: HashMap<TaskId, Vec<DownloadTask>>,
    pending_task_removal: HashSet<TaskId>,
    finalizations: HashMap<TaskId, Arc<Mutex<FinalizationControl>>>,
    finalization_events: Receiver<FinalizationComplete>,
    finalization_sender: Sender<FinalizationComplete>,
    meters: HashMap<TaskId, ProgressMeter>,
    controls: HashMap<TaskId, Control>,
    windows: HashMap<String, sites::Window>,
    deadlines: HashMap<String, u64>,
    cooldowns: HashMap<String, (Instant, Duration)>,
    runtime: Option<CurlRuntime>,
    curl_source: CurlSource,
    events: Sender<EngineEvent>,
    metrics: Arc<EngineMetrics>,
    shutting_down: bool,
    persist_error_reported: AtomicBool,
}

impl Engine {
    fn new(
        state_path: PathBuf,
        mut state: PersistedState,
        events: Sender<EngineEvent>,
        metrics: Arc<EngineMetrics>,
    ) -> Self {
        let (finalization_sender, finalization_events) = mpsc::channel();
        let mut runtime_contexts = HashMap::new();
        let mut state_dirty = false;
        for task in &mut state.tasks {
            task.sanitize_persisted_filename();
            if !matches!(task.status, TaskStatus::Completed | TaskStatus::Cancelled) {
                task.recover_after_load();
                if let Err(error) = reconcile_task(task) {
                    task.last_error = Some(error);
                    task.status = TaskStatus::Failed;
                }
                if task.request_context.public.is_some() || task.request_context.encrypted.is_some()
                {
                    match request_context::restore(&task.request_context) {
                        Ok(Some(context)) => {
                            let final_url = context.final_url().to_owned();
                            runtime_contexts.insert(task.id, context);
                            task.original_url = final_url;
                            task.effective_url = None;
                            state_dirty = true;
                            if task.request_context.encrypted.is_some()
                                && task.authorization == SourceAuthorization::Public
                            {
                                task.authorization = SourceAuthorization::Encrypted;
                                state_dirty = true;
                            }
                        }
                        Ok(None) => {}
                        Err(_) => {
                            task.status = TaskStatus::NeedsFirefoxAuthorization;
                            task.authorization = SourceAuthorization::DecryptionFailed;
                            task.reauthorization_requested = false;
                            task.last_error = Some(task_error(
                                ErrorKind::Http,
                                "授權資料無法解密",
                                "Windows 使用者資料保護無法解密 Firefox 授權資料",
                                "在 Firefox 重新授權",
                            ));
                            state_dirty = true;
                        }
                    }
                }
            }
        }
        for task in &mut state.tasks {
            if !matches!(task.status, TaskStatus::Completed | TaskStatus::Cancelled) {
                continue;
            }
            let _ = storage::cleanup_task_work_dir(task);
            let has_context =
                task.request_context.public.is_some() || task.request_context.encrypted.is_some();
            let protected = task.request_context.was_protected
                || task.request_context.encrypted.is_some()
                || matches!(
                    task.authorization,
                    SourceAuthorization::Encrypted
                        | SourceAuthorization::NeedsFirefox
                        | SourceAuthorization::DecryptionFailed
                        | SourceAuthorization::ProtectedCleared
                );
            if has_context {
                request_context::clear_secret_material(&mut task.request_context);
                state_dirty = true;
            }
            if protected {
                let redacted_original = request_context::redacted_task_url(&task.original_url);
                let redacted_effective = task
                    .effective_url
                    .as_deref()
                    .map(request_context::redacted_task_url);
                if task.original_url != redacted_original
                    || task.effective_url != redacted_effective
                    || !task.request_context.was_protected
                    || task.authorization != SourceAuthorization::ProtectedCleared
                {
                    state_dirty = true;
                }
                task.original_url = redacted_original;
                task.effective_url = redacted_effective;
                task.request_context.was_protected = true;
                task.authorization = SourceAuthorization::ProtectedCleared;
            }
        }
        if state_dirty {
            let _ = storage::save_state(&state_path, &state);
        }
        let deadlines = sites::deadlines(&state_path);
        let now = current_unix_ms();
        let cooldowns = deadlines
            .iter()
            .filter(|(_, at)| **at > now)
            .map(|(key, at)| {
                (
                    key.clone(),
                    (Instant::now(), Duration::from_millis(*at - now)),
                )
            })
            .collect();
        Self {
            deadlines,
            small_since: None,
            rules: sites::load_rules(&state_path),
            history: history::History::load(&state_path),
            state_path,
            settings: state.settings,
            tasks: state.tasks,
            runtime_contexts,
            active: HashMap::new(),
            next_job_id: 1,
            queue: VecDeque::new(),
            range_probe: HashSet::new(),
            pending_start: HashSet::new(),
            pending_work_cleanup: HashMap::new(),
            pending_task_removal: HashSet::new(),
            finalizations: HashMap::new(),
            finalization_events,
            finalization_sender,
            meters: HashMap::new(),
            controls: HashMap::new(),
            windows: HashMap::new(),
            cooldowns,
            runtime: None,
            curl_source: CurlSource::NotStarted,
            events,
            metrics,
            shutting_down: false,
            persist_error_reported: AtomicBool::new(false),
        }
    }

    fn run(mut self, commands: Receiver<EngineCommand>) {
        let mut last_tick = Instant::now();
        self.publish_snapshot();
        loop {
            while let Ok(command) = commands.try_recv() {
                self.handle_command(command);
            }
            self.poll_jobs();
            self.poll_finalizations();
            self.cleanup_stopped_task_work_dirs();
            self.remove_stopped_tasks();
            self.resume_pending_starts();
            if self.shutting_down {
                if self.active.is_empty() && self.finalizations.is_empty() {
                    self.refresh_progress();
                    for task in &mut self.tasks {
                        if !matches!(
                            task.status,
                            TaskStatus::Completed
                                | TaskStatus::Cancelled
                                | TaskStatus::AwaitingFileDecision
                        ) {
                            task.status = if task.proxy.enabled && task.proxy.requires_password {
                                TaskStatus::NeedsProxyPassword
                            } else {
                                TaskStatus::Paused
                            };
                        }
                    }
                    self.clear_passwords();
                    let _ = self.persist();
                    let _ = self.events.send(EngineEvent::ShutdownComplete);
                    return;
                }
                thread::sleep(Duration::from_millis(25));
                continue;
            }
            self.schedule_round_robin();
            if last_tick.elapsed() >= Duration::from_millis(500) {
                self.refresh_progress();
                self.check_stalls();
                self.check_live();
                self.sample_parallel();
                self.check_tail();
                self.retry_terminal_work_dir_cleanup();
                self.publish_snapshot();
                last_tick = Instant::now();
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn handle_command(&mut self, command: EngineCommand) {
        match command {
            EngineCommand::Add(new_task) => self.add_task(new_task),
            EngineCommand::AddBatch(tasks) => {
                for task in tasks {
                    self.add_task(task);
                }
            }
            EngineCommand::AddConfigured { task, response } => {
                match self.add_configured_task(task, TaskOrigin::Gui) {
                    Ok(acceptance) => {
                        let task_id = acceptance.task_id;
                        let should_start = !acceptance.awaiting_file_decision;
                        let _ = response.send(Ok(task_id));
                        if should_start {
                            self.request_start(task_id);
                        }
                    }
                    Err(error) => {
                        let _ = response.send(Err(error));
                    }
                }
            }
            EngineCommand::AddConfiguredWithOrigin {
                task,
                origin,
                response,
            } => match self.add_configured_task(task, origin) {
                Ok(acceptance) => {
                    let should_start = !acceptance.awaiting_file_decision;
                    let _ = response.send(Ok(acceptance));
                    if should_start {
                        self.request_start(acceptance.task_id);
                    }
                }
                Err(error) => {
                    let _ = response.send(Err(error));
                }
            },
            EngineCommand::RefreshFirefoxAuthorization {
                id,
                request_context,
                response,
            } => {
                let result = self.refresh_firefox_authorization(id, request_context);
                let ok = result.is_ok();
                let _ = response.send(result);
                if ok {
                    self.request_start(id);
                }
            }
            EngineCommand::ResolveFileConflict {
                id,
                decision,
                response,
            } => {
                let result = self.resolve_file_conflict(id, decision);
                let _ = response.send(result);
            }
            EngineCommand::Start(id) => self.request_start(id),
            EngineCommand::Pause(id) => self.pause_task(id),
            EngineCommand::Cancel(id) => {
                let _ = self.cancel_task(id);
            }
            EngineCommand::CancelWithResponse { id, response } => {
                let result = self.cancel_task(id);
                let _ = response.send(result);
            }
            EngineCommand::Remove(id) => self.remove_task(id),
            EngineCommand::SetSiteRule {
                host,
                rule,
                response,
            } => {
                let _ = response.send(self.set_rule(&host, rule));
            }
            EngineCommand::GetSites { response } => {
                let _ = response.send((self.rules.clone(), self.history_rows()));
            }
            EngineCommand::LookupSite {
                host,
                destination,
                response,
            } => {
                let lookup =
                    |name: &str| sites::host_key(name).and_then(|k| self.rules.get(&k).copied());
                let _ = response.send(sites::combine(
                    lookup(&host),
                    destination.as_deref().and_then(lookup),
                ));
            }
            EngineCommand::ClearHistory => self.clear_history(),
            EngineCommand::StartAll => {
                for id in self
                    .tasks
                    .iter()
                    .filter(|task| {
                        matches!(
                            task.status,
                            TaskStatus::Queued | TaskStatus::Paused | TaskStatus::Failed
                        )
                    })
                    .map(|task| task.id)
                    .collect::<Vec<_>>()
                {
                    self.request_start(id);
                }
            }
            EngineCommand::PauseAll => {
                for id in self
                    .tasks
                    .iter()
                    .filter(|task| {
                        matches!(task.status, TaskStatus::Probing | TaskStatus::Downloading)
                    })
                    .map(|task| task.id)
                    .collect::<Vec<_>>()
                {
                    self.pause_task(id);
                }
            }
            EngineCommand::ConfirmRestart(id) => self.confirm_restart(id),
            EngineCommand::SetConcurrency { id, mode, limit } => {
                if limit == 0 {
                    return;
                }
                if let Some(task) = self.task_mut(id) {
                    if matches!(
                        task.status,
                        TaskStatus::Completed | TaskStatus::Cancelled | TaskStatus::Finalizing
                    ) {
                        return;
                    }
                    task.mode = mode;
                    task.explicit_mode = true;
                    task.requested_segments = limit;
                    if task.status == TaskStatus::Downloading
                        && task.actual_segments > 1
                        && mode.single(limit)
                    {
                        task.status = TaskStatus::Queued;
                        self.stop_task_jobs(id);
                        self.pending_start.insert(id);
                        let _ = self.persist();
                        self.publish_snapshot();
                        return;
                    }
                    if task.status == TaskStatus::Downloading {
                        self.queue_work(id);
                    }
                    let _ = self.persist();
                    self.publish_snapshot();
                }
            }
            EngineCommand::UpdateDraft {
                id,
                url,
                filename,
                target_dir,
                requested_segments,
                proxy,
            } => self.update_draft(id, url, filename, target_dir, requested_segments, proxy),
            EngineCommand::UpdateProxy { ids, proxy } => self.update_proxy(ids, proxy),
            EngineCommand::SetProxyPassword { id, password } => {
                if let Some(task) = self.task_mut(id) {
                    if task.proxy.set_password_secret(password).is_ok() {
                        task.status = TaskStatus::Queued;
                        let _ = self.persist();
                        self.request_start(id);
                    }
                }
            }
            EngineCommand::SetLastDownloadDir(path) => {
                if path.is_dir() {
                    self.settings.last_download_dir = path;
                    let _ = self.persist();
                }
            }
            EngineCommand::ClearSpeedHistory => {
                if self.history.clear().is_err() {
                    let _ = self
                        .events
                        .send(EngineEvent::Fatal("無法清除測速歷史".into()));
                }
                for c in self.controls.values_mut() {
                    c.history_key = None;
                }
            }
            EngineCommand::SetMaxProcesses(value) => {
                self.settings.max_curl_processes = value.clamp(1, 16);
                let _ = self.persist();
            }
            EngineCommand::Shutdown => {
                self.refresh_progress();
                let _ = self.persist();
                self.shutting_down = true;
                self.queue.clear();
                self.pending_start.clear();
                self.stop_all();
            }
        }
    }

    fn add_task(&mut self, new_task: NewTask) {
        let Ok(url) = url::Url::parse(&new_task.url) else {
            let _ = self.events.send(EngineEvent::Fatal("網址格式無效".into()));
            return;
        };
        if !matches!(url.scheme(), "http" | "https") {
            let _ = self
                .events
                .send(EngineEvent::Fatal("只支援 HTTP 或 HTTPS 網址".into()));
            return;
        }
        let id = self.settings.next_task_id;
        self.settings.next_task_id = self.settings.next_task_id.saturating_add(1);
        let filename = filename::suggest_filename(None, &url, id);
        let mut task = DownloadTask::new_with_origin(
            id,
            &new_task.url,
            filename,
            new_task.target_dir,
            TaskOrigin::Gui,
        );
        task.mode = DownloadMode::Smart;
        task.explicit_mode = false;
        sites::inherit(&self.rules, &mut task, None);
        task.created_unix_ms = current_unix_ms();
        self.tasks.push(task);
        let _ = self.persist();
        self.publish_snapshot();
    }

    fn add_configured_task(
        &mut self,
        new_task: ConfiguredTask,
        origin: TaskOrigin,
    ) -> Result<ConfiguredTaskAcceptance, String> {
        if let Some(request_id) = new_task.request_id.as_deref()
            && let Some(existing) = self.tasks.iter().find(|task| {
                task.external_request_id.as_deref() == Some(request_id)
                    && !matches!(task.status, TaskStatus::Failed | TaskStatus::Cancelled)
            })
        {
            return Ok(ConfiguredTaskAcceptance {
                task_id: existing.id,
                awaiting_file_decision: existing.status == TaskStatus::AwaitingFileDecision,
            });
        }
        let parsed = url::Url::parse(&new_task.url).map_err(|_| "網址格式無效".to_owned())?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("只支援 HTTP 或 HTTPS 網址".into());
        }
        let target_dir = new_task.target_dir.clone();
        if !new_task.target_dir.is_dir() {
            return Err("下載目錄不存在或無法存取".into());
        }
        new_task.proxy.validate()?;

        let id = self.settings.next_task_id;
        let filename = filename::sanitize_filename(&new_task.filename, id);
        let mut task =
            DownloadTask::new_with_origin(id, &new_task.url, filename, new_task.target_dir, origin);
        let runtime_context = new_task
            .request_context
            .as_ref()
            .map(|context| context.runtime.clone());
        if let Some(context) = new_task.request_context {
            task.request_context = context.stored;
            task.authorization = context.authorization;
        }
        task.external_request_id = new_task.request_id;
        task.mode = new_task.mode;
        if new_task.requested_segments == 0
            || (task.mode == DownloadMode::Legacy && new_task.requested_segments > 8)
        {
            return Err("無效的並行下載數".into());
        }
        task.requested_segments = new_task.requested_segments;
        task.explicit_mode = !new_task.inherit_site;
        sites::inherit(&self.rules, &mut task, runtime_context.as_ref());
        task.proxy = new_task.proxy;
        task.created_unix_ms = current_unix_ms();
        let target = task.target_dir.join(&task.filename);
        if target.exists() {
            task.pending_target_fingerprint = storage::target_fingerprint(&target)
                .map_err(|error| format!("無法讀取目標檔案：{error}"))?;
            task.status = TaskStatus::AwaitingFileDecision;
        }

        self.settings.next_task_id = self.settings.next_task_id.saturating_add(1);
        let id = task.id;
        let awaiting_file_decision = task.status == TaskStatus::AwaitingFileDecision;
        self.tasks.push(task);
        if let Some(context) = runtime_context {
            self.runtime_contexts.insert(id, context);
        }
        self.settings.last_download_dir = target_dir;
        self.persist()
            .map_err(|error| format!("無法保存下載任務：{error}"))?;
        self.publish_snapshot();
        Ok(ConfiguredTaskAcceptance {
            task_id: id,
            awaiting_file_decision,
        })
    }

    fn refresh_firefox_authorization(
        &mut self,
        id: TaskId,
        prepared: crate::request_context::PreparedRequestContext,
    ) -> Result<(), String> {
        let Some(task) = self.task(id).cloned() else {
            return Err("找不到下載任務。".into());
        };
        if task.origin != TaskOrigin::Firefox
            || task.status != TaskStatus::NeedsFirefoxAuthorization
        {
            return Err("此任務目前不需要 Firefox 重新授權。".into());
        }
        let new_initial = prepared.runtime.initial_url().to_owned();
        let new_final = prepared.runtime.final_url().to_owned();
        let old_urls = [
            task.original_url.as_str(),
            task.effective_url
                .as_deref()
                .unwrap_or(task.original_url.as_str()),
        ];
        if !old_urls.iter().any(|old| {
            same_download_resource(old, &new_initial) || same_download_resource(old, &new_final)
        }) {
            return Err("來源已變更，為避免合併不同來源，請另建新任務。".into());
        }

        let crate::request_context::PreparedRequestContext {
            stored,
            runtime,
            authorization,
        } = prepared;
        self.stop_task_jobs(id);
        self.queue.retain(|queued| *queued != id);
        self.pending_start.remove(&id);
        self.range_probe.remove(&id);
        let preserve = task.total_size.is_some()
            && task.range_support == RangeSupport::Supported
            && (task
                .etag
                .as_deref()
                .is_some_and(|tag| !tag.starts_with("W/"))
                || task.last_modified.is_some())
            && !task.segments.is_empty();
        let preserve = preserve || task.segments.iter().any(|s| s.downloaded > 0);
        if !preserve && task.retained == 0 {
            self.schedule_work_cleanup(id, task.clone());
        }
        if let Some(task) = self.task_mut(id) {
            // Continue from the exact resource that supplied the newly captured
            // authorization context. Curl must not fetch the redirect origin
            // and attach these credentials to it again.
            task.recheck = preserve;
            task.original_url = new_final;
            task.effective_url = None;
            if !preserve {
                task.total_size = None;
                task.etag = None;
                task.last_modified = None;
                task.range_support = RangeSupport::Unknown;
                task.segments.clear();
                task.actual_segments = 1;
            }
            task.request_context = stored;
            task.authorization = authorization;
            task.reauthorization_requested = false;
            task.last_error = None;
            task.status = TaskStatus::Queued;
        }
        self.runtime_contexts.insert(id, runtime);
        self.persist()
            .map_err(|error| format!("重新授權後無法保存狀態：{error}"))?;
        self.publish_snapshot();
        Ok(())
    }

    fn update_draft(
        &mut self,
        id: TaskId,
        url: String,
        filename_value: String,
        target_dir: PathBuf,
        requested_segments: u16,
        proxy: ProxySettings,
    ) {
        let Ok(parsed) = url::Url::parse(&url) else {
            self.fail_task(
                id,
                task_error(ErrorKind::Input, "網址格式無效", "網址無法解析", "修改網址"),
            );
            return;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            self.fail_task(
                id,
                task_error(
                    ErrorKind::Input,
                    "只支援 HTTP 或 HTTPS 網址",
                    "不支援的網址協定",
                    "修改網址",
                ),
            );
            return;
        }
        if let Err(error) = proxy.validate() {
            self.fail_task(
                id,
                task_error(ErrorKind::Proxy, &error, &error, "修正 Proxy 設定"),
            );
            return;
        }
        let source_changed = self.task(id).is_some_and(|task| {
            task.original_url != url || proxy_configuration_changed(&task.proxy, &proxy)
        });
        let destination_changed = self
            .task(id)
            .is_some_and(|task| task.target_dir != target_dir || task.filename != filename_value);
        let requested_segments = requested_segments.max(1);
        let segment_layout_changed = self.task(id).is_some_and(|task| {
            task.mode == DownloadMode::Legacy
                && task.total_size.is_some()
                && task.requested_segments != requested_segments
                && (task.actual_segments > 1 || requested_segments > 1)
        });
        if source_changed || destination_changed || segment_layout_changed {
            self.controls.remove(&id);
            self.stop_task_jobs(id);
            if self.finalizations.contains_key(&id) && !self.cancel_pending_finalization(id) {
                return;
            }
            self.queue.retain(|queued| *queued != id);
            self.pending_start.remove(&id);
            self.range_probe.remove(&id);
            if let Some(previous) = self.task(id).cloned() {
                self.schedule_work_cleanup(id, previous);
            }
        }
        let needs_password = proxy.enabled && proxy.requires_password && proxy.password.is_none();
        if !source_changed && !destination_changed && needs_password {
            self.stop_task_jobs(id);
            self.queue.retain(|queued| *queued != id);
        }
        let safe_filename = filename::sanitize_filename(&filename_value, id);
        let Some(task) = self.task_mut(id) else {
            return;
        };
        task.original_url = url;
        task.filename = safe_filename;
        task.target_dir = target_dir;
        task.requested_segments = requested_segments;
        task.proxy = proxy;
        if source_changed || destination_changed {
            task.effective_url = None;
            task.total_size = None;
            task.etag = None;
            task.last_modified = None;
            task.range_support = RangeSupport::Unknown;
            task.segments.clear();
            task.actual_segments = 1;
            task.overwrite_approval = None;
            task.pending_target_fingerprint = None;
            if task.proxy.enabled && task.proxy.requires_password && task.proxy.password.is_none() {
                task.status = TaskStatus::NeedsProxyPassword;
            } else {
                task.status = TaskStatus::Queued;
            }
        } else if segment_layout_changed {
            task.segments.clear();
            task.actual_segments = 1;
            task.last_error = None;
            task.status = TaskStatus::Paused;
        } else if needs_password {
            task.status = TaskStatus::NeedsProxyPassword;
        }
        let _ = self.persist();
    }

    fn update_proxy(&mut self, ids: Vec<TaskId>, proxy: ProxySettings) {
        if let Err(error) = proxy.validate() {
            let _ = self
                .events
                .send(EngineEvent::Fatal(format!("Proxy 設定無效：{error}")));
            return;
        }
        let mut applied = 0;
        let mut skipped = 0;
        for id in ids {
            let Some(status) = self.task(id).map(|task| task.status) else {
                skipped += 1;
                continue;
            };
            if !matches!(
                status,
                TaskStatus::Queued
                    | TaskStatus::Paused
                    | TaskStatus::Failed
                    | TaskStatus::NeedsProxyPassword
            ) {
                skipped += 1;
                continue;
            }
            let source_changed = self
                .task(id)
                .is_some_and(|task| proxy_configuration_changed(&task.proxy, &proxy));
            if source_changed {
                self.stop_task_jobs(id);
                self.queue.retain(|queued| *queued != id);
                self.pending_start.remove(&id);
                self.range_probe.remove(&id);
            }
            let needs_password =
                proxy.enabled && proxy.requires_password && proxy.password.is_none();
            if let Some(task) = self.task_mut(id) {
                task.proxy = proxy.clone();
                task.last_error = None;
                if source_changed {
                    task.effective_url = None;
                    task.total_size = None;
                    task.etag = None;
                    task.last_modified = None;
                    task.range_support = RangeSupport::Unknown;
                    task.segments.clear();
                    task.status = if needs_password {
                        TaskStatus::NeedsProxyPassword
                    } else {
                        TaskStatus::Queued
                    };
                } else if needs_password {
                    task.status = TaskStatus::NeedsProxyPassword;
                }
            }
            if !source_changed && needs_password {
                self.stop_task_jobs(id);
                self.queue.retain(|queued| *queued != id);
            }
            applied += 1;
        }
        let _ = self.persist();
        let _ = self
            .events
            .send(EngineEvent::BatchProxyApplied { applied, skipped });
        self.publish_snapshot();
    }

    fn request_start(&mut self, id: TaskId) {
        if self.task(id).is_some_and(|t| t.confirmation) {
            return;
        }
        self.cleanup_stopped_task_work_dirs();
        if self.pending_work_cleanup.contains_key(&id) || self.finalizations.contains_key(&id) {
            self.pending_start.insert(id);
            return;
        }
        let Some(status) = self.task(id).map(|task| task.status) else {
            return;
        };
        match status {
            TaskStatus::Probing => {
                self.pending_start.insert(id);
            }
            TaskStatus::Queued | TaskStatus::Paused | TaskStatus::Failed => {
                if self.task_has_active(id) {
                    self.pending_start.insert(id);
                    return;
                }
                if !self.prepare_target_for_start(id) {
                    return;
                }
                if self
                    .task(id)
                    .is_some_and(|task| task.total_size.is_none() || task.recheck)
                {
                    self.begin_probe(id);
                } else {
                    self.start_task(id);
                }
            }
            TaskStatus::NeedsProxyPassword | TaskStatus::AwaitingFileDecision => {}
            _ => {}
        }
    }

    fn prepare_target_for_start(&mut self, id: TaskId) -> bool {
        let Some(task) = self.task(id).cloned() else {
            return false;
        };
        let target = task.target_dir.join(&task.filename);
        let fingerprint = match storage::target_fingerprint(&target) {
            Ok(fingerprint) => fingerprint,
            Err(error) => {
                self.fail_task(
                    id,
                    task_error(
                        ErrorKind::Disk,
                        "無法讀取目標檔案",
                        &error.to_string(),
                        "檢查目標檔案權限",
                    ),
                );
                return false;
            }
        };
        if fingerprint.is_none() {
            if let Some(task) = self.task_mut(id) {
                task.pending_target_fingerprint = None;
                task.overwrite_approval = None;
            }
            return true;
        }
        let approved = self.task(id).is_some_and(|task| {
            task.overwrite_approval == Some(FileDecision::Overwrite)
                && fingerprints_match_preflight(
                    task.pending_target_fingerprint.as_ref(),
                    fingerprint.as_ref(),
                )
        });
        if approved {
            return true;
        }
        if let Some(task) = self.task_mut(id) {
            task.pending_target_fingerprint = fingerprint;
            task.overwrite_approval = None;
            task.status = TaskStatus::AwaitingFileDecision;
        }
        self.stop_task_jobs(id);
        self.queue.retain(|queued| *queued != id);
        self.pending_start.remove(&id);
        let _ = self.persist();
        self.publish_snapshot();
        false
    }

    fn resolve_file_conflict(&mut self, id: TaskId, decision: FileDecision) -> Result<(), String> {
        let Some(task) = self.task(id).cloned() else {
            return Err("找不到下載任務".into());
        };
        if decision == FileDecision::Cancel && task.status == TaskStatus::Cancelled {
            self.persist().map_err(|error| error.to_string())?;
            self.publish_snapshot();
            return Ok(());
        }
        if task.status != TaskStatus::AwaitingFileDecision {
            return Err("此任務目前沒有待處理的檔案衝突".into());
        }
        match decision {
            FileDecision::Cancel => {
                self.stop_task_jobs(id);
                self.queue.retain(|queued| *queued != id);
                self.pending_start.remove(&id);
                self.range_probe.remove(&id);
                self.meters.remove(&id);
                if let Some(task) = self.task(id).cloned() {
                    self.schedule_work_cleanup(id, task);
                }
                if let Some(task) = self.task_mut(id) {
                    task.proxy.clear_password();
                    task.external_request_id = None;
                    task.overwrite_approval = None;
                    task.pending_target_fingerprint = None;
                    task.completed_unix_ms = Some(current_unix_ms());
                    task.status = TaskStatus::Cancelled;
                }
                self.clear_task_request_context(id);
                self.persist().map_err(|error| error.to_string())?;
                self.publish_snapshot();
                Ok(())
            }
            FileDecision::Overwrite => {
                let target = task.target_dir.join(&task.filename);
                let current = storage::target_fingerprint_with_digest(&target)
                    .map_err(|error| format!("無法讀取目標檔案：{error}"))?;
                if !fingerprints_match(task.pending_target_fingerprint.as_ref(), current.as_ref())
                    && current.is_some()
                {
                    if let Some(task) = self.task_mut(id) {
                        task.pending_target_fingerprint = current;
                        task.overwrite_approval = None;
                    }
                    self.persist().map_err(|error| error.to_string())?;
                    self.publish_snapshot();
                    return Err("目標檔案在提示期間已變更，請重新確認".into());
                }
                if let Some(task) = self.task_mut(id) {
                    task.overwrite_approval = current.as_ref().map(|_| FileDecision::Overwrite);
                    task.pending_target_fingerprint = current;
                    task.status = TaskStatus::Queued;
                }
                let ready = self.task_ready_to_finalize(id);
                self.persist().map_err(|error| error.to_string())?;
                if ready {
                    self.finalize_task(id);
                } else {
                    self.request_start(id);
                }
                Ok(())
            }
        }
    }

    fn begin_probe(&mut self, id: TaskId) {
        let Some(task) = self.task(id).cloned() else {
            return;
        };
        if task.proxy.enabled && task.proxy.requires_password && task.proxy.password.is_none() {
            if let Some(task) = self.task_mut(id) {
                task.status = TaskStatus::NeedsProxyPassword;
            }
            let _ = self.persist();
            self.publish_snapshot();
            return;
        }
        if let Err(error) = storage::ensure_task_work_dir(&task) {
            self.fail_task(
                id,
                task_error(
                    ErrorKind::Disk,
                    "無法建立下載工作目錄",
                    &error.to_string(),
                    "選擇其他目錄",
                ),
            );
            return;
        }
        self.stop_task_jobs(id);
        self.queue.retain(|queued| *queued != id);
        self.range_probe.insert(id);
        self.pending_start.insert(id);
        if let Some(task) = self.task_mut(id) {
            task.status = TaskStatus::Probing;
        }
        self.queue.push_back(id);
        let _ = self.persist();
    }

    fn pause_task(&mut self, id: TaskId) {
        if let Some(meter) = self.meters.get_mut(&id) {
            meter.pause(current_unix_ms());
        }
        if self.finalizations.contains_key(&id) && !self.cancel_pending_finalization(id) {
            return;
        }
        self.stop_task_jobs(id);
        self.pending_start.remove(&id);
        self.queue.retain(|queued| *queued != id);
        if let Some(task) = self.task_mut(id) {
            if !matches!(task.status, TaskStatus::Completed | TaskStatus::Cancelled) {
                task.status = TaskStatus::Paused;
            }
        }
        let _ = self.persist();
    }

    fn cancel_task(&mut self, id: TaskId) -> Result<(), String> {
        let Some(status) = self.task(id).map(|task| task.status) else {
            return Err("找不到下載任務。".to_owned());
        };
        if status == TaskStatus::Completed {
            return Err("下載已完成，不能取消。".to_owned());
        }
        if status == TaskStatus::Cancelled {
            return self
                .persist()
                .map_err(|error| format!("取消任務後無法保存狀態：{error}"));
        }
        if self.finalizations.contains_key(&id) && !self.cancel_pending_finalization(id) {
            return Err("檔案已進入提交程序，暫時不能取消。".into());
        }
        self.stop_task_jobs(id);
        self.queue.retain(|queued| *queued != id);
        self.pending_start.remove(&id);
        if let Some(task) = self.task_mut(id) {
            task.completed_unix_ms = Some(current_unix_ms());
            task.proxy.clear_password();
            task.external_request_id = None;
            task.overwrite_approval = None;
            task.pending_target_fingerprint = None;
            task.status = TaskStatus::Cancelled;
        }
        if let Some(task) = self.task(id).cloned() {
            self.schedule_work_cleanup(id, task);
        }
        self.clear_task_request_context(id);
        self.persist()
            .map_err(|error| format!("取消任務後無法保存狀態：{error}"))?;
        Ok(())
    }

    fn remove_task(&mut self, id: TaskId) {
        let _ = self.cancel_task(id);
        self.clear_task_request_context(id);
        let can_remove = !self.task_has_active(id)
            && !self.finalizations.contains_key(&id)
            && !self.pending_work_cleanup.contains_key(&id)
            && self
                .task(id)
                .is_some_and(|task| storage::cleanup_task_work_dir(task).is_ok());
        if can_remove {
            self.tasks.retain(|task| task.id != id);
        } else if self.task(id).is_some() {
            self.pending_task_removal.insert(id);
        }
        let _ = self.persist();
        self.publish_snapshot();
    }

    fn clear_history(&mut self) {
        let removed = self
            .tasks
            .iter()
            .filter(|task| matches!(task.status, TaskStatus::Completed | TaskStatus::Cancelled))
            .cloned()
            .collect::<Vec<_>>();
        for task in &removed {
            self.stop_task_jobs(task.id);
            self.cancel_pending_finalization(task.id);
            self.queue.retain(|queued| *queued != task.id);
            self.pending_start.remove(&task.id);
            self.range_probe.remove(&task.id);
            self.meters.remove(&task.id);
            self.schedule_work_cleanup(task.id, task.clone());
            self.pending_task_removal.insert(task.id);
            self.clear_task_request_context(task.id);
        }
        self.cleanup_stopped_task_work_dirs();
        self.remove_stopped_tasks();
        let _ = self.persist();
        self.publish_snapshot();
    }

    fn retry_terminal_work_dir_cleanup(&self) {
        for task in self.tasks.iter().filter(|task| {
            matches!(task.status, TaskStatus::Completed | TaskStatus::Cancelled)
                && !self.task_has_active(task.id)
                && !self.finalizations.contains_key(&task.id)
        }) {
            let _ = storage::cleanup_task_work_dir(task);
        }
    }

    fn start_task(&mut self, id: TaskId) {
        let Some(index) = self.task_index(id) else {
            return;
        };
        let task = &mut self.tasks[index];
        sites::inherit(&self.rules, task, self.runtime_contexts.get(&id));
        if task.proxy.enabled && task.proxy.requires_password && task.proxy.password.is_none() {
            task.status = TaskStatus::NeedsProxyPassword;
            return;
        }
        if task.target_dir.is_dir() == false {
            self.fail_task(
                id,
                task_error(
                    ErrorKind::Disk,
                    "下載目錄不存在",
                    "目標目錄無法存取",
                    "選擇其他目錄",
                ),
            );
            return;
        }
        let target = task.target_dir.join(&task.filename);
        let fingerprint = match storage::target_fingerprint(&target) {
            Ok(fingerprint) => fingerprint,
            Err(error) => {
                self.fail_task(
                    id,
                    task_error(
                        ErrorKind::Disk,
                        "無法讀取目標檔案",
                        &error.to_string(),
                        "檢查目標檔案權限",
                    ),
                );
                return;
            }
        };
        if fingerprint.is_some()
            && !(task.overwrite_approval == Some(FileDecision::Overwrite)
                && fingerprints_match_preflight(
                    task.pending_target_fingerprint.as_ref(),
                    fingerprint.as_ref(),
                ))
        {
            task.pending_target_fingerprint = fingerprint;
            task.overwrite_approval = None;
            task.status = TaskStatus::AwaitingFileDecision;
            let _ = self.persist();
            self.publish_snapshot();
            return;
        }
        if let Err(error) = storage::ensure_task_work_dir(task) {
            self.fail_task(
                id,
                task_error(
                    ErrorKind::Disk,
                    "無法建立下載工作目錄",
                    &error.to_string(),
                    "選擇其他目錄",
                ),
            );
            return;
        }
        if !recovery::reliable(task)
            && !task.segments.is_empty()
            && (task.actual_segments > 1 || task.segments.iter().any(|s| s.downloaded > 0))
        {
            if task.segments.iter().any(|s| s.downloaded > 0) {
                self.fail_task(
                    id,
                    task_error(
                        ErrorKind::SourceChanged,
                        "無法核對部分檔版本",
                        "來源沒有可靠版本標記，已保留進度",
                        "確認是否從頭下載",
                    ),
                );
                return;
            }
            task.segments.clear();
        }
        if task.segments.is_empty() {
            let total = task.total_size.unwrap_or(0);
            let ranges = initial_ranges(
                total,
                if recovery::reliable(task) {
                    task.range_support
                } else {
                    RangeSupport::Unsupported
                },
                task.mode,
                task.requested_segments,
            );
            task.actual_segments = ranges.len() as u32;
            task.segments = ranges
                .into_iter()
                .enumerate()
                .map(|(index, (start, end))| SegmentState {
                    index: index as u32,
                    start,
                    end,
                    downloaded: 0,
                    started_unix_ms: None,
                    completed_unix_ms: None,
                    active_millis: 0,
                })
                .collect();
        } else if let Err(err) = reconcile_task(task) {
            self.fail_task(id, err);
            return;
        }
        layout::compact(task);
        task.status = TaskStatus::Downloading;
        self.seed_history(id);
        self.meters.entry(id).or_default().resume(current_unix_ms());
        self.queue.push_back(id);
        let _ = self.persist();
    }

    fn schedule_round_robin(&mut self) {
        // A process may carry many transfers. Count each in-flight range once.
        let processes = usize::from(self.settings.max_curl_processes.max(1));
        if self.queue.is_empty() {
            return;
        }
        self.cooldowns
            .retain(|_, (start, delay)| start.elapsed() < *delay);
        let mut slots = self.transfer_budget();
        for job in self.active.values() {
            slots = slots.saturating_sub(job.batch.len().max(1));
        }
        // With only one process an uninterrupted GET cannot yield. Reserve a
        // bounded chance to probe and serve small files before committing it.
        let mut priority = None;
        if processes == 1 && self.active.is_empty() && self.queue.len() > 1 {
            let ready = |id: &TaskId| {
                self.task(*id).is_some_and(|t| {
                    !self.controls.get(id).is_some_and(Control::waiting)
                        && !self.cooldowns.contains_key(&adaptive::site_key(t))
                })
            };
            let next = self
                .queue
                .iter()
                .position(|id| {
                    ready(id)
                        && self.task(*id).is_some_and(|t| {
                            t.status == TaskStatus::Downloading
                                && t.total_size.is_some_and(|size| size < 1024 * 1024)
                        })
                })
                .or_else(|| {
                    self.queue.iter().position(|id| {
                        ready(id)
                            && self
                                .task(*id)
                                .is_some_and(|t| t.status == TaskStatus::Probing)
                    })
                });
            if let Some(i) = next
                && self.small_since.get_or_insert_with(Instant::now).elapsed()
                    < Duration::from_secs(3)
            {
                let id = self.queue.remove(i).unwrap();
                self.queue.push_front(id);
                priority = Some(id);
            }
        }
        for _ in 0..self.queue.len() {
            if self.active.len() >= processes || slots == 0 {
                break;
            }
            let Some(id) = self.queue.pop_front() else {
                break;
            };
            let Some(task) = self.task(id) else { continue };
            if !matches!(task.status, TaskStatus::Probing | TaskStatus::Downloading) {
                continue;
            }
            if self.controls.get(&id).is_some_and(Control::waiting) {
                self.queue_work(id);
                continue;
            }
            if task.status == TaskStatus::Downloading
                && task.actual_segments > 1
                && self.task_ready_to_finalize(id)
            {
                self.finalize_task(id);
                continue;
            }
            let key = adaptive::site_key(task);
            let capacity = self.allowance(task, slots);
            let unscheduled = task.actual_segments > 1
                && task.segments.iter().any(|s| {
                    s.downloaded < s.end - s.start + 1 && !self.segment_has_active(id, s.index)
                });
            let manual = self.site_limits(task).1;
            let domains = self.manual_rates(task);
            let allowed = self
                .windows
                .entry(key.clone())
                .or_default()
                .available(Instant::now(), manual);
            let allowed = domains.iter().fold(allowed, |free, (domain, n)| {
                let w = self.windows.entry(domain.clone()).or_default();
                free.min(w.manual_available(*n))
            });
            let free = capacity.min(allowed);
            self.controls.entry(id).or_default().rate_wait = allowed == 0;
            if free == 0 {
                if !self.task_has_active(id) || unscheduled && capacity > 0 {
                    self.queue_work(id);
                }
                if priority == Some(id) && capacity > 0 && allowed == 0 {
                    break;
                }
                continue;
            }
            if priority.is_none() {
                self.small_since = None;
            }
            let used = self.start_next_job(id, free);
            slots = slots.saturating_sub(used);
            if used > 0 {
                self.windows.entry(key).or_default().admit(used);
                for (domain, _) in domains {
                    self.windows.entry(domain).or_default().admit(used);
                }
                let active = self.in_flight(id);
                let c = self.controls.entry(id).or_default();
                c.dispatched = active;
                if let Some(t) = self.task_mut(id) {
                    t.traffic.requests = t.traffic.requests.saturating_add(used as u64);
                }
            }
            if used > 0 && used < capacity && self.task(id).is_some_and(|t| t.actual_segments > 1) {
                self.queue_work(id);
            }
        }
    }

    fn transfer_budget(&self) -> usize {
        // Keep a bounded share of sockets and open output/header files per worker.
        std::thread::available_parallelism().map_or(1, usize::from) * 32
    }

    fn in_flight(&self, id: TaskId) -> usize {
        self.active
            .values()
            .filter(|job| job.task_id == id)
            .map(|job| job.batch.len().max(1))
            .sum()
    }

    fn start_next_job(&mut self, id: TaskId, free: usize) -> usize {
        let Some(task) = self.task(id).cloned() else {
            return 0;
        };
        let work = storage::task_work_dir(&task);
        let (kind, segment) = if task.status == TaskStatus::Probing {
            if self.range_probe.contains(&id) {
                (JobKind::RangeProbe, None)
            } else {
                (JobKind::HeadProbe, None)
            }
        } else if task.actual_segments <= 1 {
            if task.segments.first().is_some_and(|segment| {
                segment.downloaded > 0
                    && task
                        .total_size
                        .is_some_and(|total| segment.downloaded >= total)
            }) {
                self.finalize_task(id);
                return 0;
            }
            (JobKind::Single, Some(0))
        } else {
            // Resume the first interrupted range before starting later work.
            // Only fresh ranges can share curl's direct-output batch.
            let next = task.segments.iter().find(|segment| {
                segment.downloaded < segment.end.saturating_sub(segment.start).saturating_add(1)
                    && !self.segment_has_active(task.id, segment.index)
            });
            if next.is_some_and(|segment| segment.downloaded == 0)
                && self
                    .ensure_runtime()
                    .is_ok_and(|r| r.source() == CurlSource::Embedded)
            {
                let fresh = task
                    .segments
                    .iter()
                    .filter(|seg| seg.downloaded == 0 && !self.segment_has_active(id, seg.index))
                    .take(free)
                    .collect::<Vec<_>>();
                if !fresh.is_empty() {
                    if let Err(error) = self.spawn_batch(&task, &work, &fresh) {
                        self.fail_task(
                            id,
                            task_error(
                                ErrorKind::Curl,
                                "無法啟動並行下載",
                                &error.to_string(),
                                "重試下載",
                            ),
                        );
                        return 0;
                    }
                    return fresh.len();
                }
            }
            let Some(segment) = next else {
                if self.task_ready_to_finalize(id) {
                    self.finalize_task(id);
                }
                return 0;
            };
            (JobKind::Segment, Some(segment.index))
        };
        if kind == JobKind::Single
            && !recovery::reliable(&task)
            && task.segments.iter().any(|s| s.downloaded > 0)
        {
            self.fail_task(
                id,
                task_error(
                    ErrorKind::SourceChanged,
                    "無法核對部分檔版本",
                    "來源沒有可靠版本標記，已保留進度",
                    "確認是否從頭下載",
                ),
            );
            return 0;
        }
        let result = self.spawn_job(&task, work, kind, segment);
        if let Err(error) = result {
            let diagnostic = error.to_string();
            self.fail_task(
                id,
                task_error(ErrorKind::Curl, "無法啟動 curl", &diagnostic, "重試下載"),
            );
            return 0;
        }
        1
    }

    fn spawn_batch(
        &mut self,
        task: &DownloadTask,
        work: &Path,
        segments: &[&SegmentState],
    ) -> io::Result<()> {
        let id = task.id;
        let mut spec =
            curl::parallel_segments(task, self.runtime_contexts.get(&id), work, segments)
                .map_err(io::Error::other)?;
        let job_id = self.next_job_id;
        self.next_job_id += 1;
        let results = work.join(format!("results-{job_id}.txt"));
        let child = self
            .ensure_runtime()?
            .spawn(&mut spec, Stdio::from(File::create(&results)?))?;
        let started_unix_ms = current_unix_ms();
        let batch = segments.iter().map(|s| s.index).collect::<Vec<_>>();
        if let Some(current) = self.task_mut(id) {
            for part in &mut current.segments {
                if batch.contains(&part.index) {
                    record_segment_start(part, started_unix_ms);
                }
            }
        }
        self.active.insert(
            job_id,
            ActiveJob {
                task_id: id,
                kind: JobKind::Segment,
                batch,
                tail: None,
                split: false,
                progress: HashMap::new(),
                timeout: false,
                child,
                segment: None,
                response_range: None,
                initial_payload_bytes: 0,
                header_path: results,
                metadata_path: None,
                stop: false,
                started_at: Instant::now(),
                started_unix_ms,
            },
        );
        self.metrics.started();
        let _ = self.persist();
        Ok(())
    }

    fn spawn_job(
        &mut self,
        task: &DownloadTask,
        work: PathBuf,
        kind: JobKind,
        segment: Option<u32>,
    ) -> io::Result<()> {
        let suffix = match kind {
            JobKind::HeadProbe => "head",
            JobKind::RangeProbe => "range",
            JobKind::Single => "single",
            JobKind::Segment => "segment",
        };
        let header_path = if kind == JobKind::Segment {
            work.join(format!("headers-{suffix}-{}.txt", segment.unwrap_or(0)))
        } else {
            work.join(format!("headers-{suffix}.txt"))
        };
        let mut metadata_path = None;
        let mut response_range = None;
        let mut initial_payload_bytes = 0;
        let mut spec: CurlCommandSpec;
        let request_context = self.runtime_contexts.get(&task.id);
        let stdout = match kind {
            JobKind::HeadProbe => {
                let path = work.join("probe-head.json");
                metadata_path = Some(path.clone());
                spec = curl::build_head_probe(
                    &task.proxy,
                    request_context,
                    task.effective_url.as_deref().unwrap_or(&task.original_url),
                    &header_path,
                )
                .map_err(io::Error::other)?;
                Stdio::from(File::create(path)?)
            }
            JobKind::RangeProbe => {
                let path = work.join("probe-range.json");
                metadata_path = Some(path.clone());
                spec = curl::build_range_probe(
                    &task.proxy,
                    request_context,
                    task.effective_url.as_deref().unwrap_or(&task.original_url),
                    &header_path,
                )
                .map_err(io::Error::other)?;
                Stdio::from(File::create(path)?)
            }
            JobKind::Single => {
                let output = work.join("payload.part");
                let existing = fs::metadata(&output)
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                initial_payload_bytes = existing;
                spec = curl::build_single_transfer(
                    &task.proxy,
                    request_context,
                    task.effective_url.as_deref().unwrap_or(&task.original_url),
                    &output,
                    existing,
                    task.validator(),
                    &header_path,
                )
                .map_err(io::Error::other)?;
                Stdio::null()
            }
            JobKind::Segment => {
                let segment_index = segment.ok_or_else(|| io::Error::other("缺少分段索引"))?;
                let segment_state = task
                    .segments
                    .iter()
                    .find(|state| state.index == segment_index)
                    .ok_or_else(|| io::Error::other("找不到分段"))?;
                let output = work.join(format!("segment-{segment_index}.part"));
                let existing = fs::metadata(&output)
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                response_range = Some(
                    resume_offset(segment_state.start, segment_state.end, existing)?.ok_or_else(
                        || {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "完整分段不應再啟動 Range 要求",
                            )
                        },
                    )?,
                );
                spec = curl::build_segment_transfer(
                    &task.proxy,
                    request_context,
                    task.effective_url.as_deref().unwrap_or(&task.original_url),
                    segment_state.start,
                    segment_state.end,
                    existing,
                    task.validator(),
                    &header_path,
                )
                .map_err(io::Error::other)?;
                Stdio::from(OpenOptions::new().create(true).append(true).open(output)?)
            }
        };
        let child = {
            let runtime = self.ensure_runtime()?;
            runtime.spawn(&mut spec, stdout)?
        };
        let started_at = Instant::now();
        let started_unix_ms = current_unix_ms();
        if let Some(segment_state) = self
            .task_mut(task.id)
            .and_then(|task| transfer_segment_mut(task, kind, segment))
        {
            record_segment_start(segment_state, started_unix_ms);
        }
        if let Ok(mut command_line) = self.metrics.last_command.lock() {
            *command_line = spec.arguments_text();
        }
        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        self.active.insert(
            job_id,
            ActiveJob {
                task_id: task.id,
                segment,
                response_range,
                initial_payload_bytes,
                kind,
                batch: Vec::new(),
                tail: None,
                split: false,
                progress: HashMap::new(),
                timeout: false,
                child,
                header_path,
                metadata_path,
                stop: false,
                started_at,
                started_unix_ms,
            },
        );
        let _ = self.persist();
        self.metrics.started();
        Ok(())
    }

    fn ensure_runtime(&mut self) -> io::Result<&CurlRuntime> {
        if self.runtime.is_none() {
            let runtime = CurlRuntime::extract()?;
            self.curl_source = runtime.source();
            self.runtime = Some(runtime);
        }
        Ok(self
            .runtime
            .as_ref()
            .expect("curl runtime must be initialized"))
    }

    fn poll_jobs(&mut self) {
        let job_ids = self.active.keys().copied().collect::<Vec<_>>();
        for job_id in job_ids {
            let mut exit_code = None;
            if let Some(job) = self.active.get_mut(&job_id) {
                if job.stop || job.timeout {
                    let _ = job.child.kill();
                }
                if let Ok(Some(status)) = job.child.try_wait() {
                    exit_code = Some(if job.timeout {
                        28
                    } else {
                        status.code().unwrap_or(-1)
                    });
                }
            }
            let Some(exit_code) = exit_code else { continue };
            let Some(mut job) = self.active.remove(&job_id) else {
                continue;
            };
            if !job.batch.is_empty() {
                self.metrics.finished();
                self.finish_batch(job, exit_code);
                continue;
            }
            self.record_job_elapsed(&job);
            self.metrics.finished();
            let mut stderr = String::new();
            if let Some(mut pipe) = job.child.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr);
            }
            let headers = fs::read_to_string(&job.header_path).unwrap_or_default();
            let headers = if let Some(path) = job.metadata_path.as_ref() {
                format!(
                    "{headers}\n{}",
                    fs::read_to_string(path).unwrap_or_default()
                )
            } else {
                headers
            };
            self.finish_job(
                job,
                CurlOutcome {
                    exit_code,
                    stderr,
                    headers,
                },
            );
        }
    }

    fn cleanup_stopped_task_work_dirs(&mut self) {
        let ready = self
            .pending_work_cleanup
            .keys()
            .copied()
            .filter(|id| !self.task_has_active(*id) && !self.finalizations.contains_key(id))
            .collect::<Vec<_>>();
        for id in ready {
            if let Some(tasks) = self.pending_work_cleanup.get_mut(&id) {
                tasks.retain(|task| storage::cleanup_task_work_dir(task).is_err());
                if tasks.is_empty() {
                    self.pending_work_cleanup.remove(&id);
                }
            }
        }
    }

    fn schedule_work_cleanup(&mut self, id: TaskId, task: DownloadTask) {
        let pending = self.pending_work_cleanup.entry(id).or_default();
        if !pending
            .iter()
            .any(|existing| existing.target_dir == task.target_dir)
        {
            pending.push(task);
        }
    }

    fn remove_stopped_tasks(&mut self) {
        let ready = self
            .pending_task_removal
            .iter()
            .copied()
            .filter(|id| {
                !self.task_has_active(*id)
                    && !self.finalizations.contains_key(id)
                    && !self.pending_work_cleanup.contains_key(id)
            })
            .collect::<Vec<_>>();
        let mut removed = false;
        for id in ready {
            let can_remove = self
                .task(id)
                .is_some_and(|task| storage::cleanup_task_work_dir(task).is_ok());
            if can_remove {
                self.controls.remove(&id);
                self.tasks.retain(|task| task.id != id);
                self.pending_task_removal.remove(&id);
                removed = true;
            }
        }
        if removed {
            let _ = self.persist();
            self.publish_snapshot();
        }
    }

    fn resume_pending_starts(&mut self) {
        let ready = self
            .pending_start
            .iter()
            .copied()
            .filter(|id| !self.task_has_active(*id) && !self.finalizations.contains_key(id))
            .collect::<Vec<_>>();
        for id in ready {
            if self.task(id).is_some_and(|task| {
                matches!(
                    task.status,
                    TaskStatus::Paused | TaskStatus::Queued | TaskStatus::Failed
                )
            }) {
                self.pending_start.remove(&id);
                self.request_start(id);
            }
        }
    }

    // A successful HTTPS tunnel is not a response from the download site.
    fn origin_headers(&mut self, id: TaskId, headers: String) -> String {
        let Some(task) = self.task(id) else {
            return headers;
        };
        if !task.proxy.enabled
            || !matches!(
                task.proxy.protocol,
                ProxyProtocol::Http | ProxyProtocol::Https
            )
            || !task
                .effective_url
                .as_ref()
                .unwrap_or(&task.original_url)
                .to_ascii_lowercase()
                .starts_with("https://")
        {
            return headers;
        }
        let normalized = headers.replace("\r\n", "\n");
        let mut blocks = normalized.split("\n\n");
        while let Some(block) = blocks.next() {
            let Some(status) = block
                .lines()
                .next()
                .and_then(|s| s.split_whitespace().nth(1)?.parse::<u16>().ok())
            else {
                break;
            };
            if status != 407
                && (status != 200
                    || (!block
                        .to_ascii_lowercase()
                        .contains("connection established")
                        && !blocks.clone().any(|b| b.trim_start().starts_with("HTTP/"))
                        && block
                            .lines()
                            .any(|l| l.to_ascii_lowercase().starts_with("content-"))))
            {
                break;
            }
            self.controls.entry(id).or_default().analysis.proxy_status = Some(status);
            if status == 407 {
                continue;
            }
            if status == 200 {
                return blocks.collect::<Vec<_>>().join("\n\n");
            }
            break;
        }
        headers
    }
    fn finish_job(&mut self, job: ActiveJob, mut outcome: CurlOutcome) {
        outcome.headers = self.origin_headers(job.task_id, outcome.headers);
        if job.kind == JobKind::Single
            && let Some(t) = self.task_mut(job.task_id)
            && let Ok(meta) = fs::metadata(storage::task_work_dir(t).join("payload.part"))
            && let Some(s) = t.segments.first_mut()
        {
            t.traffic.record(s, meta.len());
            s.downloaded = meta.len();
        }
        if job.kind == JobKind::Single
            && let Some(task) = self.task(job.task_id)
            && matches!(
                curl::parse_last_http_status(&outcome.headers),
                Some(200 | 206)
            )
            && !payload_matches(task, job.initial_payload_bytes, &outcome.headers)
        {
            self.rollback_payload(&job);
            if !job.stop {
                self.recheck_source(job.task_id);
            }
            return;
        }
        if job.kind == JobKind::Single
            && !matches!(
                curl::parse_last_http_status(&outcome.headers),
                Some(200 | 206)
            )
        {
            self.rollback_payload(&job);
        }
        if let (Some(index), Some((start, end)), Some(task)) =
            (job.segment, job.response_range, self.task_mut(job.task_id))
        {
            // A failed or stopped append can still leave bytes. Keep only a
            // response for exactly the resumed range and original version.
            let path = storage::task_work_dir(task).join(format!("segment-{index}.part"));
            if let Some(seg) = task.segments.iter_mut().find(|s| s.index == index) {
                let previous = start - seg.start;
                let len = fs::metadata(&path).map_or(previous, |m| m.len());
                task.traffic.record(seg, len);
                let expected = (
                    start,
                    end,
                    task.total_size.unwrap_or(0),
                    task.etag.as_deref(),
                    task.last_modified.as_deref(),
                );
                if len > previous
                    && validate_segment_response_headers(&outcome.headers, expected).is_err()
                {
                    if OpenOptions::new()
                        .write(true)
                        .open(path)
                        .and_then(|file| file.set_len(previous))
                        .is_err()
                    {
                        self.cleanup_if_empty(job.task_id);
                        if !job.stop {
                            self.fail_task(
                                job.task_id,
                                task_error(
                                    ErrorKind::Disk,
                                    "無法回復已驗證進度",
                                    "部分檔無法截短",
                                    "重新下載",
                                ),
                            );
                        }
                        return;
                    }
                    seg.downloaded = previous;
                    if !job.stop && curl::parse_last_http_status(&outcome.headers) == Some(206) {
                        self.recheck_source(job.task_id);
                        return;
                    }
                } else {
                    seg.downloaded = len;
                }
            }
        }
        if job.stop {
            if job.split
                && !self.shutting_down
                && self
                    .task(job.task_id)
                    .is_some_and(|t| t.status == TaskStatus::Downloading)
            {
                self.handoff_single(&job, &outcome.headers);
            } else if job.split
                && let Some(t) = self.task(job.task_id)
            {
                let _ = fs::remove_file(storage::task_work_dir(t).join("segment-0.part"));
            }
            return;
        }
        if self.redirected(job.task_id, &outcome.headers)
            || self.retry_transfer(job.task_id, &outcome)
        {
            return;
        }
        match job.kind {
            JobKind::HeadProbe | JobKind::RangeProbe => self.finish_probe(job, outcome),
            JobKind::Single => self.finish_single(job, outcome),
            JobKind::Segment => self.finish_segment(
                job.task_id,
                job.segment.unwrap(),
                job.response_range.map(|range| range.0),
                outcome,
            ),
        }
    }

    fn finish_probe(&mut self, job: ActiveJob, outcome: CurlOutcome) {
        let fallback = job.kind == JobKind::HeadProbe && !self.range_probe.contains(&job.task_id);
        let parsed = curl::parse_probe(
            &outcome.headers,
            self.task(job.task_id)
                .and_then(|task| task.effective_url.as_deref())
                .unwrap_or_else(|| {
                    self.task(job.task_id)
                        .map(|task| task.original_url.as_str())
                        .unwrap_or("")
                }),
        );
        let ignored_range = job.kind == JobKind::RangeProbe
            && outcome.exit_code == 63
            && parsed.as_ref().is_ok_and(|meta| meta.http_code == 200);
        let empty = job.kind == JobKind::RangeProbe
            && parsed.as_ref().is_ok_and(|meta| meta.http_code == 416)
            && outcome
                .headers
                .lines()
                .any(|line| line.trim().eq_ignore_ascii_case("Content-Range: bytes */0"));
        if (outcome.exit_code != 0 && !ignored_range && !empty) || parsed.is_err() {
            if self.mark_firefox_authorization_required(job.task_id, &outcome.headers) {
                return;
            }
            if fallback {
                self.range_probe.insert(job.task_id);
                self.queue.push_back(job.task_id);
            } else {
                let kind = self
                    .task(job.task_id)
                    .map(|task| transfer_error_kind(task, outcome.exit_code, &outcome.headers))
                    .unwrap_or(ErrorKind::Network);
                self.fail_task(
                    job.task_id,
                    task_error(
                        kind,
                        "無法取得來源資訊",
                        &outcome.stderr,
                        "檢查網址或 Proxy 後重試",
                    ),
                );
            }
            return;
        }
        let mut meta = parsed.unwrap();
        if job.kind == JobKind::RangeProbe
            && meta.http_code == 206
            && outcome.headers.lines().any(|line| {
                line.trim()
                    .eq_ignore_ascii_case("Content-Range: bytes 0-0/*")
            })
        {
            meta.total_size = None;
            meta.range_support = RangeSupport::Unsupported;
        } else if job.kind == JobKind::RangeProbe
            && meta.http_code == 206
            && !meta.total_size.is_some_and(|size| {
                size > 0
                    && validate_segment_response_headers(&outcome.headers, (0, 0, size, None, None))
                        .is_ok()
            })
        {
            self.fail_task(
                job.task_id,
                task_error(
                    ErrorKind::SourceChanged,
                    "來源探測範圍不符",
                    "請求首個位元組時收到錯誤的 Content-Range",
                    "重新下載",
                ),
            );
            self.cleanup_if_empty(job.task_id);
            return;
        }
        if empty {
            meta.total_size = Some(0);
        }
        if job.kind == JobKind::HeadProbe && meta.range_support != RangeSupport::Supported {
            self.range_probe.insert(job.task_id);
            self.queue.push_back(job.task_id);
            return;
        }
        self.range_probe.remove(&job.task_id);
        if !self.verify_probe(job.task_id, &meta) {
            return;
        }
        if let Some(task) = self.task_mut(job.task_id) {
            task.last_error = None;
            task.effective_url = Some(meta.effective_url);
            task.total_size = meta.total_size;
            task.range_support = meta.range_support;
            task.etag = meta.etag;
            task.last_modified = meta.last_modified;
            let mut destination_changed = false;
            if let Some(server_name) = meta.content_disposition.as_deref() {
                if let Ok(url) = url::Url::parse(&task.original_url) {
                    let generated = filename::suggest_filename(None, &url, task.id);
                    if task.filename == generated {
                        let suggested =
                            filename::suggest_filename(Some(server_name), &url, task.id);
                        destination_changed = task.filename != suggested;
                        task.filename = suggested;
                    }
                }
            }
            if destination_changed {
                // A server-provided filename changes the overwrite target;
                // an approval for the old path must not carry over.
                task.overwrite_approval = None;
                task.pending_target_fingerprint = None;
            }
            task.status = TaskStatus::Queued;
        }
        let start = self.pending_start.remove(&job.task_id);
        if start {
            self.start_task(job.task_id);
        } else {
            self.queue.push_back(job.task_id);
        }
        let _ = self.persist();
    }

    fn finish_single(&mut self, job: ActiveJob, outcome: CurlOutcome) {
        if outcome.exit_code != 0 {
            if self.mark_firefox_authorization_required(job.task_id, &outcome.headers) {
                return;
            }
            let kind = self
                .task(job.task_id)
                .map(|task| transfer_error_kind(task, outcome.exit_code, &outcome.headers))
                .unwrap_or(ErrorKind::Network);
            self.fail_task(
                job.task_id,
                task_error(kind, "下載失敗", &outcome.stderr, "重試下載"),
            );
            return;
        }
        let Some(task) = self.task(job.task_id) else {
            return;
        };
        let mode = task.mode;
        let path = storage::task_work_dir(task).join("payload.part");
        let length = fs::metadata(&path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if task.total_size.is_some_and(|total| total != length) {
            self.fail_task(
                job.task_id,
                task_error(
                    ErrorKind::SourceChanged,
                    "下載大小與來源不符",
                    "單流回應長度不符合探測結果",
                    "從零重試",
                ),
            );
            return;
        }
        if let Some(task) = self.task_mut(job.task_id) {
            if let Some(segment) = task.segments.first_mut() {
                segment.downloaded = length;
                record_segment_completion(segment, current_unix_ms());
            }
            task.last_error = None;
        }
        self.windows
            .entry(adaptive::site_key(
                &self.tasks[self.task_index(job.task_id).unwrap()],
            ))
            .or_default()
            .success();
        let control = self.controls.entry(job.task_id).or_default();
        control.observe(
            mode,
            1,
            length.saturating_sub(job.initial_payload_bytes) as f64
                / job.started_at.elapsed().as_secs_f64(),
        );
        if !control.analysis.limited {
            control.analysis.reason = "單段下載已完成".into();
        }
        self.finalize_task(job.task_id);
    }

    fn queue_work(&mut self, id: TaskId) {
        if !self.queue.contains(&id) {
            self.queue.push_back(id);
        }
    }

    fn finish_batch(&mut self, job: ActiveJob, exit_code: i32) {
        let id = job.task_id;
        let Some(task) = self.task(id) else { return };
        let work = storage::task_work_dir(task);
        let results = fs::read_to_string(&job.header_path).unwrap_or_default();
        let _ = fs::remove_file(&job.header_path);
        let mut samples = Vec::new();
        let mut bytes = 0u64;
        let mut valid = true;
        let mut tail_retry = false;
        let mode = task.mode;
        let mut codes = HashMap::new();
        let mut timings = HashMap::new();
        for line in results.lines() {
            let mut fields = line.split_whitespace();
            if let (Some(idx), Some(code), Some(start), Some(end), Some(size)) = (
                fields.next().and_then(|n| n.parse::<u32>().ok()),
                fields.next().and_then(|n| n.parse::<i32>().ok()),
                fields.next().and_then(|n| n.parse::<f64>().ok()),
                fields.next().and_then(|n| n.parse::<f64>().ok()),
                fields.next().and_then(|n| n.parse::<u64>().ok()),
            ) {
                codes.insert(idx, code);
                if let Ok(elapsed) = Duration::try_from_secs_f64(end) {
                    timings.insert(idx, elapsed);
                }
                if code == 0 && size > 0 {
                    samples.push((start, 1i32));
                    samples.push((end, -1i32));
                    bytes += size;
                }
            }
        }
        let allow_tail_retry = !self.shutting_down;
        for idx in job.batch {
            let headers = fs::read_to_string(work.join(format!("headers-segment-{idx}.txt")))
                .unwrap_or_default();
            let headers = self.origin_headers(id, headers);
            let Some(task) = self.task_mut(id) else {
                return;
            };
            let Some(seg) = task.segments.iter_mut().find(|s| s.index == idx) else {
                continue;
            };
            let elapsed = timings
                .get(&idx)
                .copied()
                .unwrap_or_else(|| job.started_at.elapsed());
            add_segment_active_time(seg, elapsed);
            let path = work.join(format!("segment-{idx}.part"));
            let length = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            task.traffic.record(seg, length);
            let invalid_response = length > seg.end - seg.start + 1
                || length > 0
                    && validate_segment_response_headers(
                        &headers,
                        (
                            seg.start,
                            seg.end,
                            task.total_size.unwrap_or(0),
                            task.etag.as_deref(),
                            task.last_modified.as_deref(),
                        ),
                    )
                    .is_err();
            if invalid_response {
                if fs::remove_file(&path).is_err() {
                    task.confirmation = true;
                    self.fail_task(
                        id,
                        task_error(
                            ErrorKind::Disk,
                            "無法隔離無效的分段",
                            "請檢查工作目錄",
                            "保留進度並檢查磁碟",
                        ),
                    );
                    return;
                }
                valid = false;
                seg.downloaded = 0;
            } else {
                seg.downloaded = length;
            }
            if job.tail.is_some()
                && task.status == TaskStatus::Downloading
                && allow_tail_retry
                && matches!(curl::parse_last_http_status(&headers), Some(429 | 503))
            {
                tail_retry = true;
                self.retry_transfer(
                    id,
                    &CurlOutcome {
                        exit_code: 22,
                        headers,
                        stderr: String::new(),
                    },
                );
                continue;
            }
            if job.stop || task.status != TaskStatus::Downloading {
                if seg.downloaded == seg.end - seg.start + 1 {
                    record_segment_completion(
                        seg,
                        job.started_unix_ms
                            .saturating_add(elapsed.as_millis() as u64),
                    );
                }
                continue;
            }
            if invalid_response && curl::parse_last_http_status(&headers) == Some(206) {
                self.recheck_source(id);
                continue;
            }
            let code =
                codes
                    .get(&idx)
                    .copied()
                    .unwrap_or(if exit_code == 0 { -1 } else { exit_code });
            let outcome = CurlOutcome {
                exit_code: code,
                headers,
                stderr: format!("curl {code}"),
            };
            valid &= code == 0;
            if code == 0 && seg.downloaded == seg.end - seg.start + 1 {
                record_segment_completion(
                    seg,
                    job.started_unix_ms
                        .saturating_add(elapsed.as_millis() as u64),
                );
            }
            if !self.redirected(id, &outcome.headers) && !self.retry_transfer(id, &outcome) {
                self.finish_segment(id, idx, None, outcome);
            }
        }
        if let Some(index) = job.tail {
            if tail_retry {
                return;
            }
            if valid {
                self.redistribute_tail(id, index);
            } else if self
                .task(id)
                .is_some_and(|t| t.status == TaskStatus::Downloading)
            {
                self.cleanup_if_empty(id);
                self.fail_task(
                    id,
                    task_error(
                        ErrorKind::SourceChanged,
                        "分段回應不符",
                        "末段資料無法驗證",
                        "重新下載",
                    ),
                );
            }
        }
        if !job.stop
            && valid
            && self
                .task(id)
                .is_some_and(|t| t.status == TaskStatus::Downloading)
        {
            samples.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut peak = 0;
            let mut active = 0;
            for (_, delta) in &samples {
                active += delta;
                peak = peak.max(active);
            }
            if let (Some(first), Some(last)) = (samples.first(), samples.last()) {
                let bps = bytes as f64 / (last.0 - first.0).max(0.000001);
                let c = self.controls.entry(id).or_default();
                if !c.attempted || !matches!(mode, DownloadMode::Smart | DownloadMode::Capped) {
                    c.observe(mode, peak as usize, bps);
                }
            }
        }
    }

    fn finish_segment(
        &mut self,
        id: TaskId,
        segment_index: u32,
        response_start: Option<u64>,
        outcome: CurlOutcome,
    ) {
        if curl::parse_last_http_status(&outcome.headers) == Some(200) {
            self.note_restriction(id, true);
            let Some(task) = self.task(id) else { return };
            let unchanged = payload_matches(task, 0, &outcome.headers);
            if task.segments.iter().any(|s| s.downloaded > 0) || !unchanged {
                self.recheck_source(id);
                return;
            }
            self.stop_task_jobs(id);
            self.cleanup_if_empty(id);
            self.queue.retain(|queued| *queued != id);
            if let Some(task) = self.task_mut(id) {
                task.status = TaskStatus::Queued;
                task.segments.clear();
                task.actual_segments = 1;
                task.range_support = RangeSupport::Unsupported;
            }
            self.controls.entry(id).or_default().analysis.reason =
                "來源忽略 Range，改用單線下載".into();
            self.pending_start.insert(id);
            let _ = self.persist();
            return;
        }
        if outcome.exit_code != 0 {
            if self.mark_firefox_authorization_required(id, &outcome.headers) {
                return;
            }
            let kind = self
                .task(id)
                .map(|task| transfer_error_kind(task, outcome.exit_code, &outcome.headers))
                .unwrap_or(ErrorKind::Network);
            self.fail_task(
                id,
                task_error(kind, "分段下載失敗", &outcome.stderr, "重試下載"),
            );
            return;
        }
        let Some(task) = self.task(id) else {
            return;
        };
        let Some(segment) = task
            .segments
            .iter()
            .find(|segment| segment.index == segment_index)
        else {
            return;
        };
        let path = storage::task_work_dir(task).join(format!("segment-{segment_index}.part"));
        if let Err(error) = validate_segment(&path, segment.start, segment.end) {
            self.cleanup_if_empty(id);
            self.fail_task(
                id,
                task_error(
                    ErrorKind::SourceChanged,
                    "分段內容不符",
                    &error.to_string(),
                    "刪除部分資料並從零重試",
                ),
            );
            return;
        }
        let total = task.total_size.unwrap_or(0);
        if let Err(diagnostic) = validate_segment_response_headers(
            &outcome.headers,
            (
                response_start.unwrap_or(segment.start),
                segment.end,
                total,
                task.etag.as_deref(),
                task.last_modified.as_deref(),
            ),
        ) {
            self.cleanup_if_empty(id);
            self.fail_task(
                id,
                task_error(
                    ErrorKind::SourceChanged,
                    "分段回應與來源資訊不符",
                    &diagnostic,
                    "刪除部分資料並從零重試",
                ),
            );
            return;
        }
        self.windows
            .entry(adaptive::site_key(task))
            .or_default()
            .success();
        if let Some(task) = self.task_mut(id) {
            if let Some(segment) = task
                .segments
                .iter_mut()
                .find(|segment| segment.index == segment_index)
            {
                segment.downloaded = segment.end.saturating_sub(segment.start).saturating_add(1);
                record_segment_completion(segment, current_unix_ms());
            }
            task.last_error = None;
        }
        self.queue_work(id);
    }

    fn mark_firefox_authorization_required(&mut self, id: TaskId, headers: &str) -> bool {
        let Some(status) = curl::parse_last_http_status(headers)
            .filter(|status| matches!(status, 401 | 403 | 410))
        else {
            return false;
        };
        let should_mark = self.task(id).is_some_and(|task| {
            task.origin == TaskOrigin::Firefox
                && task.request_context.encrypted.is_some()
                && !matches!(task.authorization, SourceAuthorization::ProtectedCleared)
        });
        if !should_mark {
            return false;
        }
        self.stop_task_jobs(id);
        self.queue.retain(|queued| *queued != id);
        self.pending_start.remove(&id);
        self.range_probe.remove(&id);
        if let Some(task) = self.task_mut(id) {
            let mut error = task_error(
                ErrorKind::Http,
                "需要 Firefox 重新授權",
                &format!("HTTP {status}"),
                "在 Firefox 重新授權",
            );
            error.code = Some(i32::from(status));
            task.status = TaskStatus::NeedsFirefoxAuthorization;
            task.authorization = SourceAuthorization::NeedsFirefox;
            task.reauthorization_requested = false;
            task.last_error = Some(error);
        }
        let _ = self.persist();
        self.publish_snapshot();
        true
    }

    fn discard_task_parts(&mut self, id: TaskId) {
        self.stop_task_jobs(id);
        if let Some(task) = self.task(id).cloned() {
            self.schedule_work_cleanup(id, task);
        }
        if let Some(task) = self.task_mut(id) {
            for segment in &mut task.segments {
                segment.downloaded = 0;
                segment.started_unix_ms = None;
                segment.completed_unix_ms = None;
                segment.active_millis = 0;
            }
        }
    }

    fn finalize_task(&mut self, id: TaskId) {
        if self.finalizations.contains_key(&id) {
            return;
        }
        let Some(task) = self.task(id).cloned() else {
            return;
        };
        let work = storage::task_work_dir(&task);
        let target = task.target_dir.join(&task.filename);
        if let Some(task) = self.task_mut(id) {
            task.status = TaskStatus::Finalizing;
        }
        let cancel = Arc::new(Mutex::new(FinalizationControl::default()));
        self.finalizations.insert(id, Arc::clone(&cancel));
        let sender = self.finalization_sender.clone();
        let parts = task
            .segments
            .iter()
            .map(|segment| work.join(format!("segment-{}.part", segment.index)))
            .collect::<Vec<_>>();
        let expected_size = task.total_size;
        let expected_target = task.pending_target_fingerprint.clone();
        let approved = task.overwrite_approval == Some(FileDecision::Overwrite);
        let segmented = task.actual_segments > 1;
        let spawned = thread::Builder::new()
            .name(format!("finalize-download-{id}"))
            .spawn(move || {
                let outcome = run_finalization(FinalizationRequest {
                    work,
                    target,
                    segmented,
                    parts,
                    expected_size,
                    approved_target: expected_target,
                    overwrite_approved: approved,
                    cancelled: cancel,
                });
                let _ = sender.send(FinalizationComplete {
                    task_id: id,
                    outcome,
                });
            });
        if let Err(error) = spawned {
            self.finalizations.remove(&id);
            self.fail_task(
                id,
                task_error(
                    ErrorKind::Internal,
                    "無法啟動檔案整合工作",
                    &error.to_string(),
                    "重試下載",
                ),
            );
            return;
        }
        let _ = self.persist();
        self.publish_snapshot();
    }

    fn cancel_pending_finalization(&mut self, id: TaskId) -> bool {
        if let Some(cancel) = self.finalizations.get(&id)
            && let Ok(mut control) = cancel.lock()
        {
            if control.committed {
                return false;
            }
            control.cancelled = true;
        }
        true
    }

    fn poll_finalizations(&mut self) {
        while let Ok(completion) = self.finalization_events.try_recv() {
            self.finalizations.remove(&completion.task_id);
            let id = completion.task_id;
            match completion.outcome {
                FinalizationOutcome::Completed => {
                    self.save_history(id);
                    if let Some(task) = self.task(id).cloned() {
                        let _ = storage::cleanup_task_work_dir(&task);
                    }
                    self.clear_task_request_context(id);
                    if let Some(task) = self.task_mut(id) {
                        task.proxy.clear_password();
                        task.overwrite_approval = None;
                        task.pending_target_fingerprint = None;
                        task.last_error = None;
                        task.completed_unix_ms = Some(current_unix_ms());
                        task.retained = 0;
                        task.traffic.retained_ranges.clear();
                        task.status = TaskStatus::Completed;
                    }
                }
                FinalizationOutcome::AwaitingDecision(fingerprint) => {
                    if let Some(task) = self.task_mut(id) {
                        task.pending_target_fingerprint = fingerprint;
                        task.overwrite_approval = None;
                        task.status = TaskStatus::AwaitingFileDecision;
                    }
                }
                FinalizationOutcome::Cancelled => {}
                FinalizationOutcome::Failed(error) => self.fail_task(
                    id,
                    task_error(
                        ErrorKind::Disk,
                        "整合檔案失敗",
                        &error.to_string(),
                        "保留部分資料後重試",
                    ),
                ),
            }
            let _ = self.persist();
            self.publish_snapshot();
        }
    }

    fn record_job_elapsed(&mut self, job: &ActiveJob) {
        if !matches!(job.kind, JobKind::Single | JobKind::Segment) {
            return;
        }
        let elapsed = job.started_at.elapsed();
        if let Some(segment) = self
            .task_mut(job.task_id)
            .and_then(|task| transfer_segment_mut(task, job.kind, job.segment))
        {
            record_segment_start(segment, job.started_unix_ms);
            add_segment_active_time(segment, elapsed);
        }
    }
    fn stop_all(&mut self) {
        for job in self.active.values_mut() {
            job.stop = true;
        }
    }

    fn stop_task_jobs(&mut self, id: TaskId) {
        if let Some(c) = self.controls.get_mut(&id) {
            c.failures = 0;
            c.wait = None;
        }
        for job in self.active.values_mut().filter(|job| job.task_id == id) {
            job.stop = true;
        }
    }

    fn clear_task_request_context(&mut self, id: TaskId) {
        self.runtime_contexts.remove(&id);
        if let Some(task) = self.task_mut(id) {
            let protected = task.request_context.was_protected
                || task.request_context.encrypted.is_some()
                || matches!(
                    task.authorization,
                    SourceAuthorization::Encrypted
                        | SourceAuthorization::NeedsFirefox
                        | SourceAuthorization::DecryptionFailed
                );
            let has_context =
                task.request_context.public.is_some() || task.request_context.encrypted.is_some();
            if has_context {
                request_context::clear_secret_material(&mut task.request_context);
            }
            if protected {
                task.original_url = request_context::redacted_task_url(&task.original_url);
                task.effective_url = task
                    .effective_url
                    .as_deref()
                    .map(request_context::redacted_task_url);
                task.request_context.was_protected = true;
                task.authorization = SourceAuthorization::ProtectedCleared;
            }
        }
    }

    fn fail_task(&mut self, id: TaskId, error: TaskError) {
        self.stop_task_jobs(id);
        self.queue.retain(|queued| *queued != id);
        self.pending_start.remove(&id);
        if let Some(task) = self.task_mut(id) {
            let mut error = error;
            error.diagnostic = sanitize_diagnostic(&error.diagnostic, &task.proxy);
            if error.kind == ErrorKind::SourceChanged {
                task.confirmation = true;
            }
            task.last_error = Some(error);
            task.status = TaskStatus::Failed;
        }
        let _ = self.persist();
        self.publish_snapshot();
    }

    fn task_has_active(&self, id: TaskId) -> bool {
        self.active.values().any(|job| job.task_id == id)
    }

    fn segment_has_active(&self, id: TaskId, segment: u32) -> bool {
        self.active.values().any(|job| {
            job.task_id == id && (job.segment == Some(segment) || job.batch.contains(&segment))
        })
    }

    fn task_ready_to_finalize(&self, id: TaskId) -> bool {
        self.task(id)
            .is_some_and(|task| can_finalize_task(task, self.task_has_active(id)))
    }

    fn task_index(&self, id: TaskId) -> Option<usize> {
        self.tasks.iter().position(|task| task.id == id)
    }

    fn task(&self, id: TaskId) -> Option<&DownloadTask> {
        self.tasks.iter().find(|task| task.id == id)
    }

    fn task_mut(&mut self, id: TaskId) -> Option<&mut DownloadTask> {
        self.tasks.iter_mut().find(|task| task.id == id)
    }

    fn refresh_progress(&mut self) {
        let now = current_unix_ms();
        for task in &mut self.tasks {
            if task.status != TaskStatus::Downloading {
                continue;
            }
            let work = storage::task_work_dir(task);
            if task.actual_segments > 1 {
                let active: HashSet<_> = self
                    .active
                    .values()
                    .filter(|j| j.task_id == task.id)
                    .flat_map(|j| j.batch.iter().copied().chain(j.segment))
                    .collect();
                for segment in &mut task.segments {
                    if !active.contains(&segment.index) {
                        continue;
                    }
                    let path = work.join(format!("segment-{}.part", segment.index));
                    if let Ok(meta) = fs::metadata(path) {
                        task.traffic.record(segment, meta.len());
                        segment.downloaded = meta.len();
                    }
                }
            } else if let Some(segment) = task.segments.first_mut() {
                if let Ok(meta) = fs::metadata(work.join("payload.part")) {
                    task.traffic.record(segment, meta.len());
                    segment.downloaded = meta.len();
                }
            }
            let downloaded = task.segments.iter().map(|segment| segment.downloaded).sum();
            self.meters
                .entry(task.id)
                .or_default()
                .sample(now, downloaded);
        }
    }

    fn publish_snapshot(&self) {
        let snapshots = self
            .tasks
            .iter()
            .map(|task| {
                let downloaded = task.segments.iter().map(|segment| segment.downloaded).sum();
                let meter = self.meters.get(&task.id);
                TaskSnapshot {
                    analysis: {
                        let mut a = self
                            .controls
                            .get(&task.id)
                            .map(|c| {
                                let mut a = c.analysis.clone();
                                if c.rate_wait
                                    && matches!(
                                        task.status,
                                        TaskStatus::Downloading | TaskStatus::Probing
                                    )
                                    && !c.waiting()
                                {
                                    a.reason = "等候同站請求頻率額度".into();
                                }
                                a
                            })
                            .unwrap_or_default();
                        let wait = |&(at, d): &(Instant, Duration)| {
                            d.saturating_sub(at.elapsed()).as_millis().div_ceil(1000) as u64
                        };
                        if matches!(task.status, TaskStatus::Downloading | TaskStatus::Probing) {
                            a.wait_seconds = self
                                .cooldowns
                                .get(&adaptive::site_key(task))
                                .map_or(0, wait)
                                .max(
                                    self.controls
                                        .get(&task.id)
                                        .and_then(|c| c.wait.as_ref())
                                        .map_or(0, wait),
                                );
                            if a.wait_seconds > 0 {
                                a.reason = format!("暫停新請求，等待 {} 秒", a.wait_seconds);
                            }
                        } else {
                            a.stalled = false;
                        }
                        a.policy = self.site_description(task);
                        a.requests = task.traffic.requests;
                        a.received = task.traffic.received;
                        a.duplicate = task.traffic.duplicate;
                        a.confirm_restart = task.confirmation;
                        a.retained = task.retained;
                        a
                    },
                    id: task.id,
                    original_url: task.original_url.clone(),
                    effective_url: task.effective_url.clone(),
                    filename: task.filename.clone(),
                    target_dir: task.target_dir.clone(),
                    status: task.status,
                    authorization: task.authorization,
                    reauthorization_requested: task.reauthorization_requested,
                    origin: task.origin,
                    requested_segments: task.requested_segments,
                    mode: task.mode,
                    actual_segments: task.actual_segments,
                    segments: build_segment_snapshots(
                        task,
                        self.active
                            .values()
                            .filter(|job| job.task_id == task.id)
                            .flat_map(|job| {
                                std::iter::once((job.kind, job.segment)).chain(
                                    job.batch.iter().map(|idx| (JobKind::Segment, Some(*idx))),
                                )
                            }),
                    ),
                    downloaded,
                    total_size: task.total_size,
                    range_support: task.range_support,
                    current_bps: meter.map(ProgressMeter::current_bps).unwrap_or(0.0),
                    average_bps: meter.map(ProgressMeter::average_bps).unwrap_or(0.0),
                    eta_seconds: if task.status == TaskStatus::Completed {
                        Some(0)
                    } else {
                        meter.and_then(|meter| meter.eta_seconds(task.total_size))
                    },
                    active_millis: task.active_millis,
                    created_unix_ms: task.created_unix_ms,
                    completed_unix_ms: task.completed_unix_ms,
                    proxy: ProxySnapshot {
                        enabled: task.proxy.enabled,
                        protocol: task.proxy.protocol,
                        host: task.proxy.host.clone(),
                        port: task.proxy.port,
                        username: task.proxy.username.clone(),
                        requires_password: task.proxy.requires_password,
                    },
                    error: task.last_error.clone(),
                    curl_source: self.curl_source,
                }
            })
            .collect();
        let _ = self.events.send(EngineEvent::Snapshot(snapshots));
    }

    fn persist(&self) -> io::Result<()> {
        // Progress snapshots include bytes still being written. Persist only
        // the previously accepted prefix until the HTTP range is verified.
        let mut tasks = self.tasks.clone();
        for job in self
            .active
            .values()
            .filter(|job| matches!(job.kind, JobKind::Segment | JobKind::Single))
        {
            if let Some(task) = tasks.iter_mut().find(|task| task.id == job.task_id) {
                for seg in &mut task.segments {
                    if job.kind == JobKind::Single {
                        seg.downloaded = job.initial_payload_bytes;
                    }
                    if job.batch.contains(&seg.index) {
                        seg.downloaded = 0;
                    }
                    if job.segment == Some(seg.index)
                        && let Some((start, _)) = job.response_range
                    {
                        seg.downloaded = start.saturating_sub(seg.start);
                    }
                }
            }
        }
        let result = storage::save_state(
            &self.state_path,
            &PersistedState {
                schema_version: CURRENT_SCHEMA_VERSION,
                settings: self.settings.clone(),
                tasks,
            },
        );
        match &result {
            Ok(()) => self.persist_error_reported.store(false, Ordering::Release),
            Err(error) => {
                if !self.persist_error_reported.swap(true, Ordering::AcqRel) {
                    let _ = self
                        .events
                        .send(EngineEvent::Fatal(format!("無法保存下載狀態：{error}")));
                }
            }
        }
        result
    }

    fn clear_passwords(&mut self) {
        for task in &mut self.tasks {
            task.proxy.clear_password();
        }
    }
}

fn run_finalization(request: FinalizationRequest) -> FinalizationOutcome {
    let FinalizationRequest {
        work,
        target,
        segmented,
        parts,
        expected_size,
        approved_target,
        overwrite_approved,
        cancelled,
    } = request;
    let current_target = match storage::target_fingerprint_with_digest(&target) {
        Ok(fingerprint) => fingerprint,
        Err(error) => return FinalizationOutcome::Failed(error),
    };
    if is_finalization_cancelled(&cancelled) {
        return FinalizationOutcome::Cancelled;
    }
    if current_target.is_some()
        && !(overwrite_approved
            && fingerprints_match(approved_target.as_ref(), current_target.as_ref()))
    {
        return FinalizationOutcome::AwaitingDecision(current_target);
    }
    let merged = if segmented {
        static NEXT_MERGE_ID: AtomicUsize = AtomicUsize::new(1);
        let merge_id = NEXT_MERGE_ID.fetch_add(1, Ordering::Relaxed);
        let merged = work.join(format!("merged-{}-{merge_id}.part", std::process::id()));
        let Some(expected_size) = expected_size else {
            return FinalizationOutcome::Failed(io::Error::new(
                io::ErrorKind::InvalidData,
                "分段下載缺少來源總大小",
            ));
        };
        if let Err(error) =
            merge_segments_cancellable(&parts, &merged, expected_size, Some(&cancelled))
        {
            if error.kind() == io::ErrorKind::Interrupted && is_finalization_cancelled(&cancelled) {
                return FinalizationOutcome::Cancelled;
            }
            return FinalizationOutcome::Failed(error);
        }
        merged
    } else {
        let payload = work.join("payload.part");
        match fs::metadata(&payload) {
            Ok(metadata) if expected_size.is_none_or(|expected| metadata.len() == expected) => {
                payload
            }
            Ok(metadata) => {
                return FinalizationOutcome::Failed(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "下載大小錯誤：預期 {expected_size:?}，實際 {}",
                        metadata.len()
                    ),
                ));
            }
            Err(error) => return FinalizationOutcome::Failed(error),
        }
    };

    let commit_result = replace_file_if_unchanged_guarded(&target, &current_target, || {
        let mut control = cancelled
            .lock()
            .map_err(|_| io::Error::other("finalization cancellation lock poisoned"))?;
        if control.cancelled {
            return Ok(false);
        }
        replace_file(&merged, &target)?;
        control.committed = true;
        Ok(true)
    });
    match commit_result {
        Ok(true) => FinalizationOutcome::Completed,
        Ok(false) => {
            if segmented {
                let _ = fs::remove_file(&merged);
            }
            FinalizationOutcome::Cancelled
        }
        Err(error) => {
            if segmented {
                let _ = fs::remove_file(&merged);
            }
            if error.kind() == io::ErrorKind::AlreadyExists {
                match storage::target_fingerprint_with_digest(&target) {
                    Ok(fingerprint) => FinalizationOutcome::AwaitingDecision(fingerprint),
                    Err(error) => FinalizationOutcome::Failed(error),
                }
            } else {
                FinalizationOutcome::Failed(error)
            }
        }
    }
}

fn is_finalization_cancelled(cancelled: &Mutex<FinalizationControl>) -> bool {
    cancelled
        .lock()
        .map(|control| control.cancelled)
        .unwrap_or(true)
}

fn current_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn fingerprints_match(
    expected: Option<&TargetFingerprint>,
    current: Option<&TargetFingerprint>,
) -> bool {
    match (expected, current) {
        (None, None) => true,
        (Some(expected), Some(current)) => {
            expected.length == current.length
                && expected.modified_unix_nanos == current.modified_unix_nanos
                && expected
                    .file_identity
                    .is_none_or(|identity| current.file_identity == Some(identity))
                && expected
                    .content_digest
                    .is_none_or(|digest| current.content_digest == Some(digest))
        }
        _ => false,
    }
}

fn fingerprints_match_preflight(
    expected: Option<&TargetFingerprint>,
    current: Option<&TargetFingerprint>,
) -> bool {
    match (expected, current) {
        (None, None) => true,
        (Some(expected), Some(current)) => {
            expected.length == current.length
                && expected.modified_unix_nanos == current.modified_unix_nanos
                && expected
                    .file_identity
                    .is_none_or(|identity| current.file_identity == Some(identity))
        }
        _ => false,
    }
}

fn same_download_resource(left: &str, right: &str) -> bool {
    let Ok(left) = url::Url::parse(left) else {
        return false;
    };
    let Ok(right) = url::Url::parse(right) else {
        return false;
    };
    left.scheme().eq_ignore_ascii_case(right.scheme())
        && left
            .host()
            .map(|host| host.to_string().to_ascii_lowercase())
            == right
                .host()
                .map(|host| host.to_string().to_ascii_lowercase())
        && left.port_or_known_default() == right.port_or_known_default()
        && left.path() == right.path()
}

fn record_segment_start(segment: &mut SegmentState, unix_ms: u64) {
    if segment.started_unix_ms.is_none() {
        segment.started_unix_ms = Some(unix_ms);
    }
}

fn add_segment_active_time(segment: &mut SegmentState, elapsed: Duration) {
    let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    segment.active_millis = segment.active_millis.saturating_add(elapsed_ms);
}

fn record_segment_completion(segment: &mut SegmentState, unix_ms: u64) {
    if segment.completed_unix_ms.is_none() {
        segment.completed_unix_ms = Some(unix_ms);
    }
}
fn all_segments_complete(task: &DownloadTask) -> bool {
    task.segments.iter().all(|segment| {
        segment.downloaded >= segment.end.saturating_sub(segment.start).saturating_add(1)
    })
}

fn can_finalize_task(task: &DownloadTask, has_active_jobs: bool) -> bool {
    // A newly configured task has no segment metadata yet.  Treating the
    // empty iterator as complete would try to commit `payload.part` before
    // the probe and transfer have even started.
    !has_active_jobs && !task.segments.is_empty() && all_segments_complete(task)
}

fn build_segment_snapshots<I>(task: &DownloadTask, active_jobs: I) -> Vec<SegmentSnapshot>
where
    I: Iterator<Item = (JobKind, Option<u32>)>,
{
    let active_indices = active_jobs
        .filter_map(|(kind, segment_index)| match kind {
            JobKind::Single => task.segments.first().map(|segment| segment.index),
            JobKind::Segment => segment_index,
            JobKind::HeadProbe | JobKind::RangeProbe => None,
        })
        .collect::<HashSet<_>>();

    task.segments
        .iter()
        .map(|segment| SegmentSnapshot {
            index: segment.index,
            start: segment.start,
            end: segment.end,
            downloaded: segment.downloaded,
            started_unix_ms: segment.started_unix_ms,
            completed_unix_ms: segment.completed_unix_ms,
            active_millis: segment.active_millis,
            active: active_indices.contains(&segment.index)
                && segment.completed_unix_ms.is_none()
                && (task.total_size.is_none()
                    || segment.downloaded < segment.end - segment.start + 1),
        })
        .collect()
}
fn transfer_segment_mut(
    task: &mut DownloadTask,
    kind: JobKind,
    segment_index: Option<u32>,
) -> Option<&mut SegmentState> {
    match kind {
        JobKind::Single => task.segments.first_mut(),
        JobKind::Segment => segment_index.and_then(|index| {
            task.segments
                .iter_mut()
                .find(|segment| segment.index == index)
        }),
        JobKind::HeadProbe | JobKind::RangeProbe => None,
    }
}
fn proxy_configuration_changed(left: &ProxySettings, right: &ProxySettings) -> bool {
    left.enabled != right.enabled
        || left.protocol != right.protocol
        || left.host != right.host
        || left.port != right.port
        || left.username != right.username
        || left.requires_password != right.requires_password
        || left.password.as_deref() != right.password.as_deref()
}

fn sanitize_diagnostic(raw: &str, proxy: &ProxySettings) -> String {
    let lower = raw.to_ascii_lowercase();
    if [
        "cookie",
        "authorization",
        "://",
        "password",
        "token",
        "signature",
        "?",
        "curl:",
    ]
    .iter()
    .any(|key| lower.contains(key))
    {
        return "詳細內容已隱藏，請參閱下載分析中的回應狀態及錯誤代碼".into();
    }
    let mut text = raw.to_owned();
    if !proxy.username.is_empty() {
        text = text.replace(&proxy.username, "<proxy-user>");
    }
    if let Some(password) = proxy.password.as_deref() {
        text = text.replace(password.as_str(), "<proxy-password>");
    }
    text.chars().take(2_000).collect()
}

fn transfer_error_kind(task: &DownloadTask, exit_code: i32, headers: &str) -> ErrorKind {
    if task.proxy.enabled && matches!(exit_code, 5 | 6 | 7 | 35 | 56 | 97) {
        return ErrorKind::Proxy;
    }
    if headers.contains(" 407 ") {
        return ErrorKind::Proxy;
    }
    if headers.lines().any(|line| {
        line.starts_with("HTTP/")
            && line
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse::<u16>().ok())
                .is_some_and(|code| code >= 400)
    }) {
        return ErrorKind::Http;
    }
    ErrorKind::Network
}

fn payload_matches(task: &DownloadTask, offset: u64, headers: &str) -> bool {
    let Ok(meta) = curl::parse_probe(headers, &task.original_url) else {
        return false;
    };
    if offset > 0 {
        return task.total_size.or(meta.total_size).is_some_and(|size| {
            size > offset
                && validate_segment_response_headers(
                    headers,
                    (
                        offset,
                        size - 1,
                        size,
                        task.etag.as_deref(),
                        task.last_modified.as_deref(),
                    ),
                )
                .is_ok()
        });
    }
    meta.http_code == 200
        && (meta.total_size.is_none()
            || task.total_size.is_none()
            || task.total_size == meta.total_size)
        && (task.etag.is_none() || task.etag == meta.etag)
        && (task.last_modified.is_none() || task.last_modified == meta.last_modified)
}

fn validate_segment_response_headers(
    headers: &str,
    expected: (u64, u64, u64, Option<&str>, Option<&str>),
) -> Result<(), String> {
    let normalized = headers.replace("\r\n", "\n");
    let block = normalized
        .rsplit("\n\n")
        .find(|block| block.trim_start().starts_with("HTTP/"))
        .ok_or_else(|| "找不到分段 HTTP 回應標頭".to_owned())?;
    let mut lines = block.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok());
    if status != Some(206) {
        return Err(format!("最後一個 HTTP 回應狀態不是 206：{status:?}"));
    }
    let mut content_range = None;
    let mut etag = None;
    let mut last_modified = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "content-range" => content_range = Some(value.trim()),
            "etag" => etag = Some(value.trim()),
            "last-modified" => last_modified = Some(value.trim()),
            _ => {}
        }
    }
    let (start, end, total, expected_etag, expected_modified) = expected;
    let expected_range = format!("bytes {start}-{end}/{total}");
    if content_range != Some(expected_range.as_str()) {
        return Err(format!(
            "Content-Range 不符：預期 {expected_range}，實際 {}",
            content_range.unwrap_or("缺少")
        ));
    }
    if expected_etag.is_some_and(|expected| etag != Some(expected)) {
        return Err("回應 ETag 與探測時的來源版本不符".into());
    }
    if expected_modified.is_some_and(|expected| last_modified != Some(expected)) {
        return Err("回應 Last-Modified 與探測時的來源版本不符".into());
    }
    Ok(())
}

fn task_error(kind: ErrorKind, summary: &str, diagnostic: &str, action: &str) -> TaskError {
    TaskError {
        kind,
        summary: summary.to_owned(),
        code: None,
        diagnostic: diagnostic.chars().take(2_000).collect(),
        action: action.to_owned(),
    }
}

fn reconcile_task(task: &mut DownloadTask) -> Result<(), TaskError> {
    let work = storage::task_work_dir(task);
    if task.actual_segments > 1 {
        for segment in &mut task.segments {
            let path = work.join(format!("segment-{}.part", segment.index));
            let accepted = segment.downloaded;
            segment.downloaded = fs::metadata(&path)
                .map(|metadata| metadata.len())
                .unwrap_or(0);
            let expected = segment.end.saturating_sub(segment.start).saturating_add(1);
            if task.mode != DownloadMode::Legacy
                && segment.downloaded > accepted
                && segment.downloaded <= expected
            {
                let headers =
                    fs::read_to_string(work.join(format!("headers-segment-{}.txt", segment.index)))
                        .unwrap_or_default();
                if validate_segment_response_headers(
                    &headers,
                    (
                        segment.start + accepted,
                        segment.end,
                        task.total_size.unwrap_or(0),
                        task.etag.as_deref(),
                        task.last_modified.as_deref(),
                    ),
                )
                .is_err()
                {
                    return Err(task_error(
                        ErrorKind::SourceChanged,
                        "無法核對中斷時的分段來源",
                        "範圍或版本與保留進度不符",
                        "重新下載",
                    ));
                }
            }
            if segment.downloaded > expected {
                return Err(task_error(
                    ErrorKind::Disk,
                    "部分檔大小超出分段",
                    "部分檔可能已損壞",
                    "刪除部分資料並重新下載",
                ));
            }
        }
    } else if let Some(segment) = task.segments.first() {
        let path = work.join("payload.part");
        let accepted = segment.downloaded;
        let length = fs::metadata(&path).map_or(0, |m| m.len());
        if length > accepted && task.mode != DownloadMode::Legacy {
            let headers = fs::read_to_string(work.join("headers-single.txt")).unwrap_or_default();
            if !payload_matches(task, accepted, &headers) {
                task.confirmation = true;
                return Err(task_error(
                    ErrorKind::SourceChanged,
                    "未能核對中斷時的來源",
                    "保留原有部分檔",
                    "確認是否從頭下載",
                ));
            }
        }
        let segment = &mut task.segments[0];
        segment.downloaded = length;
        let expected = segment.end.saturating_sub(segment.start).saturating_add(1);
        if task
            .total_size
            .is_some_and(|_| segment.downloaded > expected)
        {
            return Err(task_error(
                ErrorKind::Disk,
                "部分檔大小超出下載大小",
                "部分檔可能已損壞",
                "刪除部分資料並重新下載",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smart_layout_handles_every_size_boundary() {
        const M: u64 = 1 << 20;
        let ranges = |size| initial_ranges(size, RangeSupport::Supported, DownloadMode::Smart, 1);
        for size in [4, 32, 256, 1024, 10240] {
            for n in [size * M - 1, size * M, size * M + 1] {
                assert_eq!(ranges(n), vec![(0, n - 1)]);
            }
        }
        assert_eq!(ranges(0).len(), 1);
        assert_eq!(ranges(u64::MAX).last().unwrap().1, u64::MAX - 1);
    }

    #[test]
    fn ranges_cover_file_once_even_when_small() {
        assert_eq!(split_ranges(3, 8), vec![(0, 0), (1, 1), (2, 2)]);
        let ranges = split_ranges(10, 4);
        assert_eq!(ranges, vec![(0, 2), (3, 5), (6, 7), (8, 9)]);
    }

    #[test]
    fn speed_excludes_paused_time() {
        let mut meter = ProgressMeter::default();
        meter.sample(0, 0);
        meter.sample(2_000, 2_000);
        meter.pause(2_000);
        meter.resume(12_000);
        meter.sample(14_000, 4_000);
        assert_eq!(meter.average_bps(), 1000.0);
        assert_eq!(meter.current_bps(), 1000.0);
    }

    #[test]
    fn resume_reports_completion_and_rejects_oversize_part() {
        assert_eq!(resume_offset(100, 199, 100).unwrap(), None);
        assert!(resume_offset(100, 199, 101).is_err());
    }

    #[test]
    fn merge_preserves_segment_order_and_finalization_rejects_collision() {
        let dir = test_dir("merge");
        let first = dir.join("segment-0.part");
        let second = dir.join("segment-1.part");
        let merged = dir.join("merged.part");
        let target = dir.join("file.bin");
        std::fs::write(&first, b"abc").unwrap();
        std::fs::write(&second, b"def").unwrap();
        merge_segments(&[second.clone(), first.clone()], &merged, 6).unwrap();
        assert_eq!(std::fs::read(&merged).unwrap(), b"defabc");
        std::fs::write(&target, b"existing").unwrap();
        assert!(finalize_file(&merged, &target).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replace_file_keeps_old_content_until_commit_and_removes_backup() {
        let dir = test_dir("replace");
        let target = dir.join("file.bin");
        let merged = dir.join("payload.part");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&merged, b"new").unwrap();
        replace_file(&merged, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!merged.exists());
        assert!(
            !dir.read_dir()
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .contains("curl-overwrite-backup"))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn zero_speed_and_unknown_size_have_no_eta() {
        let meter = ProgressMeter::default();
        assert_eq!(meter.current_bps(), 0.0);
        assert_eq!(meter.eta_seconds(None), None);
    }

    fn test_dir(label: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("curl-downloader-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn job_elapsed_accumulates_without_resetting_first_start() {
        let mut segment = SegmentState {
            index: 0,
            start: 0,
            end: 99,
            downloaded: 40,
            started_unix_ms: Some(1_000),
            completed_unix_ms: None,
            active_millis: 250,
        };

        record_segment_start(&mut segment, 2_000);
        add_segment_active_time(&mut segment, Duration::from_millis(750));

        assert_eq!(segment.started_unix_ms, Some(1_000));
        assert_eq!(segment.active_millis, 1_000);
    }

    #[test]
    fn completed_segment_records_completion_once() {
        let mut segment = test_segment();
        record_segment_completion(&mut segment, 5_000);
        record_segment_completion(&mut segment, 9_000);
        assert_eq!(segment.completed_unix_ms, Some(5_000));
    }

    #[test]
    fn completed_segments_wait_for_other_active_jobs_before_finalization() {
        let mut task = task_with_two_segments();
        for segment in &mut task.segments {
            segment.downloaded = segment.end - segment.start + 1;
        }

        assert!(!can_finalize_task(&task, true));
        assert!(can_finalize_task(&task, false));
    }

    #[test]
    fn segment_response_validation_uses_last_status_exact_range_total_and_validators() {
        let expected = (
            10,
            19,
            100,
            Some("\"v1\""),
            Some("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        let valid = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 10-19/100\r\nETag: \"v1\"\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n\r\n";
        assert!(validate_segment_response_headers(valid, expected).is_ok());
        assert!(validate_segment_response_headers(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 10-19/100\r\n\r\nHTTP/1.1 200 OK\r\n\r\n",
            expected,
        )
        .is_err());
        assert!(validate_segment_response_headers(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 9-19/100\r\nETag: \"v1\"\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n\r\n",
            expected,
        )
        .is_err());
        assert!(validate_segment_response_headers(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 10-19/101\r\nETag: \"v1\"\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n\r\n",
            expected,
        )
        .is_err());
        assert!(validate_segment_response_headers(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 10-19/100\r\nETag: \"v2\"\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n\r\n",
            expected,
        )
        .is_err());
    }

    #[test]
    fn preflight_uses_metadata_while_final_commit_still_requires_digest() {
        let expected = TargetFingerprint {
            length: 10,
            modified_unix_nanos: Some(20),
            file_identity: Some([1, 2]),
            content_digest: Some([3; 32]),
        };
        let current_metadata = TargetFingerprint {
            content_digest: None,
            ..expected.clone()
        };
        assert!(fingerprints_match_preflight(
            Some(&expected),
            Some(&current_metadata)
        ));
        assert!(!fingerprints_match(
            Some(&expected),
            Some(&current_metadata)
        ));
    }

    #[test]
    fn segment_snapshots_mark_only_matching_transfer_active() {
        let task = task_with_two_segments();
        let snapshots = build_segment_snapshots(&task, [(JobKind::Segment, Some(1))].into_iter());
        assert!(!snapshots[0].active);
        assert!(snapshots[1].active);
    }

    #[test]
    fn single_transfer_marks_the_first_segment_active() {
        let task = task_with_one_segment();
        let snapshots = build_segment_snapshots(&task, [(JobKind::Single, Some(0))].into_iter());
        assert!(snapshots[0].active);
    }

    fn task_with_one_segment() -> DownloadTask {
        let mut task = DownloadTask::new(
            1,
            "https://example.test/file.bin",
            "file.bin".into(),
            std::env::temp_dir(),
        );
        task.actual_segments = 1;
        task.segments = vec![test_segment()];
        task
    }

    fn task_with_two_segments() -> DownloadTask {
        let mut task = task_with_one_segment();
        task.actual_segments = 2;
        task.segments = vec![
            SegmentState {
                index: 0,
                start: 0,
                end: 49,
                ..test_segment()
            },
            SegmentState {
                index: 1,
                start: 50,
                end: 99,
                ..test_segment()
            },
        ];
        task
    }
    fn test_segment() -> SegmentState {
        SegmentState {
            index: 0,
            start: 0,
            end: 99,
            downloaded: 0,
            started_unix_ms: None,
            completed_unix_ms: None,
            active_millis: 0,
        }
    }
}
