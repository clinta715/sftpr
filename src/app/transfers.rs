//! Transfer queue state, scheduling, persistence, and controls.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TStatus {
    Queued,
    Active,
    Done,
    Failed,
    Cancelled,
    Conflict,
    Skipped,
}

#[derive(Clone, Copy)]
pub(super) enum ConflictChoice {
    Skip,
    Replace,
    KeepBoth,
}

impl ConflictChoice {
    pub(super) fn applies_to(self, transfer: &Transfer) -> bool {
        transfer
            .conflict
            .as_ref()
            .is_some_and(|conflict| match self {
                Self::Replace => conflict.destination.regular,
                Self::KeepBoth => !transfer.copy_requested,
                Self::Skip => true,
            })
    }
}

pub(super) struct Transfer {
    pub(super) id: u64,
    pub(super) job: Job,
    pub(super) status: TStatus,
    pub(super) done: u64,
    pub(super) speed: f64,
    pub(super) error: Option<remote::TransferFailure>,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) started: Option<Instant>,
    pub(super) retries: u8,
    pub(super) conflict: Option<remote::TransferConflict>,
    pub(super) replacement: Option<remote::FileDetails>,
    pub(super) copy_requested: bool,
}

impl Transfer {
    fn new(id: u64, job: Job) -> Self {
        Self {
            id,
            job,
            status: TStatus::Queued,
            done: 0,
            speed: 0.0,
            error: None,
            cancel: Arc::new(AtomicBool::new(false)),
            started: None,
            retries: 0,
            conflict: None,
            replacement: None,
            copy_requested: false,
        }
    }
}

pub(super) struct TransferQueue {
    pub(super) transfers: Vec<Transfer>,
    next_transfer: u64,
    pub(super) next_batch: u64,
    collapsed_batches: HashSet<u64>,
    pub(super) batch_conflicts: HashMap<u64, ConflictChoice>,
    pub(super) paused: bool,
    pub(super) transfers_collapsed: bool,
    pub(super) restore_queue: Vec<PendingJob>,
    pub(super) history_pending: Vec<HistoryEntry>,
    pub(super) queue_dirty: bool,
    pub(super) last_flush: Instant,
    pub(super) preparing: Arc<AtomicBool>,
}

