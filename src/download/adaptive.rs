use super::*;
use std::time::SystemTime;

pub(super) const BACKOFF: [u64; 8] = [2, 4, 8, 16, 32, 120, 300, 900];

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
    pub last_raise: Option<Instant>,
    pub previous_peak: f64,
    pub sample: Option<(Instant, u64, usize)>,
    pub attempted: bool,
    pub rechecked: bool,
    pub refreshed: bool,
    pub dispatched: usize,
    pub avoid_split: bool,
    pub redirects: usize,
    pub rate_wait: bool,
    pub tail_split: bool,
    pub history_key: Option<String>,
    pub target: usize,
    pub failures: usize,
    pub strikes: usize,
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
            DownloadMode::Single => 1,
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
        if self.failures >= BACKOFF.len() {
            return None;
        }
        let delay = Duration::from_secs(BACKOFF[self.failures]).max(delay);
        self.failures += 1;
        let reduced = (self.limit(task) / 2).max(1);
        self.target = reduced;
        self.recovery = Some(reduced);
        self.wait = Some((Instant::now(), delay));
        self.analysis.retries = self.failures;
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

    // The observed overlap may be smaller than the requested batch size.
    pub fn observe(&mut self, mode: DownloadMode, concurrent: usize, bps: f64) {
        if self.waiting() || concurrent == 0 || !bps.is_finite() || bps <= 0.0 {
            return;
        }
        self.failures = 0;
        self.wait = None;
        if !self.analysis.limited
            && !self.rechecked
            && let Some(limit) = self.recovery
        {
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
            || bps * 10.0 >= self.best_speed * 11.0
            || (concurrent < a.recommended && bps * 11.0 >= self.best_speed * 10.0)
        {
            self.best_speed = bps;
            a.recommended = concurrent;
        }
        if self.rechecked || a.limited {
            a.reason = "來源受限，保留較低並行數".into();
            return;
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
        if self
            .last_raise
            .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
        {
            return;
        }
        if let Some(deadline) = self.next_probe {
            if Instant::now() < deadline {
                return;
            }
            self.next_probe = None;
            self.best_speed = bps;
            a.recommended = concurrent;
            self.last_raise = Some(Instant::now());
            self.target = (concurrent + 1).min(u16::MAX as usize);
            a.reason = "重新評估可用頻寬".into();
        } else if concurrent > a.recommended {
            self.low_gain_samples += 1;
            if self.low_gain_samples < 2 {
                a.reason = "加速未達 10%，再取樣確認".into();
                return;
            }
            self.low_gain_samples = 0;
            self.target = a.recommended.max(1);
            self.next_probe = Some(Instant::now() + Duration::from_secs(15));
            a.reason = "增加並行數後收益不足，保留較少傳輸".into();
        } else {
            self.low_gain_samples = 0;
            let step = if previous == 0.0 || bps > previous * 1.5 {
                concurrent
            } else if bps >= previous * 1.25 {
                concurrent.div_ceil(2)
            } else {
                1
            };
            self.last_raise = Some(Instant::now());
            self.target = (concurrent + step).min(u16::MAX as usize);
            a.reason = "測試更多並行傳輸的收益".into();
        }
    }
}

impl Engine {
    pub(super) fn retry_transfer(&mut self, id: TaskId, outcome: &CurlOutcome) -> bool {
        let Some(task) = self.task(id) else {
            return false;
        };
        let proxy = task.proxy.enabled;
        let status = curl::parse_last_http_status(&outcome.headers);
        let a = &mut self.controls.entry(id).or_default().analysis;
        a.curl_code = Some(outcome.exit_code);
        a.source_status = status.filter(|code| *code != 407);
        if proxy && status == Some(407) {
            a.proxy_status = Some(407);
            self.stop_task_jobs(id);
            self.queue.retain(|n| *n != id);
            self.pending_start.remove(&id);
            if let Some(task) = self.task_mut(id) {
                task.proxy.password = None;
                task.proxy.requires_password = true;
                task.status = TaskStatus::NeedsProxyPassword;
            }
            let _ = self.persist();
            self.publish_snapshot();
            return true;
        }
        let c = self.controls.entry(id).or_default();
        c.redirects = 0;
        if matches!(status, Some(401 | 403 | 410))
            && !c.refreshed
            && !self.runtime_contexts.contains_key(&id)
            && self.tasks.iter().any(|t| {
                t.id == id
                    && t.effective_url
                        .as_ref()
                        .is_some_and(|url| url != &t.original_url)
                    && t.authorization == SourceAuthorization::Public
            })
        {
            c.refreshed = true;
            c.analysis.reason = "從原始入口重新取得連結並核對版本".into();
            self.stop_task_jobs(id);
            self.queue.retain(|n| *n != id);
            if let Some(t) = self.task_mut(id) {
                t.status = TaskStatus::Queued;
                t.effective_url = None;
                t.recheck = !t.segments.is_empty();
            }
            self.pending_start.insert(id);
            let _ = self.persist();
            return true;
        }
        if !(matches!(status, Some(429 | 503))
            || proxy && status.is_none() && matches!(outcome.exit_code, 5 | 35 | 97)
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
        let was_waiting = c.waiting();
        let waiting = c.throttle(task, delay);
        if matches!(status, Some(429 | 503)) {
            if !was_waiting {
                c.strikes += 1;
            }
            c.analysis.limited = true;
            let key = site_key(task);
            self.windows.entry(key.clone()).or_default().restricted = true;
            if !delay.is_zero()
                && !self
                    .runtime_contexts
                    .get(&id)
                    .is_some_and(RequestContext::incognito)
            {
                let now = current_unix_ms();
                self.deadlines.retain(|_, end| *end > now);
                let at = now.saturating_add(delay.as_millis().min(u64::MAX as u128) as u64);
                let end = self.deadlines.entry(key.clone()).or_default();
                *end = (*end).max(at);
                if storage::save_json(
                    &self.state_path.with_file_name("site-deadlines.json"),
                    &self.deadlines,
                )
                .is_err()
                {
                    let _ = self.events.send(EngineEvent::Fatal(
                        "未能保存網站等待期限，請勿提早重新啟動".into(),
                    ));
                }
            }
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
            self.note_restriction(id, false);
        }
        if waiting.is_none() {
            self.fail_task(
                id,
                task_error(
                    ErrorKind::Network,
                    "自動重試已達上限",
                    "連續八次重試失敗，已保留進度",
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

fn origin(task: &DownloadTask) -> String {
    let url = task.effective_url.as_deref().unwrap_or(&task.original_url);
    url::Url::parse(url)
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_default()
}
pub(super) fn site_key(task: &DownloadTask) -> String {
    curl::sha256_hex(origin(task).as_bytes())
}
pub(super) fn route_key(task: &DownloadTask) -> String {
    let origin = origin(task);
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
            .map_or_else(|| Control::default().limit(task), |c| c.limit(task))
            .min(self.site_limits(task).0);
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
        if self.windows.get(&key).is_some_and(|w| w.reconnecting()) {
            capacity = 1;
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gain_boundaries_use_the_smallest_beneficial_target() {
        for (bps, expected) in [
            (109.99, 4),
            (110.0, 5),
            (124.99, 5),
            (125.0, 6),
            (150.0, 6),
            (150.01, 8),
        ] {
            let mut c = Control {
                target: 4,
                best_speed: 100.0,
                ..Default::default()
            };
            c.analysis.recommended = 2;
            c.observe(DownloadMode::Smart, 4, bps);
            assert_eq!(c.target, expected, "bps={bps}");
            if bps < 110.0 {
                c.observe(DownloadMode::Smart, 4, bps);
                assert_eq!(c.target, 2);
            } else {
                c.observe(DownloadMode::Smart, expected, 300.0);
                assert_eq!(c.target, expected, "no second increase within five seconds");
            }
        }
    }
}
