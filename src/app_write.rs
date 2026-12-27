//! The operations that change the open volume.

use super::*;

impl App {
    // ---- write operations (ext4 and btrfs) -----------------------------------

    /// Whether the open volume is btrfs (the only one with subvolumes).
    pub fn is_btrfs(&self) -> bool {
        matches!(self.session.target, Some(Target::Btrfs(_)))
    }

    /// What `path` is in a volume with datasets (ZFS).
    pub fn dataset_at(&self, path: &str) -> Option<crate::fs_engine::DatasetInfo> {
        match &self.session.target {
            Some(Target::Other(fs)) => fs.dataset_info(path),
            _ => None,
        }
    }

    /// The dataset or snapshot a dataset command acts on: the selected
    /// entry when it is one, otherwise the folder on screen.
    pub fn dataset_target(&self) -> Option<(String, crate::fs_engine::DatasetInfo)> {
        if let Some(p) = self.selected_full_path()
            && let Some(i) = self.dataset_at(&p) {
                return Some((p, i));
            }
        let p = self.current_path();
        self.dataset_at(&p).map(|i| (p, i))
    }

    /// Whether the open volume can copy a file by sharing its blocks.
    pub fn can_reflink(&self) -> bool {
        matches!(&self.session.target, Some(Target::Other(fs)) if fs.supports_reflink())
    }

    /// True when the open engine accepts writes.
    pub fn can_write(&self) -> bool {
        matches!(&self.session.target, Some(t) if t.writable() && self.write_mode && !crate::volume_lock::lock_lost())
    }

    /// Only a file can be verified.
    pub fn can_verify(&self) -> bool {
        self.view.selected
            .and_then(|i| self.view.entries.get(i))
            .is_some_and(|e| !e.is_dir && !e.is_symlink)
    }

    /// What to tick every few seconds while the program is idle: a volume
    /// held through mmp keeps its sequence number moving, so no other system
    /// takes it. The tick is device I/O: it is done without the app.
    pub fn heartbeat(&self) -> Option<Heartbeat> {
        match self.session.target.as_ref() {
            Some(Target::Ext4(fs)) if !self.open_state.mmp_lost => fs.heartbeat(),
            _ => None,
        }
    }

    /// The tick of `beat` failed. Said once, and only while its volume is
    /// still the open one.
    pub fn heartbeat_lost(&mut self, beat: &Heartbeat, e: &FsError) {
        let current = matches!(&self.session.target, Some(Target::Ext4(fs)) if beat.is_of(fs));
        if current && !self.open_state.mmp_lost {
            self.open_state.mmp_lost = true;
            crate::applog::warn("mmp: the hold on the volume was lost");
            let text = self.ui.lang.shown(&e.to_string());
            self.status = text.clone();
            self.push_log(LogKind::Err, text);
        }
    }

    /// What the volume information window shows (`None` with no volume open).
    pub fn volume_info(&self) -> Option<VolumeInfoView> {
        let tgt = self.session.target.as_ref()?;
        let info = tgt.info();
        let mut rows = self.volume_rows(tgt.kind().to_string(), &info);
        let writable = tgt.writable() && self.write_mode;
        // What prevents writing, from the volume itself (also when the Write
        // switch is off).
        let found = if writable { Vec::new() } else { tgt.write_blockers() };
        let red_rows = self.mark_journal(&found, info.needs_journal_recovery, &mut rows);
        let blocking_features = blocking_features(&found);
        let red = !red_rows.is_empty() || !blocking_features.is_empty();
        let reason = if writable || red { None } else { Some(self.read_only_reason(&found)) };
        Some(VolumeInfoView {
            rows,
            features: info.features.clone(),
            unknown_features: info.unknown_features,
            writable,
            reason,
            red_rows,
            blocking_features,
        })
    }