impl Default for TransferQueue {
    fn default() -> Self {
        Self {
            transfers: Vec::new(),
            next_transfer: 1,
            next_batch: 1,
            collapsed_batches: HashSet::new(),
            batch_conflicts: HashMap::new(),
            paused: false,
            transfers_collapsed: false,
            restore_queue: Vec::new(),
            history_pending: Vec::new(),
            queue_dirty: false,
            last_flush: Instant::now(),
            preparing: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl TransferQueue {
    fn ready_transfers(&self, limit: usize, connected: impl Fn(u64) -> bool) -> Vec<usize> {
        let mut active: Vec<_> = self
            .transfers
            .iter()
            .enumerate()
            .filter_map(|(index, transfer)| (transfer.status == TStatus::Active).then_some(index))
            .collect();
        let mut ready = Vec::new();
        for (index, queued) in self.transfers.iter().enumerate() {
            if active.len() >= limit {
                break;
            }
            if queued.status == TStatus::Queued
                && connected(queued.job.conn)
                && !active
                    .iter()
                    .any(|&other| same_destination(&queued.job, &self.transfers[other].job))
            {
                ready.push(index);
                active.push(index);
            }
        }
        ready
    }
}

impl App {
    /// Batch history and queue writes: transfers finish in bursts and each
    /// synchronous save costs milliseconds on the UI thread.
    pub(super) fn flush_persistence(&mut self) {
        self.queue.last_flush = Instant::now();
        if !self.queue.history_pending.is_empty() {
            history::log_many(&self.queue.history_pending);
            self.queue.history_pending.clear();
        }
        if self.queue.queue_dirty {
            self.save_queue();
        }
    }

    pub(super) fn save_queue(&mut self) {
        let mut jobs: Vec<PendingJob> = self
            .queue
            .transfers
            .iter()
            .filter(|t| {
                !t.cancel.load(Ordering::Relaxed)
                    && (matches!(
                        t.status,
                        TStatus::Queued | TStatus::Active | TStatus::Conflict
                    ) || (t.status == TStatus::Failed
                        && t.error
                            .as_ref()
                            .is_some_and(remote::TransferFailure::retryable)))
            })
            .map(|t| PendingJob {
                site_name: t.job.site_name.clone(),
                direction: match t.job.direction {
                    Direction::Download => "download".into(),
                    Direction::Upload => "upload".into(),
                },
                remote_path: t.job.remote_path.clone(),
                local_path: t.job.local_path.to_string_lossy().into_owned(),
                size: t.job.size,
                overwrite: t.job.overwrite,
                batch_id: Some(t.job.batch_id),
                resume_id: t.job.resume_id,
            })
            .collect();
        jobs.extend(self.queue.restore_queue.iter().cloned());
        if let Err(e) = session::save_queue(&jobs) {
            self.status = format!("Could not save transfer queue: {e:#}");
        }
        self.queue.queue_dirty = false;
    }

    pub(super) fn active_count(&self) -> usize {
        self.queue
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Active)
            .count()
    }

    pub(super) fn queued_count(&self) -> usize {
        self.queue
            .transfers
            .iter()
            .filter(|t| matches!(t.status, TStatus::Queued | TStatus::Conflict))
            .count()
    }

    pub(super) fn unfinished_transfers(&self) -> (usize, usize) {
        let active = self
            .queue
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Active)
            .count();
        let queued = self
            .queue
            .transfers
            .iter()
            .filter(|t| matches!(t.status, TStatus::Queued | TStatus::Conflict))
            .count();
        (active, queued)
    }

    pub(super) fn finish_transfer(&mut self, id: u64, result: Result<(), remote::TransferFailure>) {
        let Some(t) = self.queue.transfers.iter_mut().find(|t| t.id == id) else {
            return;
        };
        let cancelled = matches!(result, Err(remote::TransferFailure::Cancelled))
            || (t.cancel.load(Ordering::Relaxed) && result.is_err());
        let transient = result
            .as_ref()
            .err()
            .is_some_and(remote::TransferFailure::retryable);
        if transient && !cancelled && t.retries < 2 {
            t.status = TStatus::Queued;
            t.retries += 1;
            t.error = None;
            t.speed = 0.0;
            t.started = None;
            let conn = t.job.conn;
            let previous = t.job.remote.clone();
            if let Some(idx) = self.conn_index(conn) {
                match &self.conns[idx].remote {
                    Some(current) if Arc::ptr_eq(current, &previous) => self.reconnect(idx),
                    Some(current) => {
                        if let Some(t) = self.queue.transfers.iter_mut().find(|t| t.id == id) {
                            t.job.remote = current.clone();
                        }
                    }
                    None => {}
                }
            }
            self.queue.queue_dirty = true;
            self.pump();
            return;
        }
        let conn = t.job.conn;
        if let Some(current) = self
            .conns
            .iter()
            .find(|tab| tab.id == conn)
            .and_then(|tab| tab.remote.as_ref())
        {
            t.job.remote = current.clone();
        }
        let (conn, batch, entry) = {
            let Some(t) = self.queue.transfers.iter_mut().find(|t| t.id == id) else {
                return;
            };
            t.status = match (&result, cancelled) {
                (_, true) => TStatus::Cancelled,
                _ if t.status == TStatus::Skipped => TStatus::Skipped,
                (Ok(()), _) => TStatus::Done,
                (Err(_), _) => TStatus::Failed,
            };
            if t.status == TStatus::Done {
                t.done = t.job.size;
            }
            t.error = result.err();
            t.replacement = None;
            t.conflict = None;
            let duration = t.started.map(|s| s.elapsed().as_secs_f64());
            let entry = HistoryEntry {
                timestamp: chrono::Local::now().to_rfc3339(),
                epoch: chrono::Local::now().timestamp() as f64,
                source_path: match t.job.direction {
                    Direction::Download => t.job.remote_path.clone(),
                    Direction::Upload => t.job.local_path.to_string_lossy().into_owned(),
                },
                destination_path: match t.job.direction {
                    Direction::Download => t.job.local_path.to_string_lossy().into_owned(),
                    Direction::Upload => t.job.remote_path.clone(),
                },
                direction: match t.job.direction {
                    Direction::Download => "download".into(),
                    Direction::Upload => "upload".into(),
                },
                hostname: t.job.host.clone(),
                username: t.job.user.clone(),
                file_size: t.job.size,
                status: history_status(t.status).into(),
                error_message: t.error.as_ref().map(|error| error.message().to_string()),
                duration,
            };
            (t.job.conn, t.job.batch_id, entry)
        };
        if entry.status == "failed" {
            logging::write(&format!(
                "transfer failed: {} -> {}: {}",
                entry.source_path,
                entry.destination_path,
                entry.error_message.as_deref().unwrap_or("")
            ));
        }
        self.queue.history_pending.push(entry);
        if self
            .queue
            .transfers
            .iter()
            .any(|t| t.id == id && t.status == TStatus::Failed)
        {
            self.queue.transfers_collapsed = false;
        }
        let error = self
            .queue
            .transfers
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.error.as_ref());
        if let Some(e) = error {
            self.status = if cancelled {
                "Transfer cancelled".into()
            } else {
                format!("Transfer failed: {}", e.message())
            };
        }
        if self.queue.batch_conflicts.contains_key(&batch)
            && !self.queue.transfers.iter().any(|t| {
                t.job.batch_id == batch
                    && matches!(
                        t.status,
                        TStatus::Queued | TStatus::Active | TStatus::Conflict
                    )
            })
        {
            self.queue.batch_conflicts.remove(&batch);
        }
        self.pump();
        self.queue.queue_dirty = true;
        let pending = self.queue.transfers.iter().any(|t| {
            t.job.conn == conn
                && matches!(
                    t.status,
                    TStatus::Queued | TStatus::Active | TStatus::Conflict
                )
        });
        if !pending {
            if let Some(idx) = self.conn_index(conn) {
                self.refresh_local(idx);
                self.refresh_local_tree(idx);
                self.refresh_remote(idx);
                self.refresh_remote_tree(idx);
            }
        }
        let pending_any = self.queue.transfers.iter().any(|t| {
            matches!(
                t.status,
                TStatus::Queued | TStatus::Active | TStatus::Conflict
            )
        });
        if !pending_any {
            // Batch finished: persist once instead of per file.
            self.flush_persistence();
            if self.prefs.clear_completed {
                self.queue
                    .transfers
                    .retain(|t| !matches!(t.status, TStatus::Done));
            }
        }
    }

