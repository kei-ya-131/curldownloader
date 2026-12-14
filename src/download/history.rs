use super::*;
use serde::{Deserialize, Serialize};

const WEEK_MS: u64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Serialize, Deserialize)]
struct Record {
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
            format!("{}:{}", adaptive::site_key(task), network_id()?).as_bytes(),
        ))
    }

    pub(super) fn seed_history(&mut self, id: TaskId) {
        let Some(task) = self.task(id) else { return };
        let key = self.history_key(task);
        let c = self.controls.entry(id).or_default();
        if c.history_key != key {
            *c = Control::default();
        }
        c.history_key = key;
        self.history.prune();
        if c.target == 0
            && let Some(record) = c
                .history_key
                .as_ref()
                .and_then(|k| self.history.entries.get(k))
        {
            c.target = if record.limited {
                1
            } else {
                record.recommended
            };
            c.analysis.reason = "參考最近七日的網站測速歷史".into();
        }
    }

    pub(super) fn save_history(&mut self, id: TaskId) {
        let Some(c) = self.controls.get(&id) else {
            return;
        };
        let Some(key) = &c.history_key else { return };
        let Some(task) = self.task(id) else { return };
        if task.actual_segments <= 1
            || c.analysis.recommended == 0
            || self.history_key(task).as_ref() != Some(key)
        {
            return;
        }
        self.history.prune();
        self.history.entries.insert(
            key.clone(),
            Record {
                at: current_unix_ms(),
                recommended: c.analysis.recommended,
                bps: c.best_speed,
                limited: c.analysis.limited,
            },
        );
        if self.history.save().is_err() {
            let _ = self
                .events
                .send(EngineEvent::Fatal("無法儲存測速歷史，下載已完成".into()));
        }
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
            adaptive::site_key(&t)
        };
        let direct = key("https://example.org/path?sig=test", false);
        assert_eq!(direct, key("https://EXAMPLE.org:443/other", false));
        assert_ne!(direct, key("http://example.org/", false));
        assert_ne!(direct, key("https://example.org:444/", false));
        assert_ne!(direct, key("https://example.net/", false));
        assert_ne!(direct, key("https://example.org/", true));
    }
}
