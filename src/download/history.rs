use super::*;
use serde::{Deserialize, Serialize};

const WEEK_MS: u64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    domain: String,
    single: f64,
    refused: bool,
    refused_at: u64,
    last_limit: u64,
    limited_at: usize,
    request_rate: usize,
    at: u64,
    recommended: usize,
    bps: f64,
    limited: bool,
}

fn network_id() -> Option<String> {
    use windows_sys::Win32::NetworkManagement::IpHelper::GetIpAddrTable;
    // The IPv4 table is DWORD aligned. Only hash the initialized buffer,
    // never persist interface addresses or start any network probe.
    let mut size = 0;
    unsafe { GetIpAddrTable(std::ptr::null_mut(), &mut size, 1) };
    if size == 0 {
        return None;
    }
    let mut buffer = vec![0u32; (size as usize).div_ceil(4)];
    // SAFETY: size was provided by the OS, the buffer is aligned and large
    // enough. An adapter change during the call simply skips cache reuse.
    if unsafe { GetIpAddrTable(buffer.as_mut_ptr().cast(), &mut size, 1) } != 0 {
        return None;
    }
    Some(curl::sha256_hex(
        &buffer
            .iter()
            .flat_map(|n| n.to_le_bytes())
            .collect::<Vec<_>>(),
    ))
}

pub(super) struct History {
    path: PathBuf,
    entries: HashMap<String, Record>,
}

impl History {
    pub fn load(state: &Path) -> Self {
        let path = state.with_file_name("speed-history.json");
        let entries = fs::read(&path)
            .ok()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default();
        let mut history = Self { path, entries };
        let previous = history.entries.len();
        history.prune();
        if history.entries.len() != previous {
            let _ = history.save();
        }
        history
    }

    fn prune(&mut self) {
        self.prune_at(current_unix_ms());
    }

    fn prune_at(&mut self, now: u64) {
        self.entries.retain(|_, r| {
            if now.saturating_sub(if r.last_limit == 0 {
                r.at
            } else {
                r.last_limit
            }) >= WEEK_MS
            {
                r.limited = false;
            }
            if now.saturating_sub(r.refused_at) >= WEEK_MS {
                r.refused = false;
            }
            now.checked_sub(r.at).is_some_and(|age| age < WEEK_MS)
                && (1..=65535).contains(&r.recommended)
        });
    }

    fn save(&self) -> io::Result<()> {
        if self.entries.is_empty() {
            return match fs::remove_file(&self.path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            };
        }
        fs::write(&self.path, serde_json::to_vec(&self.entries)?)
    }

    pub fn clear(&mut self) -> io::Result<()> {
        self.entries.clear();
        self.save()
    }
}

impl Engine {
    fn history_key(&self, task: &DownloadTask) -> Option<String> {
        if self
            .runtime_contexts
            .get(&task.id)
            .is_some_and(RequestContext::incognito)
        {
            return None;
        }
        Some(curl::sha256_hex(
            format!("{}:{}", adaptive::route_key(task), network_id()?).as_bytes(),
        ))
    }

    pub(super) fn seed_history(&mut self, id: TaskId) {
        let Some(task) = self.task(id) else { return };
        let key = self.history_key(task);
        let c = self.controls.entry(id).or_default();
        if c.history_key.is_some() && c.history_key != key {
            let requests = c.analysis.requests;
            let proxy = c.analysis.proxy_status;
            let (refreshed, rechecked) = (c.refreshed, c.rechecked);
            *c = Control::default();
            c.refreshed = refreshed;
            c.rechecked = rechecked;
            if rechecked {
                c.recovery = Some(1);
            }
            c.analysis.requests = requests;
            c.analysis.proxy_status = proxy;
        }
        c.history_key = key;
        self.history.prune();
        if c.target == 0
            && let Some(record) = c
                .history_key
                .as_ref()
                .and_then(|k| self.history.entries.get(k))
        {
            c.previous_peak = record.bps;
            c.avoid_split = record.limited || record.refused;
            c.target = 1;
            if record.limited {
                c.recovery = Some(1);
            }
            c.analysis.reason = "參考最近七日的網站測速歷史".into();
        }
    }