    pub(super) fn new_batch(&mut self, verb: &str, destination: &str) -> (u64, String) {
        let id = self.queue.next_batch;
        self.queue.next_batch += 1;
        (id, format!("{verb} → {destination}"))
    }

    pub(super) fn enqueue(&mut self, jobs: Vec<Job>) {
        let had = self.queue.transfers.iter().any(|t| {
            matches!(
                t.status,
                TStatus::Queued | TStatus::Active | TStatus::Conflict
            )
        });
        for mut job in jobs {
            job.resume_id = job.resume_id.or_else(remote::new_resume_id);
            let id = self.queue.next_transfer;
            self.queue.next_transfer += 1;
            self.queue.transfers.push(Transfer::new(id, job));
        }
        if self.prefs.focus_transfers && !had {
            self.queue.transfers_collapsed = false;
        }
        self.save_queue();
        self.pump();
    }

    pub(super) fn pump(&mut self) {
        if self.queue.paused {
            return;
        }
        let ready = self
            .queue
            .ready_transfers(self.prefs.max_concurrent.max(1), |conn| {
                self.conn_index(conn)
                    .is_none_or(|idx| self.conns[idx].remote.is_some())
            });
        for index in ready {
            let t = &mut self.queue.transfers[index];
            t.status = TStatus::Active;
            t.started = Some(Instant::now());
            remote::spawn_transfer(
                self.rt.handle(),
                self.tx.clone(),
                t.id,
                t.job.clone(),
                t.cancel.clone(),
                t.replacement,
            );
        }
    }

