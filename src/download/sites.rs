use super::*;

/// One admission window for all requests to the same HTTP origin. Count
/// transfers, not curl child processes (a batch can contain many requests).
#[derive(Default)]
pub(super) struct Window {
    starts: VecDeque<Instant>,
    successes: usize,
    pub(super) stable_lanes: usize,
    last_stall: Option<Instant>,
    since: Option<Instant>,
    pub(super) restricted: bool,
}

impl Window {
    pub(super) fn reconnecting(&self) -> bool {
        self.last_stall
            .is_some_and(|t| t.elapsed() < Duration::from_secs(15))
    }

    pub(super) fn available(&mut self, now: Instant, manual: Option<u16>) -> usize {
        while self
            .starts
            .front()
            .is_some_and(|at| now.duration_since(*at) >= Duration::from_millis(60050))
        {
            self.starts.pop_front();
        }
        let second = self
            .starts
            .iter()
            .rev()
            .take_while(|at| now.duration_since(**at) < Duration::from_millis(1050))
            .count();
        let stable = self
            .since
            .map_or(0, |t| now.duration_since(t).as_secs() as usize);
        let factor = if self.restricted {
            1
        } else {
            (1usize << (self.successes / 8).min(stable / 4).min(8)).max(self.stable_lanes)
        };
        let rate = if self.restricted || self.reconnecting() {
            1
        } else {
            2 * factor
        };
        let minute = if self.restricted { 15 } else { 30 * factor };
        rate.min(manual.map_or(usize::MAX, usize::from))
            .saturating_sub(second)
            .min(minute.saturating_sub(self.starts.len()))
    }
    pub(super) fn manual_available(&mut self, limit: u16) -> usize {
        while self
            .starts
            .front()
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(1050))
        {
            self.starts.pop_front();
        }
        usize::from(limit).saturating_sub(self.starts.len())
    }

    pub(super) fn rate(&self) -> usize {
        self.starts
            .iter()
            .rev()
            .take_while(|t| t.elapsed() < Duration::from_secs(1))
            .count()
    }
    pub(super) fn admit(&mut self, n: usize) {
        self.starts.extend(std::iter::repeat_n(Instant::now(), n));
    }
    pub(super) fn success(&mut self) {
        self.since.get_or_insert_with(Instant::now);
        self.successes = self.successes.saturating_add(1);
    }
}

impl Engine {
    pub(super) fn redirected(&mut self, id: TaskId, headers: &str) -> bool {
        if !matches!(
            curl::parse_last_http_status(headers),
            Some(301 | 302 | 303 | 307 | 308)
        ) {
            return false;
        }
        let Some(task) = self.task(id) else {
            return true;
        };
        let base = task.effective_url.as_deref().unwrap_or(&task.original_url);
        let location = headers.lines().rev().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case("location").then(|| v.trim())
        });
        let dest = url::Url::parse(base).ok().and_then(|u| {
            let next = u.join(location?).ok()?;
            (matches!(next.scheme(), "http" | "https")
                && !(u.scheme() == "https" && next.scheme() == "http")
                && next.username().is_empty()
                && next.password().is_none())
            .then_some(next)
        });
        let control = self.controls.entry(id).or_default();
        control.redirects += 1;
        let Some(next) = dest.filter(|_| control.redirects <= 10) else {
            self.fail_task(
                id,
                task_error(
                    ErrorKind::Http,
                    "無法安全跟隨下載連結",
                    "跳轉無效或次數過多",
                    "檢查來源",
                ),
            );
            return true;
        };
        if self.runtime_contexts.get(&id).is_some_and(|r| {
            url::Url::parse(r.final_url()).is_ok_and(|u| u.origin() != next.origin())
        }) {
            if !self.mark_firefox_authorization_required(id, "HTTP/1.1 403 Forbidden\r\n\r\n") {
                self.fail_task(
                    id,
                    task_error(
                        ErrorKind::Http,
                        "跨站跳轉需要確認來源",
                        "沒有向新站轉交授權資料",
                        "在 Firefox 重新取得連結",
                    ),
                );
            }
            return true;
        }
        if let Some(task) = self.task_mut(id) {
            task.effective_url = Some(next.to_string());
        }
        self.queue_work(id);
        true
    }
}