    /// The lines of the volume information: what the file system says, the
    /// devices and how the volume is used.
    pub(super) fn volume_rows(&self, system: String, info: &FsInfo) -> Vec<(String, String)> {
        let t = |k: &str| self.ui.lang.tr(k);
        let mut rows: Vec<(String, String)> = vec![(t("info.system"), system)];
        if !info.label.is_empty() {
            rows.push((t("info.label"), info.label.clone()));
        }
        if !info.uuid.is_empty() {
            rows.push((t("info.uuid"), info.uuid.clone()));
        }
        let (bs, total, free) = (info.block_size, info.block_count, info.free_blocks);
        if bs > 0 && total > 0 {
            rows.push((
                t("info.size"),
                self.say("info.size_free", &[&human_bytes(bs.saturating_mul(total)), &human_bytes(bs.saturating_mul(free))]),
            ));
        }
        if bs > 0 {
            rows.push((t("info.block"), human_bytes(bs)));
        }
        if info.free_inodes > 0 {
            rows.push((t("info.inodes"), info.free_inodes.to_string()));
        }
        rows.push((
            t("info.journal"),
            if info.needs_journal_recovery { t("info.journal_pending") } else { t("info.journal_clean") },
        ));
        if let Some(o) = &self.session.opened {
            let names: Vec<String> = if o.members.len() > 1 {
                o.members.iter().map(|(p, _)| leaf(p).to_string()).collect()
            } else {
                vec![leaf(&o.path).to_string()]
            };
            let names = md::device_names(&o.path).unwrap_or(names);
            if o.luks.is_some() {
                rows.push((t("info.devices"), format!("{} (LUKS)", names.join(", "))));
            } else {
                rows.push((t("info.devices"), names.join(", ")));
            }
            rows.extend(md::info_rows(&self.ui.lang, &o.path));
        }
        rows.extend(self.use_rows());
        rows
    }

    /// Turns the journal line red when the journal is what keeps the volume
    /// from being written; gives the lines to paint red.
    pub(super) fn mark_journal(&self, found: &[WriteBlock], pending: bool, rows: &mut [(String, String)]) -> Vec<usize> {
        let t = |k: &str| self.ui.lang.tr(k);
        let Some(j) = found.iter().find(|b| b.item == crate::fs_engine::BlockItem::Journal) else {
            return Vec::new();
        };
        let label = t("info.journal");
        let Some(i) = rows.iter().position(|(k, _)| *k == label) else {
            return Vec::new();
        };
        if !pending {
            rows[i].1 = if j.dirty { t("info.journal_dirty") } else { t("info.journal_none") };
        }
        vec![i]
    }

    /// Why nothing can be written, when no line of its own says it.
    pub(super) fn read_only_reason(&self, found: &[WriteBlock]) -> String {
        match found.first() {
            None if !self.write_mode => self.ui.lang.tr("info.write_off"),
            Some(b) => self.ui.lang.shown(&b.why),
            None => self.ui.lang.tr("info.write_engine"),
        }
    }

    /// The status bar after a failure: what failed, and why.
    pub(crate) fn fail_status(&mut self, key: &str, why: &dyn std::fmt::Display) {
        self.status = fail_line(&self.ui.lang, key, why);
    }

    /// The dictionary text of `key` with `{0}`, `{1}`... replaced by `args`
    /// (in one pass: a file name holding braces is left alone).
    pub fn say(&self, key: &str, args: &[&dyn std::fmt::Display]) -> String {
        fill(&self.ui.lang, key, args)
    }