    pub(super) fn history_dialog(&mut self, ctx: &egui::Context, open: &mut bool) {
        egui::Window::new("Transfer history")
            .open(open)
            .default_size([760.0, 440.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("Refresh").clicked() {
                        self.flush_persistence();
                        self.history_entries = history::load();
                    }
                    if ui.button("Clear").clicked() {
                        self.queue.history_pending.clear();
                        history::clear();
                        self.history_entries.clear();
                    }
                    ui.label("Export to:");
                    ui.text_edit_singleline(&mut self.export_path);
                    egui::ComboBox::from_id_salt("export_format")
                        .selected_text(&self.export_format)
                        .show_ui(ui, |ui| {
                            for f in ["json", "csv", "txt"] {
                                ui.selectable_value(&mut self.export_format, f.to_string(), f);
                            }
                        });
                    if ui.button("Export").clicked() {
                        self.flush_persistence();
                        match history::export(
                            std::path::Path::new(&self.export_path),
                            &self.export_format,
                        ) {
                            Ok(n) => {
                                self.status = format!("Exported {n} history entries");
                            }
                            Err(e) => self.status = format!("Export failed: {e:#}"),
                        }
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical().show(ui, |ui| {
                    egui::Grid::new("history_grid")
                        .striped(true)
                        .num_columns(5)
                        .show(ui, |ui| {
                            for heading in ["Time", "Direction", "Size", "Status", "Path"] {
                                ui.strong(heading);
                            }
                            ui.end_row();
                            for e in &self.history_entries {
                                ui.label(&e.timestamp);
                                ui.label(&e.direction);
                                ui.label(human_size(e.file_size));
                                ui.label(&e.status);
                                ui.label(format!("{} -> {}", e.source_path, e.destination_path));
                                ui.end_row();
                            }
                        });
                });
            });
    }

    pub(super) fn transfers_ui(&mut self, ui: &mut egui::Ui) {
        let mut toggle = false;
        ui.horizontal(|ui| {
            let label = format!(
                "Transfers  ({} active, {} queued)",
                self.active_count(),
                self.queued_count()
            );
            if ui
                .selectable_label(!self.queue.transfers_collapsed, label)
                .clicked()
            {
                toggle = true;
            }
            if ui
                .button(if self.queue.paused { "Resume" } else { "Pause" })
                .clicked()
            {
                self.queue.paused = !self.queue.paused;
                if !self.queue.paused {
                    self.pump();
                }
            }
            if ui.button("Stop all").clicked() {
                self.stop_all_transfers();
            }
            if ui.button("History").clicked() {
                self.flush_persistence();
                self.history_entries = history::load();
                self.dialog = Some(Dialog::History);
            }
            let mut concurrent = self.prefs.max_concurrent;
            ui.label("Concurrent:");
            if ui
                .add(egui::DragValue::new(&mut concurrent).range(1..=16))
                .changed()
            {
                self.prefs.max_concurrent = concurrent;
                self.persist();
                self.pump();
            }
            if ui
                .checkbox(&mut self.prefs.overwrite, "Overwrite existing files")
                .changed()
            {
                self.persist();
            }
        });
        if toggle {
            self.queue.transfers_collapsed = !self.queue.transfers_collapsed;
        }
        if self.queue.transfers_collapsed {
            return;
        }
        self.overall_progress_ui(ui);
        if self.queue.transfers.is_empty() {
            ui.label(RichText::new("No transfers yet.").small().weak());
            return;
        }
        let menu = TransferMenu::from_prefs(&self.prefs);
        let collapsed_batches = self.queue.collapsed_batches.clone();
        let groups = transfer_groups(&self.queue.transfers);
        let rows = transfer_rows(&groups, &collapsed_batches);
        let mut retry = None;
        let mut move_up = None;
        let mut cancel = None;
        let mut toggles = Vec::new();
        egui::ScrollArea::vertical()
            .auto_shrink([false, true])
            .show_rows(ui, TRANSFER_ROW_HEIGHT, rows.len(), |ui, range| {
                for &row in &rows[range] {
                    match row {
                        TransferRow::Group(group_index) => {
                            let group = &groups[group_index];
                            transfer_group_row(
                                ui,
                                &self.queue.transfers,
                                group,
                                collapsed_batches.contains(&group.id),
                                &mut toggles,
                            );
                        }
                        TransferRow::Single(index) => transfer_row_ui(
                            ui,
                            &mut self.queue.transfers[index],
                            menu,
                            false,
                            &mut retry,
                            &mut move_up,
                            &mut cancel,
                        ),
                        TransferRow::Child(index) => transfer_row_ui(
                            ui,
                            &mut self.queue.transfers[index],
                            menu,
                            true,
                            &mut retry,
                            &mut move_up,
                            &mut cancel,
                        ),
                    }
                }
            });
        for id in toggles {
            if !self.queue.collapsed_batches.insert(id) {
                self.queue.collapsed_batches.remove(&id);
            }
        }
        if let Some(id) = cancel {
            if let Some(t) = self.queue.transfers.iter_mut().find(|t| t.id == id) {
                t.cancel.store(true, Ordering::Relaxed);
                if t.status == TStatus::Queued {
                    t.status = TStatus::Cancelled;
                    remote::discard_partial(self.rt.handle(), t.job.clone());
                    t.job.resume_id = remote::new_resume_id();
                    self.queue.queue_dirty = true;
                }
            }
        }
        if let Some(id) = retry {
            self.retry_transfer(id);
            self.save_queue();
        }
        if let Some(id) = move_up {
            self.move_transfer_up(id);
        }
    }

    pub(super) fn stop_all_transfers(&mut self) {
        for t in &mut self.queue.transfers {
            if t.status == TStatus::Active {
                t.cancel.store(true, Ordering::Relaxed);
            } else if matches!(t.status, TStatus::Queued | TStatus::Conflict)
                || (t.status == TStatus::Failed
                    && t.error
                        .as_ref()
                        .is_some_and(remote::TransferFailure::retryable))
            {
                t.status = TStatus::Cancelled;
                remote::discard_partial(self.rt.handle(), t.job.clone());
                t.job.resume_id = remote::new_resume_id();
            }
        }
        self.queue.queue_dirty = true;
        self.queue.batch_conflicts.clear();
        self.queue.restore_queue.clear();
        self.queue.preparing.store(true, Ordering::Relaxed);
        self.queue.preparing = Arc::new(AtomicBool::new(false));
        self.status = "Stopping transfers".into();
    }

    fn move_transfer_up(&mut self, id: u64) {
        let Some(pos) = self.queue.transfers.iter().position(|t| t.id == id) else {
            return;
        };
        if let Some(prev) = (0..pos)
            .rev()
            .find(|&i| self.queue.transfers[i].status == TStatus::Queued)
        {
            self.queue.transfers.swap(pos, prev);
            self.save_queue();
        }
    }

    fn overall_progress_ui(&mut self, ui: &mut egui::Ui) {
        let total: u64 = self
            .queue
            .transfers
            .iter()
            .filter(|t| t.job.size > 0)
            .map(|t| t.job.size)
            .sum();
        let done: u64 = self
            .queue
            .transfers
            .iter()
            .map(|t| match t.status {
                TStatus::Done => t.job.size,
                _ => t.done.min(t.job.size),
            })
            .sum();
        let speed_sum: f64 = self
            .queue
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Active)
            .map(|t| t.speed)
            .sum();
        let frac = if total > 0 {
            (done as f32 / total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let eta = if speed_sum > 0.0 && total > done {
            format_eta((total - done) as f64 / speed_sum)
        } else {
            "--".into()
        };
        ui.add(
            egui::ProgressBar::new(frac)
                .desired_width(ui.available_width())
                .text(format!(
                    "Overall  {} / {}   {}   ETA {}",
                    human_size(done),
                    human_size(total),
                    speed(speed_sum),
                    eta
                )),
        );
        let files_done = self
            .queue
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Done)
            .count();
        let files_active = self
            .queue
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Active)
            .count();
        let files_queued = self
            .queue
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Queued)
            .count();
        let files_failed = self
            .queue
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Failed)
            .count();
        let files_cancelled = self
            .queue
            .transfers
            .iter()
            .filter(|t| t.status == TStatus::Cancelled)
            .count();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "{} done / {} file(s)",
                    files_done,
                    self.queue.transfers.len()
                ))
                .small(),
            );
            ui.separator();
            ui.label(RichText::new(format!("{files_active} active")).small());
            ui.separator();
            ui.label(RichText::new(format!("{files_queued} queued")).small());
            if files_failed > 0 {
                ui.separator();
                ui.colored_label(
                    egui::Color32::RED,
                    RichText::new(format!("{files_failed} failed")).small(),
                );
            }
            if files_cancelled > 0 {
                ui.separator();
                ui.label(RichText::new(format!("{files_cancelled} cancelled")).small());
            }
        });
    }

    pub(super) fn transfer_conflict_ui(&mut self, ctx: &egui::Context) {
        let Some(t) = self
            .queue
            .transfers
            .iter()
            .find(|t| t.status == TStatus::Conflict)
        else {
            return;
        };
        let Some(conflict) = t.conflict.as_ref() else {
            return;
        };
        let destination = match t.job.direction {
            Direction::Download => t.job.local_path.display().to_string(),
            Direction::Upload => format!("{}:{}", t.job.host, t.job.remote_path),
        };
        let id = t.id;
        let batch = t.job.batch_id;
        let show_batch = !t.copy_requested
            && self.queue.transfers.iter().any(|other| {
                other.id != id
                    && other.job.batch_id == batch
                    && matches!(
                        other.status,
                        TStatus::Queued | TStatus::Active | TStatus::Conflict
                    )
            });
        let checkbox_id = egui::Id::new(("apply_conflict_to_batch", id));
        let mut apply_to_batch = show_batch
            && ctx
                .data_mut(|data| data.get_temp::<bool>(checkbox_id))
                .unwrap_or(false);
        let mut choice = None;
        egui::Window::new("Transfer conflict")
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label(format!("Destination already exists: {destination}"));
                for (label, details) in [
                    ("Source", conflict.source),
                    ("Destination", conflict.destination),
                ] {
                    let size = human_size(details.size);
                    let modified = fmt_time(details.modified);
                    ui.label(format!("{label}  {size}  {modified}"));
                }
                if !conflict.destination.regular {
                    ui.label("Replace is available only for regular files.");
                }
                if show_batch {
                    ui.checkbox(
                        &mut apply_to_batch,
                        "Apply to remaining conflicts in this batch",
                    );
                }
                ui.horizontal(|ui| {
                    if ui.button("Skip").clicked() {
                        choice = Some(ConflictChoice::Skip);
                    }
                    if ui
                        .add_enabled(conflict.destination.regular, egui::Button::new("Replace"))
                        .clicked()
                    {
                        choice = Some(ConflictChoice::Replace);
                    }
                    if ui.button("Keep both").clicked() {
                        choice = Some(ConflictChoice::KeepBoth);
                    }
                });
            });
        if let Some(choice) = choice {
            ctx.data_mut(|data| data.remove::<bool>(checkbox_id));
            let apply = show_batch && apply_to_batch;
            if apply {
                self.queue.batch_conflicts.insert(batch, choice);
            }
            self.resolve_transfer_conflict(id, choice);
            if apply {
                let waiting: Vec<u64> = self
                    .queue
                    .transfers
                    .iter()
                    .filter(|t| {
                        t.job.batch_id == batch
                            && t.status == TStatus::Conflict
                            && choice.applies_to(t)
                    })
                    .map(|t| t.id)
                    .collect();
                for id in waiting {
                    self.resolve_transfer_conflict(id, choice);
                }
            }
        } else if apply_to_batch {
            ctx.data_mut(|data| data.insert_temp(checkbox_id, true));
        } else {
            ctx.data_mut(|data| data.remove::<bool>(checkbox_id));
        }
    }

    pub(super) fn resolve_transfer_conflict(&mut self, id: u64, choice: ConflictChoice) {
        let Some(t) = self
            .queue
            .transfers
            .iter_mut()
            .find(|t| t.id == id && t.status == TStatus::Conflict)
        else {
            return;
        };
        let Some(conflict) = t.conflict.take() else {
            return;
        };
        match choice {
            ConflictChoice::Skip => {
                t.status = TStatus::Skipped;
                remote::discard_partial(self.rt.handle(), t.job.clone());
                self.finish_transfer(id, Ok(()));
                return;
            }
            ConflictChoice::Replace => t.replacement = Some(conflict.destination),
            ConflictChoice::KeepBoth => {
                t.copy_requested = true;
                match t.job.direction {
                    Direction::Download => {
                        if let Some(name) = t.job.local_path.file_name() {
                            let copy = copy_name(name, id);
                            t.job.local_path.set_file_name(copy);
                        }
                    }
                    Direction::Upload => {
                        let name = remote::base_name(&t.job.remote_path);
                        let copy = copy_name(name.as_ref(), id);
                        t.job.remote_path = remote::remote_join(
                            &remote::remote_parent(&t.job.remote_path),
                            &copy.to_string_lossy(),
                        );
                    }
                }
            }
        }
        self.retry_transfer(id);
    }

    fn retry_transfer(&mut self, id: u64) {
        if let Some(t) = self.queue.transfers.iter_mut().find(|t| t.id == id) {
            if t.status != TStatus::Conflict {
                t.replacement = None;
                t.conflict = None;
            }
            t.status = TStatus::Queued;
            t.done = 0;
            t.speed = 0.0;
            t.error = None;
            t.started = None;
            t.cancel = Arc::new(AtomicBool::new(false));
            t.retries = 0;
        }
        self.queue.queue_dirty = true;
        self.pump();
    }

    pub(super) fn attach_restored_jobs(&mut self, idx: usize) {
        let site_name = self.conns[idx].site_name.clone();
        let Some(remote) = self.conns[idx].remote.clone() else {
            return;
        };
        let batch_label = format!("Restored → {site_name}");
        let jobs: Vec<PendingJob> = self
            .queue
            .restore_queue
            .iter()
            .filter(|j| j.site_name == site_name)
            .cloned()
            .collect();
        self.queue
            .restore_queue
            .retain(|j| j.site_name != site_name);
        if jobs.is_empty() {
            return;
        }
        let mut restored = Vec::new();
        for pending in jobs {
            let batch_id = pending
                .batch_id
                .unwrap_or_else(|| self.new_batch("Restored", &site_name).0);
            let tab = &self.conns[idx];
            let direction = if pending.direction == "upload" {
                Direction::Upload
            } else {
                Direction::Download
            };
            restored.push(Job {
                conn: tab.id,
                direction,
                remote_path: pending.remote_path,
                local_path: PathBuf::from(pending.local_path),
                size: pending.size,
                overwrite: pending.overwrite,
                site_name: tab.site_name.clone(),
                host: tab.host.clone(),
                user: tab.user.clone(),
                batch_id,
                batch_label: batch_label.clone(),
                resume_id: pending.resume_id,
                remote: remote.clone(),
            });
        }
        self.enqueue(restored);
    }

    pub(super) fn restore_queue_connections(&mut self) {
        let mut names: Vec<String> = self
            .queue
            .restore_queue
            .iter()
            .map(|j| j.site_name.clone())
            .collect();
        names.sort();
        names.dedup();
        for name in names {
            if self.conns.iter().any(|c| c.site_name == name) {
                continue;
            }
            let Some(index) = self
                .sites
                .iter()
                .position(|s| s.name == name || s.title() == name)
            else {
                self.status = format!("Queued transfers for unknown site: {name}");
                self.queue.restore_queue.retain(|j| j.site_name != name);
                continue;
            };
            self.connect_site(index, None, None, None);
        }
    }
}