pub(super) fn deadlines(state: &Path) -> HashMap<String, u64> {
    fs::read(state.with_file_name("site-deadlines.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

impl Engine {
    pub(super) fn check_stalls(&mut self) {
        for c in self.controls.values_mut() {
            c.analysis.stalled = false;
        }
        for job in self.active.values_mut() {
            if job.stop || job.timeout || !matches!(job.kind, JobKind::Single | JobKind::Segment) {
                continue;
            }
            let Some(t) = self
                .tasks
                .iter()
                .find(|t| t.id == job.task_id && t.status == TaskStatus::Downloading)
            else {
                continue;
            };
            for part in t
                .segments
                .iter()
                .filter(|s| job.segment == Some(s.index) || job.batch.contains(&s.index))
            {
                if t.total_size.is_some() && part.downloaded == part.end - part.start + 1 {
                    continue;
                }
                let entry = job
                    .progress
                    .entry(part.index)
                    .or_insert((job.initial_payload_bytes, job.started_at));
                if part.downloaded > entry.0 {
                    *entry = (part.downloaded, Instant::now());
                    continue;
                }
                if entry.1.elapsed() >= Duration::from_secs(30) {
                    self.controls.entry(t.id).or_default().analysis.stalled = true;
                    if entry.1.elapsed() >= Duration::from_secs(60) {
                        self.windows
                            .entry(adaptive::site_key(t))
                            .or_default()
                            .last_stall = Some(Instant::now());
                        job.timeout = true
                    }
                }
            }
        }
    }
}

pub(super) fn host_key(input: &str) -> Option<String> {
    let name = input.trim().trim_end_matches('.');
    if name.is_empty()
        || name.len() > 253
        || name.contains(['/', '\\', '?', '#', '@', '%'])
        || name.chars().any(char::is_whitespace)
    {
        return None;
    }
    url::Host::parse(name).ok().map(|h| h.to_string())
}

fn valid(rule: SiteRule) -> bool {
    rule.mode != DownloadMode::Legacy && rule.limit != 0 && rule.per_second != Some(0)
}

pub(super) fn load_rules(state: &Path) -> SiteRules {
    let mut rules: SiteRules = fs::read(state.with_file_name("site-rules.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    rules.retain(|h, r| host_key(h).as_ref() == Some(h) && valid(*r));
    rules
}

fn applicable(
    rules: &SiteRules,
    t: &DownloadTask,
    context: Option<&RequestContext>,
) -> [Option<SiteRule>; 2] {
    let lookup = |url: &str| rules.get(domain_for(url)?.trim_end_matches('.')).copied();
    let initial = context.map_or(t.original_url.as_str(), RequestContext::initial_url);
    let current = t.effective_url.as_deref().unwrap_or(&t.original_url);
    let original = domain_for(initial);
    let destination = domain_for(current);
    [
        lookup(initial),
        if original != destination {
            lookup(current)
        } else {
            None
        },
    ]
}

fn cap(r: SiteRule) -> u16 {
    match r.mode {
        DownloadMode::Single => 1,
        DownloadMode::Capped | DownloadMode::Fixed => r.limit,
        _ => u16::MAX,
    }
}

pub(super) fn combine(first: Option<SiteRule>, last: Option<SiteRule>) -> Option<SiteRule> {
    let mut rule = first.or(last)?;
    if let Some(other) = last {
        if cap(other) < cap(rule) {
            rule.mode = if cap(other) == 1 {
                DownloadMode::Single
            } else if other.mode == DownloadMode::Fixed && rule.mode == DownloadMode::Fixed {
                DownloadMode::Fixed
            } else {
                DownloadMode::Capped
            };
            rule.limit = cap(other);
        }
        rule.per_second = rule.per_second.into_iter().chain(other.per_second).min();
    }
    if rule.mode == DownloadMode::Single {
        rule.limit = 1;
    }
    Some(rule)
}

pub(super) fn limits(
    rules: &SiteRules,
    t: &DownloadTask,
    context: Option<&RequestContext>,
) -> (usize, Option<u16>) {
    let [original, destination] = applicable(rules, t, context);
    let combined = combine(original, destination);
    // A one-off choice replaces the initial preference. On a redirect
    // with rules at both ends the stricter ceiling still applies.
    let limit = if t.explicit_mode && destination.is_none() {
        None
    } else {
        combined.map(cap)
    };
    (
        limit.map_or(usize::MAX, usize::from),
        combined.and_then(|r| r.per_second),
    )
}

pub(super) fn inherit(rules: &SiteRules, t: &mut DownloadTask, context: Option<&RequestContext>) {
    if t.explicit_mode || !t.segments.is_empty() {
        return;
    }
    let [first, last] = applicable(rules, t, context);
    if let Some(rule) = combine(first, last) {
        t.mode = rule.mode;
        t.requested_segments = rule.limit;
    } else if t.origin == TaskOrigin::Gui {
        t.mode = DownloadMode::Smart;
    }
}

impl Engine {
    pub(super) fn site_limits(&self, t: &DownloadTask) -> (usize, Option<u16>) {
        limits(&self.rules, t, self.runtime_contexts.get(&t.id))
    }
    pub(super) fn manual_rates(&self, t: &DownloadTask) -> Vec<(String, u16)> {
        let entry = self
            .runtime_contexts
            .get(&t.id)
            .map_or(t.original_url.as_str(), RequestContext::initial_url);
        let current = t.effective_url.as_deref().unwrap_or(&t.original_url);
        let mut result = Vec::new();
        for url in [entry, current] {
            if let Some(host) = domain_for(url)
                && let Some(n) = self
                    .rules
                    .get(host.trim_end_matches('.'))
                    .and_then(|r| r.per_second)
            {
                let pair = (format!("domain:{}", host.trim_end_matches('.')), n);
                if !result.contains(&pair) {
                    result.push(pair);
                }
            }
        }
        result
    }
    pub(super) fn site_description(&self, t: &DownloadTask) -> String {
        let [first, last] = applicable(&self.rules, t, self.runtime_contexts.get(&t.id));
        let source = if last.is_some() && first.is_some() {
            "原站及下載站取較嚴限制"
        } else if last.is_some() {
            "下載站規則"
        } else if t.explicit_mode {
            "本次指定"
        } else if first.is_some() {
            "網站規則"
        } else {
            "預設模式"
        };
        let (limit, rate) = self.site_limits(t);
        let cap = self
            .controls
            .get(&t.id)
            .map_or(limit, |c| limit.min(c.limit(t)));
        let cap = if t.actual_segments <= 1 {
            1
        } else {
            cap.min(self.transfer_budget())
        };
        let rate = rate.map_or_else(|| "自動調節頻率".to_owned(), |n| format!("每秒上限 {n} 次"));
        format!("{source}　目前上限 {cap} 路　{rate}")
    }

    pub(super) fn set_rule(&mut self, host: &str, rule: Option<SiteRule>) -> Result<(), String> {
        let key = host_key(host).ok_or("只輸入網域或 IP 位址，不含通訊協定、埠號或路徑")?;
        let mut rules = self.rules.clone();
        if let Some(value) = rule {
            if !valid(value) {
                return Err("請檢查下載模式及上限".into());
            }
            rules.insert(key, value);
        } else {
            rules.remove(&key);
        }
        storage::save_json(&self.state_path.with_file_name("site-rules.json"), &rules)
            .map_err(|_| "網站規則儲存失敗")?;
        self.rules = rules;
        for t in &mut self.tasks {
            if t.status == TaskStatus::Queued {
                inherit(&self.rules, t, self.runtime_contexts.get(&t.id));
            }
        }
        self.publish_snapshot();
        Ok(())
    }
}
