use super::*;

pub(super) fn reliable(task: &DownloadTask) -> bool {
    task.etag.as_deref().is_some_and(|t| !t.starts_with("W/")) || task.last_modified.is_some()
}

impl Engine {
    pub(super) fn rollback_payload(&mut self, job: &ActiveJob) {
        if let Some(task) = self.task_mut(job.task_id) {
            let path = storage::task_work_dir(task).join("payload.part");
            if let Ok(f) = OpenOptions::new().write(true).open(path) {
                if f.metadata()
                    .is_ok_and(|m| m.len() > job.initial_payload_bytes)
                    && f.set_len(job.initial_payload_bytes).is_err()
                {
                    task.confirmation = true;
                }
            }
            if let Some(s) = task.segments.first_mut() {
                s.downloaded = job.initial_payload_bytes;
            }
        }
    }

    pub(super) fn cleanup_if_empty(&mut self, id: TaskId) {
        if self
            .task(id)
            .is_some_and(|t| t.retained == 0 && t.segments.iter().all(|s| s.downloaded == 0))
            && !self.task_has_active(id)
        {
            self.discard_task_parts(id);
        }
    }

    pub(super) fn recheck_source(&mut self, id: TaskId) {
        let control = self.controls.entry(id).or_default();
        if control.rechecked {
            self.fail_task(
                id,
                task_error(
                    ErrorKind::SourceChanged,
                    "來源無法安全續傳",
                    "重新核對後仍未收到預期範圍，已保留有效資料",
                    "確認是否從頭下載",
                ),
            );
            return;
        }
        control.rechecked = true;
        control.recovery = Some(1);
        control.analysis.reason = "重新核對來源及續傳能力".into();
        self.stop_task_jobs(id);
        self.queue.retain(|v| *v != id);
        if let Some(t) = self.task_mut(id) {
            t.status = TaskStatus::Paused;
            t.recheck = true;
        }
        self.pending_start.insert(id);
        let _ = self.persist();
    }

    pub(super) fn verify_probe(&mut self, id: TaskId, meta: &curl::ProbeMetadata) -> bool {
        let Some(t) = self.task(id) else { return false };
        if !t.recheck {
            return true;
        }
        let same = t.total_size == meta.total_size
            && t.total_size.is_some()
            && reliable(t)
            && t.etag
                .as_ref()
                .is_none_or(|v| Some(v) == meta.etag.as_ref())
            && t.last_modified
                .as_ref()
                .is_none_or(|v| Some(v) == meta.last_modified.as_ref());
        let has_data = t.segments.iter().any(|s| s.downloaded > 0);
        if !same || (has_data && meta.range_support != RangeSupport::Supported) {
            self.fail_task(
                id,
                task_error(
                    ErrorKind::SourceChanged,
                    "未能確認同一版本可續傳",
                    "來源版本或範圍不符，已保留有效資料",
                    "確認是否從頭下載",
                ),
            );
            return false;
        }
        if let Some(t) = self.task_mut(id) {
            t.recheck = false;
            if !has_data && meta.range_support != RangeSupport::Supported {
                t.segments.clear();
                t.actual_segments = 1;
            }
        }
        true
    }

    pub(super) fn confirm_restart(&mut self, id: TaskId) {
        if self.task_has_active(id) || self.shutting_down {
            return;
        }
        let Some(t) = self.task_mut(id) else { return };
        if !t.confirmation || !matches!(t.status, TaskStatus::Failed | TaskStatus::Paused) {
            return;
        }
        let Some(next) = t.generation.checked_add(1) else {
            return;
        };
        let before = t.clone();
        t.generation = next;
        if storage::task_work_dir(t).exists() {
            *t = before;
            return;
        }
        t.retained = t
            .retained
            .saturating_add(t.segments.iter().map(|s| s.downloaded).sum());
        t.traffic.retained_ranges.extend(
            t.segments
                .iter()
                .filter(|s| s.downloaded > 0)
                .map(|s| (s.start, s.start.saturating_add(s.downloaded))),
        );
        t.traffic.retained_ranges.sort_unstable();
        t.traffic.retained_ranges.dedup_by(|next, prev| {
            if next.0 <= prev.1 {
                prev.1 = prev.1.max(next.1);
                true
            } else {
                false
            }
        });
        t.confirmation = false;
        t.recheck = false;
        t.segments.clear();
        t.actual_segments = 1;
        t.total_size = None;
        t.effective_url = None;
        t.last_modified = None;
        t.etag = None;
        t.range_support = RangeSupport::Unknown;
        t.last_error = None;
        t.status = TaskStatus::Queued;
        if self.persist().is_err() {
            if let Some(t) = self.task_mut(id) {
                *t = before
            }
            return;
        }
        self.controls.remove(&id);
        self.request_start(id)
    }
}