#[derive(Clone, Copy)]
struct TransferMenu {
    retry: bool,
    priority: bool,
    cancel: bool,
}

impl TransferMenu {
    fn from_prefs(prefs: &Prefs) -> Self {
        Self {
            retry: prefs.menu_visible("retry"),
            priority: prefs.menu_visible("priority"),
            cancel: prefs.menu_visible("cancel"),
        }
    }
}

struct TransferGroup {
    id: u64,
    label: String,
    indices: Vec<usize>,
}

const TRANSFER_ROW_HEIGHT: f32 = 22.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransferRow {
    /// Header for a multi-file batch.
    Group(usize),
    /// Standalone transfer rendered without a batch header.
    Single(usize),
    /// Member of an expanded batch, indented under its header.
    Child(usize),
}

fn transfer_rows(groups: &[TransferGroup], collapsed: &HashSet<u64>) -> Vec<TransferRow> {
    let mut rows = Vec::new();
    for (group_index, group) in groups.iter().enumerate() {
        if group.indices.len() == 1 {
            rows.push(TransferRow::Single(group.indices[0]));
            continue;
        }
        rows.push(TransferRow::Group(group_index));
        if !collapsed.contains(&group.id) {
            rows.extend(group.indices.iter().map(|&index| TransferRow::Child(index)));
        }
    }
    rows
}