    /// The message key of why `op` cannot start now; `selected` says whether
    /// an entry is picked.
    pub(super) fn refusal(&self, op: &TaskOp, selected: bool) -> Option<&'static str> {
        match op {
            TaskOp::Verify | TaskOp::Compare(_) if self.can_verify() => None,
            TaskOp::VerifyMany(names)
                if names.iter().any(|n| {
                    self.view.entries
                        .iter()
                        .any(|e| &e.name == n && !e.is_dir && !e.is_symlink)
                }) =>
            {
                None
            }
            TaskOp::Verify | TaskOp::Compare(_) | TaskOp::VerifyMany(_) => Some("status.need_select"),
            _ if !self.can_write() => Some("status.write_unavailable"),
            TaskOp::Rename(_)
            | TaskOp::HardLink(_)
            | TaskOp::Reflink(_)
            | TaskOp::Permissions { .. }
            | TaskOp::Protect { .. }
                if !selected =>
            {
                Some("status.need_select")
            }
            TaskOp::Import { local, name } if local.trim().is_empty() || name.trim().is_empty() => {
                Some("status.import_fields")
            }
            TaskOp::Mkdir(name) if name.trim().is_empty() => Some("status.folder_name"),
            TaskOp::Subvolume(name) if name.trim().is_empty() => Some("status.folder_name"),
            TaskOp::DatasetNew { name, .. }
            | TaskOp::DatasetSnapshot { name, .. }
            | TaskOp::DatasetClone { name, .. }
                if name.trim().is_empty() =>
            {
                Some("status.folder_name")
            }
            TaskOp::Delete if !selected => Some("status.need_select"),
            TaskOp::DeleteMany(names) if names.is_empty() => Some("status.need_select"),
            TaskOp::MoveMany { names, .. } if names.is_empty() => Some("status.need_select"),
            TaskOp::MoveMany { folder, .. } if folder.trim().is_empty() => Some("status.folder_name"),
            TaskOp::PermissionsMany { names, .. } if names.is_empty() => Some("status.need_select"),
            _ => None,
        }
    }

    /// Lends the engine to a `Task`, which runs without the application
    /// state so the window stays alive. Give it back with `end_task`.
    pub fn begin_task(&mut self, op: TaskOp) -> Option<Task> {
        if self.is_away() {
            self.status = self.ui.lang.tr("status.busy");
            return None;
        }
        let entry = self.view.selected.and_then(|i| self.view.entries.get(i)).cloned();
        if let Some(key) = self.refusal(&op, entry.is_some()) {
            self.status = self.ui.lang.tr(key);
            return None;
        }
        let target = self.lend_target()?;
        // The entries a batch works on, as the folder on screen lists them.
        let named = |names: &[String]| -> Vec<Entry> {
            names
                .iter()
                .filter_map(|n| self.view.entries.iter().find(|e| &e.name == n).cloned())
                .collect()
        };
        let batch = match &op {
            TaskOp::DeleteMany(names) | TaskOp::MoveMany { names, .. } => named(names),
            TaskOp::VerifyMany(names) => {
                named(names).into_iter().filter(|e| !e.is_dir && !e.is_symlink).collect()
            }
            _ => Vec::new(),
        };
        let mut task = Task::new(target, self.ui.lang.clone(), self.current_path(), Some(op));
        task.entry = entry;
        task.batch = batch;
        Some(task)
    }

    /// Takes the engine out, leaving what stays on screen in its place.
    pub(super) fn lend_target(&mut self) -> Option<Target> {
        let t = self.session.target.as_ref()?;
        let away = Away {
            info: t.info(),
            writable: t.writable(),
            kind: t.kind(),
            locked: t.locked(),
        };
        self.session.target.replace(Target::Away(Box::new(away)))
    }

    /// Lends the engine out for a read made apart from the state, so that
    /// whoever draws the screen does not wait for a slow disk. `None` when
    /// there is no volume or the engine is out already.
    pub fn lend_for_read(&mut self) -> Option<Target> {
        if self.is_away() { None } else { self.lend_target() }
    }

    /// The engine comes back from a read. `None`: the read stopped on an
    /// internal error, and the volume is closed.
    pub fn end_read(&mut self, target: Option<Target>) {
        // closed meanwhile: it stays closed
        if !self.is_away() {
            return;
        }
        match target {
            Some(target) => self.session.target = Some(target),
            None => self.close_after_panic(),
        }
    }

    /// A read that was given up: the volume it holds is closed. Its locks are
    /// let go by the caller (`volume_lock::release_all`).
    pub fn abandon_read(&mut self) {
        if !self.is_away() {
            return;
        }
        self.close_keeping_locks();
        let msg = self.ui.lang.tr("ui.read_abandoned");
        self.push_log(LogKind::Err, msg.clone());
        self.status = msg;
    }

    pub(super) fn close_after_panic(&mut self) {
        self.close_target();
        let msg = self.ui.lang.tr("ui.err_internal");
        self.push_log(LogKind::Err, msg.clone());
        self.status = msg;
    }

    /// Takes the engine back and shows what happened. An engine that
    /// panicked half way is not used again.
    pub fn end_task(&mut self, task: Task, panicked: bool) {
        if panicked {
            crate::applog::error(
                "an operation stopped on an internal error (panic); the volume was closed",
            );
            // A save that was cut short is reported before the work folder goes.
            if let Some(local) = &task.edit_failed {
                self.edits.failed(local);
            }
            self.close_after_panic();
            return;
        }
        self.session.target = Some(task.target);
        for (kind, line) in task.log {
            self.push_log(kind, line);
        }
        if let Some(local) = &task.edit_failed {
            self.edits.failed(local);
        }
        if let Some(local) = &task.edit_saved {
            self.edits.confirmed(local);
        }
        if task.reload {
            match task.listed {
                Some(listed) => self.arrive(self.view.cwd.clone(), listed),
                None => self.refresh(),
            }
        }
        self.status = task.status;
    }

    /// Whether the named entry of the folder on screen is a folder (`None`:
    /// it is not listed).
    pub fn is_dir_named(&self, name: &str) -> Option<bool> {
        self.view.entries
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.is_dir)
    }

    /// Full path of the selected entry, if any.
    pub fn selected_full_path(&self) -> Option<String> {
        let name = self.selected_name()?;
        Some(join_path(&self.current_path(), &name))
    }

    /// Name of the selected entry, if any.
    pub fn selected_name(&self) -> Option<String> {
        self.view.selected
            .filter(|&i| i < self.view.entries.len())
            .map(|i| self.view.entries[i].name.clone())
    }
}