    pub(super) fn note_restriction(&mut self, id: TaskId, refused: bool) {
        let Some(task) = self.task(id) else { return };
        let Some(key) = self.history_key(task) else {
            return;
        };
        let domain =
            crate::model::domain_for(task.effective_url.as_deref().unwrap_or(&task.original_url))
                .unwrap_or_default();
        let count = self.in_flight(id).max(1);
        let rate = self
            .windows
            .get(&adaptive::site_key(task))
            .map_or(0, sites::Window::rate);
        let now = current_unix_ms();
        self.history.prune();
        let r = self.history.entries.entry(key).or_default();
        r.domain = domain;
        r.at = now;
        r.recommended = r.recommended.max(1);
        if refused {
            r.refused = true;
            r.refused_at = now
        } else {
            r.limited = true;
            r.last_limit = now;
            r.limited_at = self
                .controls
                .get(&id)
                .map_or(count, |c| c.dispatched.max(count));
            r.request_rate = rate;
        }
        self.persist_history();
    }

    pub(super) fn save_history(&mut self, id: TaskId) {
        let Some(c) = self.controls.get(&id) else {
            return;
        };
        let Some(key) = &c.history_key else { return };
        let Some(t) = self.task(id) else { return };
        if c.analysis.recommended == 0 || self.history_key(t).as_ref() != Some(key) {
            return;
        }
        let domain =
            crate::model::domain_for(t.effective_url.as_deref().unwrap_or(&t.original_url))
                .unwrap_or_default();
        self.history.prune();
        let r = self.history.entries.entry(key.clone()).or_default();
        r.domain = domain;
        r.at = current_unix_ms();
        r.recommended = c.analysis.recommended;
        r.bps = c.analysis.peak_bps;
        r.single = c.analysis.single_bps.unwrap_or(r.single);
        if r.at.saturating_sub(r.last_limit) >= WEEK_MS {
            r.limited = false;
        }
        self.persist_history();
    }

    fn persist_history(&self) {
        if self.history.save().is_err() {
            let _ = self
                .events
                .send(EngineEvent::Fatal("無法儲存測速歷史".into()));
        }
    }
    pub(super) fn history_rows(&mut self) -> Vec<String> {
        self.history.prune();
        let mut rows = self
            .history
            .entries
            .values()
            .map(|r| {
                format!(
                    "{}　建議 {} 路　單線 {:.2}／總速 {:.2} MiB/s{}{}",
                    r.domain,
                    r.recommended,
                    r.single / 1048576.0,
                    r.bps / 1048576.0,
                    if r.limited {
                        format!(
                            "　曾限流（{} 路，每秒 {} 次）",
                            r.limited_at, r.request_rate
                        )
                    } else {
                        String::new()
                    },
                    if r.refused { "　曾拒絕分段" } else { "" }
                )
            })
            .collect::<Vec<_>>();
        rows.sort();
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_is_exactly_seven_days_and_future_records_are_ignored() {
        let mut history = History {
            path: PathBuf::new(),
            entries: HashMap::new(),
        };
        for at in [0, 1, WEEK_MS + 1] {
            history.entries.insert(
                at.to_string(),
                Record {
                    at,
                    recommended: 2,
                    bps: 1000.0,
                    limited: false,
                    ..Default::default()
                },
            );
        }
        history.prune_at(WEEK_MS);
        assert_eq!(history.entries.len(), 1);
        assert!(history.entries.contains_key("1"));
    }

    #[test]
    fn site_key_separates_origin_and_proxy_but_ignores_path_and_credentials() {
        let key = |url: &str, proxy: bool| {
            let mut t = DownloadTask::new(1, url, "file".into(), PathBuf::new());
            t.proxy.enabled = proxy;
            t.proxy.host = "localhost".into();
            adaptive::route_key(&t)
        };
        let direct = key("https://example.org/path?sig=test", false);
        assert_eq!(direct, key("https://EXAMPLE.org:443/other", false));
        assert_ne!(direct, key("http://example.org/", false));
        assert_ne!(direct, key("https://example.org:444/", false));
        assert_ne!(direct, key("https://example.net/", false));
        assert_ne!(direct, key("https://example.org/", true));
    }
}