fn transfer_group_row(
    ui: &mut egui::Ui,
    transfers: &[Transfer],
    group: &TransferGroup,
    collapsed: bool,
    toggles: &mut Vec<u64>,
) {
    let mut done = 0usize;
    let mut failed = 0usize;
    let mut active = 0usize;
    let mut total_bytes = 0u64;
    let mut done_bytes = 0u64;
    for &index in &group.indices {
        let t = &transfers[index];
        total_bytes += t.job.size;
        match t.status {
            TStatus::Done => {
                done += 1;
                done_bytes += t.job.size;
            }
            TStatus::Failed => {
                failed += 1;
                done_bytes += t.done.min(t.job.size);
            }
            TStatus::Active => {
                active += 1;
                done_bytes += t.done.min(t.job.size);
            }
            _ => {
                done_bytes += t.done.min(t.job.size);
            }
        }
    }
    let frac = if total_bytes > 0 {
        (done_bytes as f32 / total_bytes as f32).clamp(0.0, 1.0)
    } else if done == group.indices.len() {
        1.0
    } else {
        0.0
    };
    ui.horizontal(|ui| {
        if ui
            .small_button(if collapsed { ">" } else { "v" })
            .on_hover_text("Expand/collapse this batch")
            .clicked()
        {
            toggles.push(group.id);
        }
        ui.add_sized(
            [230.0, 18.0],
            egui::Label::new(RichText::new(&group.label).strong()).truncate(),
        )
        .on_hover_text(&group.label);
        ui.add(
            egui::ProgressBar::new(frac)
                .desired_width(250.0)
                .text(format!(
                    "{}/{} files • {} / {}",
                    done,
                    group.indices.len(),
                    human_size(done_bytes),
                    human_size(total_bytes)
                )),
        );
        if active > 0 {
            ui.label(RichText::new(format!("{active} active")).small());
        }
        if failed > 0 {
            ui.colored_label(
                egui::Color32::RED,
                RichText::new(format!("{failed} failed")).small(),
            );
        }
    });
}

