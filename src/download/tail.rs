use super::*;

impl Engine {
    pub(super) fn check_tail(&mut self) {
        // Only one remaining range, with confirmed capacity and enough time
        // left to repay another process start. Never compete with other tasks.
        if self.shutting_down || self.active.len() != 1 || !self.queue.is_empty() {
            return;
        }
        let (&key, job) = self.active.iter().next().unwrap();
        if job.stop || job.batch.is_empty() || job.started_at.elapsed() < Duration::from_secs(1) {
            return;
        }
        let Some(task) = self.task(job.task_id) else {
            return;
        };
        if task.mode == DownloadMode::Legacy
            || task.mode.single(task.requested_segments)
            || task.status != TaskStatus::Downloading
            || task.range_support != RangeSupport::Supported
            || task.etag.as_deref().is_none_or(|tag| tag.starts_with("W/"))
                && task.last_modified.is_none()
        {
            return;
        }
        let Some(c) = self.controls.get(&task.id) else {
            return;
        };
        if c.limit(task) < 2
            || c.waiting()
            || c.tail_split
            || c.analysis.limited
            || self.site_limits(task).0 == 1
        {
            return;
        }
        let mut unfinished = task
            .segments
            .iter()
            .filter(|s| s.downloaded < s.end - s.start + 1);
        let Some(last) = unfinished.next() else {
            return;
        };
        if unfinished.next().is_some()
            || !job.batch.contains(&last.index)
            || last.downloaded == 0
            || last.end - last.start + 1 - last.downloaded < last.downloaded.max(256 * 1024)
        {
            return;
        }
        let index = last.index;
        if let Some(job) = self.active.get_mut(&key) {
            job.tail = Some(index);
            job.stop = true;
        }
    }

    // Called after try_wait confirmed that the old writer has exited and the
    // batch has validated the exact response ranges, including the prefix.
    pub(super) fn redistribute_tail(&mut self, id: TaskId, index: u32) {
        let Some(task_idx) = self.task_index(id) else {
            return;
        };
        let task = &mut self.tasks[task_idx];
        if self.shutting_down || task.status != TaskStatus::Downloading {
            return;
        }
        let c = self.controls.entry(id).or_default();
        let available = c
            .limit(task)
            .min(self.settings.max_curl_processes.max(1) as usize * 32);
        let Some(pos) = task.segments.iter().position(|seg| seg.index == index) else {
            return;
        };
        let last = &task.segments[pos];
        let offset = last.start + last.downloaded;
        let remaining = last.end + 1 - offset;
        let count = if task.mode == DownloadMode::Fixed {
            available.min((remaining / (128 * 1024)) as usize)
        } else {
            available
                .min(c.analysis.verified)
                .min((remaining / (8 * 1024 * 1024)) as usize)
        };
        if last.downloaded != 0 && count > 1 {
            let mut next = task.segments.iter().map(|s| s.index).max().unwrap_or(0) + 1;
            let ranges = split_ranges(remaining, count as u32)
                .into_iter()
                .map(|(start, end)| {
                    let segment = SegmentState {
                        index: next,
                        start: offset + start,
                        end: offset + end,
                        downloaded: 0,
                        started_unix_ms: None,
                        completed_unix_ms: None,
                        active_millis: 0,
                    };
                    next += 1;
                    segment
                })
                .collect::<Vec<_>>();
            let prefix = &mut task.segments[pos];
            prefix.end = offset - 1;
            record_segment_completion(prefix, current_unix_ms());
            task.segments.splice(pos + 1..pos + 1, ranges);
            task.actual_segments = task.segments.len() as u32;
            c.analysis.reason = "末段加速，已分配剩餘範圍".into();
            c.tail_split = true;
            if let Err(err) = self.persist() {
                self.fail_task(
                    id,
                    task_error(
                        ErrorKind::Disk,
                        "無法保存末段位置",
                        &err.to_string(),
                        "檢查磁碟後重試",
                    ),
                );
                return;
            }
        }
        self.queue_work(id);
    }
}
