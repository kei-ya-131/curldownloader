use super::*;
use std::time::SystemTime;

pub(super) fn retry_delay(headers: &str) -> Duration {
    let value = headers
        .rsplit("\nHTTP/")
        .next()
        .unwrap_or_default()
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("Retry-After")
                .then(|| value.trim())
        });
    let Some(value) = value else {
        return Duration::ZERO;
    };
    if let Ok(secs) = value.parse::<u64>() {
        return Duration::from_secs(secs);
    }
    httpdate::parse_http_date(value)
        .ok()
        .and_then(|date| date.duration_since(SystemTime::now()).ok())
        .unwrap_or_default()
}

#[derive(Default)]
pub(super) struct Control {
    pub tail_split: bool,
    pub history_key: Option<String>,
    pub target: usize,
    pub failures: usize,
    pub wait: Option<(Instant, Duration)>,
    pub recovery: Option<usize>,
    pub analysis: DownloadAnalysis,
    pub best_speed: f64,
    pub next_probe: Option<Instant>,
    low_gain_samples: u8,
}

impl Control {
    pub fn waiting(&self) -> bool {
        self.wait
            .is_some_and(|(start, delay)| start.elapsed() < delay)
    }

    pub fn limit(&self, task: &DownloadTask) -> usize {
        let limit = usize::from(task.requested_segments);
        let preferred = match task.mode {
            DownloadMode::Smart => self.target.max(1),
            DownloadMode::Capped => self.target.max(1).min(limit),
            DownloadMode::Fixed | DownloadMode::Legacy => limit,
        };
        self.recovery.map_or(preferred, |n| preferred.min(n))
    }

    pub fn throttle(&mut self, task: &DownloadTask, delay: Duration) -> Option<Duration> {
        if self.waiting() {
            if let Some((start, previous)) = self.wait {
                let remaining = previous.saturating_sub(start.elapsed()).max(delay);
                self.wait = Some((Instant::now(), remaining));
                return Some(remaining);
            }
        }
        if self.failures >= 5 {
            return None;
        }
        let delay = Duration::from_secs(2 << self.failures).max(delay);
        self.failures += 1;
        let reduced = (self.limit(task) / 2).max(1);
        self.target = reduced;
        self.recovery = Some(reduced);
        self.wait = Some((Instant::now(), delay));
        self.analysis.limited = true;
        self.analysis.reason = format!(
            "暫時中斷或限流，等待 {} 秒後第 {} 次重試",
            delay.as_secs().max(1),
            self.failures
        );
        self.next_probe = None;
        self.best_speed = 0.0;
        self.low_gain_samples = 0;
        Some(delay)
    }

    // Sample complete, independently validated transfers only. The concurrency
    // observed at the server can be smaller than the requested batch size.
    pub fn observe(&mut self, mode: DownloadMode, concurrent: usize, bps: f64) {
        if self.waiting() || concurrent == 0 || !bps.is_finite() || bps <= 0.0 {
            return;
        }
        self.failures = 0;
        self.wait = None;
        if let Some(limit) = self.recovery {
            let next = limit.saturating_mul(2);
            self.recovery = (next < u16::MAX as usize).then_some(next);
        }
        let a = &mut self.analysis;
        a.verified = a.verified.max(concurrent);
        a.peak_bps = a.peak_bps.max(bps);
        if concurrent == 1 && a.single_bps.is_none() {
            a.single_bps = Some(bps);
        }
        let previous = self.best_speed;
        if self.best_speed == 0.0
            || bps >= self.best_speed * 1.05
            || (concurrent < a.recommended && bps >= self.best_speed / 1.05)
        {
            self.best_speed = bps;
            a.recommended = concurrent;
        }
        if matches!(mode, DownloadMode::Fixed | DownloadMode::Legacy) {
            a.reason = "依指定數量及可用資源下載".into();
            return;
        }
        if mode == DownloadMode::Capped
            && concurrent < self.target.max(1)
            && a.recommended == concurrent
        {
            a.reason = "已達設定上限或剩餘分段不足".into();
            return;
        }
        if concurrent < self.target.max(1) {
            // A server can serialize requests without returning an error.
            // Recheck before reducing the target to the observed overlap.
            self.low_gain_samples += 1;
            if self.low_gain_samples >= 2 {
                self.target = concurrent;
                self.low_gain_samples = 0;
                self.next_probe = Some(Instant::now() + Duration::from_secs(15));
                a.reason = "未能達到指定並行數，稍後重新評估".into();
            }
            return;
        }
        if let Some(deadline) = self.next_probe {
            if Instant::now() < deadline {
                return;
            }
            self.next_probe = None;
            self.best_speed = bps;
            a.recommended = concurrent;
            self.target = (concurrent + 1).min(u16::MAX as usize);
            a.reason = "重新評估可用頻寬".into();
        } else if concurrent > a.recommended {
            self.low_gain_samples += 1;
            if self.low_gain_samples < 2 {
                a.reason = "加速未達 5%，再取樣確認".into();
                return;
            }
            self.low_gain_samples = 0;
            self.target = a.recommended.max(1);
            self.next_probe = Some(Instant::now() + Duration::from_secs(15));
            a.reason = "增加並行數後收益不足，保留較少傳輸".into();
        } else {
            self.low_gain_samples = 0;
            let step = if previous > 0.0 && bps < previous * 1.25 {
                1
            } else {
                concurrent
            };
            self.target = (concurrent + step).min(u16::MAX as usize);
            a.reason = "測試更多並行傳輸的收益".into();
        }
    }
}