fn transfer_groups(transfers: &[Transfer]) -> Vec<TransferGroup> {
    let mut groups: Vec<TransferGroup> = Vec::new();
    let mut positions: HashMap<u64, usize> = HashMap::new();
    for (index, transfer) in transfers.iter().enumerate() {
        match positions.get(&transfer.job.batch_id) {
            Some(&group_index) => groups[group_index].indices.push(index),
            None => {
                positions.insert(transfer.job.batch_id, groups.len());
                groups.push(TransferGroup {
                    id: transfer.job.batch_id,
                    label: transfer.job.batch_label.clone(),
                    indices: vec![index],
                });
            }
        }
    }
    groups
}

fn transfer_row_ui(
    ui: &mut egui::Ui,
    t: &mut Transfer,
    menu: TransferMenu,
    indented: bool,
    retry: &mut Option<u64>,
    move_up: &mut Option<u64>,
    cancel: &mut Option<u64>,
) {
    ui.horizontal(|ui| {
        if indented {
            ui.add_space(22.0);
        }
        let arrow = if t.job.direction == Direction::Download {
            "v"
        } else {
            "^"
        };
        ui.monospace(arrow);
        ui.add_sized(
            [210.0, 18.0],
            egui::Label::new(t.job.display_name()).truncate(),
        )
        .on_hover_text(t.job.remote_path.clone());
        let frac = if t.job.size > 0 {
            (t.done as f32 / t.job.size as f32).clamp(0.0, 1.0)
        } else if t.status == TStatus::Done {
            1.0
        } else {
            0.0
        };
        let text = match t.status {
            TStatus::Queued => "queued".to_string(),
            TStatus::Active => format!(
                "{} / {}  {}",
                human_size(t.done),
                human_size(t.job.size),
                speed(t.speed)
            ),
            TStatus::Done => format!("done  {}", human_size(t.job.size)),
            TStatus::Cancelled => "cancelled".to_string(),
            TStatus::Conflict => "needs decision".to_string(),
            TStatus::Skipped => "skipped".to_string(),
            TStatus::Failed => format!(
                "failed: {}",
                t.error
                    .as_ref()
                    .map_or("error", remote::TransferFailure::message)
            ),
        };
        let resp = ui.add(egui::ProgressBar::new(frac).desired_width(240.0).text(text));
        if matches!(t.status, TStatus::Active | TStatus::Queued)
            && ui.small_button("Cancel").clicked()
        {
            *cancel = Some(t.id);
        }
        if matches!(t.status, TStatus::Failed | TStatus::Cancelled)
            && ui.small_button("Retry").clicked()
        {
            *retry = Some(t.id);
        }
        resp.context_menu(|ui| {
            if menu.retry
                && matches!(t.status, TStatus::Failed | TStatus::Cancelled)
                && ui.button("Retry").clicked()
            {
                *retry = Some(t.id);
                ui.close_menu();
            }
            if menu.priority
                && t.status == TStatus::Queued
                && ui.button("Priority (move up)").clicked()
            {
                *move_up = Some(t.id);
                ui.close_menu();
            }
            if menu.cancel
                && matches!(t.status, TStatus::Queued | TStatus::Active)
                && ui.button("Cancel").clicked()
            {
                *cancel = Some(t.id);
                ui.close_menu();
            }
        });
    });
}

