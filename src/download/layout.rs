use super::*;

const MIN_CHUNK: u64 = 8 * 1024 * 1024;

/// Keep part identifiers stable: existing non-empty files are never renamed.
pub(super) fn compact(task: &mut DownloadTask) {
    if task.actual_segments <= 1
        || !(task.mode.single(task.requested_segments)
            || matches!(task.mode, DownloadMode::Smart | DownloadMode::Capped))
    {
        return;
    }
    let mut kept: Vec<SegmentState> = Vec::new();
    for seg in task.segments.drain(..) {
        if let Some(prev) = kept.last_mut()
            && prev.end.checked_add(1) == Some(seg.start)
            && prev.downloaded == 0
            && seg.downloaded == 0
            && prev.started_unix_ms.is_none()
            && seg.started_unix_ms.is_none()
        {
            prev.end = seg.end;
        } else {
            kept.push(seg)
        }
    }
    task.actual_segments = kept.len() as u32;
    task.segments = kept;
}

impl Engine {
    pub(super) fn check_live(&mut self) {
        for job in self.active.values_mut() {
            if job.stop
                || job.kind != JobKind::Single
                || job.started_at.elapsed() < Duration::from_secs(3)
            {
                continue;
            }
            let Some(t) = self
                .tasks
                .iter()
                .find(|t| t.id == job.task_id && t.status == TaskStatus::Downloading)
            else {
                continue;
            };
            let Some(size) = t.total_size else { continue };
            if super::sites::destination_limit(&self.rules, t, self.runtime_contexts.get(&t.id))
                == 1
            {
                continue;
            }
            let c = self.controls.entry(t.id).or_default();
            if c.attempted || t.mode.single(t.requested_segments) || t.mode == DownloadMode::Legacy
            {
                continue;
            }
            if t.range_support != RangeSupport::Supported
                || !recovery::reliable(t)
                || c.rechecked
                || c.analysis.limited
                || c.avoid_split
            {
                c.analysis.reason = "無法安全分段或網站受限，維持單線".into();
                continue;
            }
            let downloaded = t.segments[0].downloaded;
            let speed = downloaded.saturating_sub(job.initial_payload_bytes) as f64
                / job.started_at.elapsed().as_secs_f64();
            let remaining = size.saturating_sub(downloaded);
            if speed <= 0.0 {
                continue;
            }
            c.analysis.single_bps = Some(speed);
            c.analysis.peak_bps = c.analysis.peak_bps.max(speed);
            if remaining < 512 * 1024 || remaining as f64 <= speed * 10.0 {
                c.analysis.reason = "預計即將完成，維持單線".into();
                continue;
            }
            if c.previous_peak > 0.0 && speed >= 0.9 * c.previous_peak {
                c.analysis.reason = "單線已接近過往最高速度".into();
                continue;
            }
            let work = storage::task_work_dir(t);
            let headers = fs::read_to_string(work.join("headers-single.txt")).unwrap_or_default();
            if !payload_matches(t, job.initial_payload_bytes, &headers) {
                c.analysis.reason = "仍未能核對傳輸回應".into();
                continue;
            }
            // Link the file before stopping. If the volume cannot link, leave
            // the running download alone. Do not start writers until try_wait.
            c.attempted = true;
            if fs::hard_link(work.join("payload.part"), work.join("segment-0.part")).is_err() {
                c.analysis.reason = "無法安全交接部分檔，維持單線".into();
                continue;
            }
            job.split = true;
            job.stop = true;
        }
    }