impl Engine {
    pub(super) fn retry_transfer(&mut self, id: TaskId, outcome: &CurlOutcome) -> bool {
        let status = curl::parse_last_http_status(&outcome.headers);
        if !(matches!(status, Some(429 | 503))
            || matches!(outcome.exit_code, 6 | 7 | 18 | 28 | 52 | 55 | 56 | 92)
                && !matches!(status, Some(401 | 403 | 407)))
        {
            return false;
        }
        let Some(idx) = self.task_index(id) else {
            return false;
        };
        let task = &self.tasks[idx];
        let c = self.controls.entry(id).or_default();
        let delay = retry_delay(&outcome.headers);
        let waiting = c.throttle(task, delay);
        if matches!(status, Some(429 | 503)) {
            let key = site_key(task);
            let remaining = self
                .cooldowns
                .get(&key)
                .map_or(Duration::ZERO, |(start, d)| {
                    d.saturating_sub(start.elapsed())
                });
            self.cooldowns.insert(
                key,
                (Instant::now(), remaining.max(waiting.unwrap_or(delay))),
            );
        }
        if waiting.is_none() {
            self.fail_task(
                id,
                task_error(
                    ErrorKind::Network,
                    "自動重試已達上限",
                    "連續五次重試失敗，已保留進度",
                    "手動恢復",
                ),
            );
        } else {
            self.queue_work(id);
            self.publish_snapshot();
        }
        true
    }
}

pub(super) fn site_key(task: &DownloadTask) -> String {
    let url = task.effective_url.as_deref().unwrap_or(&task.original_url);
    let origin = url::Url::parse(url)
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_default();
    let proxy = &task.proxy;
    let route = if proxy.enabled {
        format!(
            "{}://{}:{}",
            proxy.protocol.scheme(),
            proxy.host.to_lowercase(),
            proxy.port
        )
    } else {
        String::from("direct")
    };
    curl::sha256_hex(format!("{origin}\n{route}").as_bytes())
}

impl Engine {
    fn target_for(&self, task: &DownloadTask) -> usize {
        if task.status == TaskStatus::Probing || task.actual_segments <= 1 {
            return 1;
        }
        let target = self
            .controls
            .get(&task.id)
            .map_or_else(|| Control::default().limit(task), |c| c.limit(task));
        if task.mode == DownloadMode::Legacy {
            target.min(usize::from(self.settings.max_curl_processes.max(1)))
        } else {
            target
        }
    }

    pub(super) fn allowance(&self, task: &DownloadTask, slots: usize) -> usize {
        let key = site_key(task);
        if self
            .cooldowns
            .get(&key)
            .is_some_and(|(start, duration)| start.elapsed() < *duration)
        {
            return 0;
        }
        let current = self.in_flight(task.id);
        let target = self.target_for(task);
        let mut capacity = target;
        let mut used = current;
        let mut ready = 1;
        let mut observed_cap = None;
        let weight = |t: &DownloadTask| {
            let speedup = self
                .controls
                .get(&t.id)
                .and_then(|c| c.analysis.single_bps.map(|single| c.best_speed / single))
                .unwrap_or(1.0);
            let large = t.total_size.is_some_and(|n| n >= 32 * 1024 * 1024);
            1 + usize::from(large) + usize::from(speedup >= 1.5)
        };
        let mut total_weight = weight(task);
        let mut reserve = 0;
        let smart = matches!(task.mode, DownloadMode::Smart | DownloadMode::Capped);
        for other in &self.tasks {
            if other.id == task.id
                || !matches!(other.status, TaskStatus::Downloading | TaskStatus::Probing)
            {
                continue;
            }
            let active = self.in_flight(other.id);
            let same_site = site_key(other) == key;
            if same_site {
                used += active;
            }
            let control = self.controls.get(&other.id);
            if control.is_some_and(Control::waiting) {
                continue;
            }
            if active == 0 {
                reserve += 1;
            }
            if !same_site {
                continue;
            }
            if smart
                && let Some(c) = control
                && c.next_probe.is_some_and(|until| Instant::now() < until)
            {
                observed_cap = Some(c.analysis.recommended.max(1));
            }
            capacity = capacity.max(self.target_for(other));
            if active == 0 {
                ready += 1;
                total_weight += weight(other);
            }
        }
        if let Some(cap) = observed_cap {
            capacity = capacity.min(cap);
        }
        let free = capacity
            .saturating_sub(used)
            .min(slots.saturating_sub(reserve).max(1));
        if free == 0 {
            return 0;
        }
        let share = 1 + free.saturating_sub(ready) * weight(task) / total_weight;
        target.saturating_sub(current).min(share)
    }
}