fn speed(bytes_per_sec: f64) -> String {
    format!("{}/s", human_size(bytes_per_sec.max(0.0) as u64))
}

fn format_eta(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3600 {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

fn same_destination(a: &Job, b: &Job) -> bool {
    match (a.direction, b.direction) {
        (Direction::Download, Direction::Download) => a.local_path == b.local_path,
        (Direction::Upload, Direction::Upload) => {
            a.host == b.host && a.remote_path == b.remote_path
        }
        _ => false,
    }
}

pub(super) fn copy_name(name: &std::ffi::OsStr, id: u64) -> std::ffi::OsString {
    let path = Path::new(name);
    let mut copy = path.file_stem().unwrap_or(name).to_os_string();
    copy.push(format!(" (copy {id})"));
    if let Some(ext) = path.extension() {
        copy.push(".");
        copy.push(ext);
    }
    copy
}

fn history_status(status: TStatus) -> &'static str {
    match status {
        TStatus::Done => "success",
        TStatus::Cancelled => "cancelled",
        TStatus::Skipped => "skipped",
        _ => "failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_status_distinguishes_cancelled() {
        assert_eq!(history_status(TStatus::Done), "success");
        assert_eq!(history_status(TStatus::Failed), "failed");
        assert_eq!(history_status(TStatus::Cancelled), "cancelled");
    }

    #[test]
    fn large_queue_keeps_order_and_skips_unavailable_destinations() {
        let _guard = crate::test_support::lock();
        let _env = crate::test_support::TempEnv::new();
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(crate::test_support::start());
        let (tx, rx) = std::sync::mpsc::channel();
        remote::spawn_connect(rt.handle(), tx, 1, server.site.clone());
        let Event::Connected { remote, .. } = rx.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("test SFTP connection did not open");
        };
        let job = Job {
            conn: 1,
            direction: Direction::Upload,
            remote_path: "/busy.txt".into(),
            local_path: PathBuf::from("source.txt"),
            size: 1,
            overwrite: false,
            site_name: server.site.name.clone(),
            host: server.site.host.clone(),
            user: server.site.user.clone(),
            batch_id: 1,
            batch_label: "Large batch".into(),
            resume_id: None,
            remote,
        };

        let mut queue = TransferQueue::default();
        let mut active = Transfer::new(0, job.clone());
        active.status = TStatus::Active;
        queue.transfers.push(active);
        for id in 1..=10_000 {
            queue.transfers.push(Transfer::new(id, job.clone()));
        }

        for (conn, path) in [
            (2, "/offline.txt"),
            (1, "/first.txt"),
            (1, "/first.txt"),
            (1, "/second.txt"),
            (1, "/third.txt"),
        ] {
            let id = queue.transfers.len() as u64;
            queue.transfers.push(Transfer::new(
                id,
                Job {
                    conn,
                    remote_path: path.into(),
                    ..job.clone()
                },
            ));
        }

        assert!(queue.ready_transfers(1, |_| true).is_empty());
        let ready = queue.ready_transfers(3, |conn| conn == 1);
        assert_eq!(ready, [10_002, 10_004]);
        queue.transfers[0].status = TStatus::Done;
        let ready = queue.ready_transfers(3, |conn| conn == 1);
        assert_eq!(ready, [1, 10_002, 10_004]);
    }

    #[test]
    fn transfer_rows_flatten_and_collapse() {
        let groups = vec![
            TransferGroup {
                id: 1,
                label: "one".into(),
                indices: vec![0],
            },
            TransferGroup {
                id: 2,
                label: "two".into(),
                indices: vec![1, 2, 3],
            },
        ];
        assert_eq!(
            transfer_rows(&groups, &HashSet::new()),
            vec![
                TransferRow::Single(0),
                TransferRow::Group(1),
                TransferRow::Child(1),
                TransferRow::Child(2),
                TransferRow::Child(3),
            ]
        );
        let collapsed: HashSet<u64> = [2].into_iter().collect();
        assert_eq!(
            transfer_rows(&groups, &collapsed),
            vec![TransferRow::Single(0), TransferRow::Group(1)]
        );
    }
}