    pub(super) fn handoff_single(&mut self, job: &ActiveJob, headers: &str) {
        let id = job.task_id;
        let Some(task) = self.task_mut(id) else {
            return;
        };
        let work = storage::task_work_dir(task);
        let size = task.total_size.unwrap_or(0);
        let offset = fs::metadata(work.join("payload.part")).map_or(0, |m| m.len());
        if offset == 0
            || offset >= size
            || !payload_matches(task, job.initial_payload_bytes, headers)
            || task.mode.single(task.requested_segments)
        {
            let _ = fs::remove_file(work.join("segment-0.part"));
            self.queue_work(id);
            return;
        }
        let bps = offset.saturating_sub(job.initial_payload_bytes) as f64
            / job.started_at.elapsed().as_secs_f64();
        let prefix = &mut task.segments[0];
        prefix.end = offset - 1;
        prefix.downloaded = offset;
        record_segment_completion(prefix, current_unix_ms());
        let left = size - offset;
        let chunk = (bps * 15.0) as u64;
        let initial = if task.mode == DownloadMode::Fixed {
            u64::from(task.requested_segments)
        } else {
            2
        };
        let count = (left / chunk.max(MIN_CHUNK))
            .max(initial)
            .min(65535)
            .min(left);
        for (start, end) in split_ranges(left, count as u32) {
            task.segments.push(SegmentState {
                index: task.segments.len() as u32,
                start: start + offset,
                end: end + offset,
                downloaded: 0,
                started_unix_ms: None,
                completed_unix_ms: None,
                active_millis: 0,
            });
        }
        task.actual_segments = task.segments.len() as u32;
        let c = self.controls.entry(id).or_default();
        c.analysis.single_bps = Some(bps);
        c.analysis.verified = 1;
        c.analysis.recommended = 1;
        c.best_speed = bps;
        c.target = 2;
        c.last_raise = Some(Instant::now());
        c.analysis.reason = "保留已下載資料，測試兩路下載".into();
        if self.persist().is_err() {
            self.fail_task(
                id,
                task_error(
                    ErrorKind::Disk,
                    "無法保存新分段",
                    "已保留部分檔",
                    "檢查磁碟",
                ),
            );
            return;
        }
        let _ = fs::remove_file(work.join("payload.part"));
        self.queue_work(id);
    }
}

impl Engine {
    // Compare complete sampling windows across all active curl processes.
    // Never treat one finished batch as the aggregate of overlapping batches.
    pub(super) fn sample_parallel(&mut self) {
        let mut pending = Vec::new();
        for t in &self.tasks {
            if t.status != TaskStatus::Downloading
                || t.actual_segments < 2
                || !matches!(t.mode, DownloadMode::Smart | DownloadMode::Capped)
            {
                continue;
            }
            let Some(c) = self.controls.get_mut(&t.id) else {
                continue;
            };
            if !c.attempted
                || c.waiting()
                || c.analysis.limited
                || c.rechecked
                || c.analysis.stalled
            {
                c.sample = None;
                continue;
            }
            let active = t
                .segments
                .iter()
                .filter(|s| s.downloaded > 0 && s.downloaded < s.end - s.start + 1)
                .collect::<Vec<_>>();
            let n = active.len();
            let total = t.segments.iter().map(|s| s.downloaded).sum::<u64>();
            let (at, previous, count) = *c.sample.get_or_insert((Instant::now(), total, n));
            if count != n || n == 0 || total < previous {
                c.sample = None;
                continue;
            }
            if at.elapsed() < Duration::from_secs(3)
                || c.last_raise
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
            {
                continue;
            }
            let work = storage::task_work_dir(t);
            let Some(size) = t.total_size else { continue };
            let validated = active.iter().all(|s| {
                let start = self
                    .active
                    .values()
                    .find(|j| {
                        j.task_id == t.id
                            && !j.stop
                            && (j.batch.contains(&s.index) || j.segment == Some(s.index))
                    })
                    .map(|j| j.response_range.map_or(s.start, |r| r.0));
                let Some(start) = start else { return false };
                fs::read_to_string(work.join(format!("headers-segment-{}.txt", s.index))).is_ok_and(
                    |h| {
                        validate_segment_response_headers(
                            &h,
                            (
                                start,
                                s.end,
                                size,
                                t.etag.as_deref(),
                                t.last_modified.as_deref(),
                            ),
                        )
                        .is_ok()
                    },
                )
            });
            if !validated {
                c.sample = None;
                continue;
            }
            let bps = (total - previous) as f64 / at.elapsed().as_secs_f64();
            c.sample = Some((Instant::now(), total, n));
            if n != c.target {
                continue;
            }
            let old = c.limit(t);
            c.observe(t.mode, n, bps);
            let window = self.windows.entry(adaptive::site_key(t)).or_default();
            window.stable_lanes = window.stable_lanes.max(c.analysis.recommended.min(256));
            if c.limit(t) > old && size.saturating_sub(total) as f64 > bps * 10.0 {
                pending.push(t.id);
            }
        }
        for id in pending {
            self.queue_work(id);
        }
    }
}
