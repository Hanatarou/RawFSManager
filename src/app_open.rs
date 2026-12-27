//! Opening and closing volumes.

use super::*;

impl App {
    // ---- opening / closing ------------------------------------------------

    /// Takes the state away to open a volume without holding the lock that
    /// guards it: opening may take long and may ask the window something (the
    /// elevated helper), and the window must go on answering. `self` becomes a
    /// stand-in that shows the same screen with no volume to act on; `put_back`
    /// puts the returned state back.
    pub fn take_for_open(&mut self) -> App {
        let stand = App {
            open_state: OpenState::default(),
            ui: self.ui.clone(),
            // The volume itself goes with the open.
            session: OpenSession {
                target: None,
                parts: self.session.parts.clone(),
                volumes: self.session.volumes.clone(),
                opened: self.session.opened.clone(),
            },
            view: self.view.clone(),
            source_path: self.source_path.clone(),
            write_mode: self.write_mode,
            write_reasons: Vec::new(),
            allow_dirty: self.allow_dirty,
            partition: self.partition,
            disk_choices: self.disk_choices.clone(),
            needs_admin: false,
            edits: std::mem::take(&mut self.edits),
            log: self.log.clone(),
            status: self.status.clone(),
            asked: Some(Asked {
                source: self.source_path.clone(),
                partition: self.partition,
                write_mode: self.write_mode,
                settings: self.ui.settings.clone(),
            }),
            log_pushed: 0,
            closed: false,
        };
        std::mem::replace(self, stand)
    }

    /// Puts the state of `take_for_open` back, keeping what was done to the
    /// stand-in meanwhile.
    pub fn put_back(&mut self, opened: App) {
        let mut stand = std::mem::replace(self, opened);
        let Some(asked) = stand.asked.take() else { return };
        // Every field, so that a new one cannot be forgotten: what is not
        // carried over below belongs to the open and is kept from `opened`.
        let App {
            ui: _, allow_dirty: _, edits: _, log: _, log_pushed: _, closed: _, source_path: _,
            partition: _, write_mode: _,
            open_state: _, session: _, view: _, write_reasons: _,
            disk_choices: _, needs_admin: _, status: _, asked: _,
        } = &stand;
        if stand.ui.locale != self.ui.locale {
            let old = std::mem::replace(&mut self.ui.lang, stand.ui.lang.clone());
            self.relocalize_all(&old);
            self.ui.locale = std::mem::take(&mut stand.ui.locale);
        }
        if stand.ui.settings != asked.settings {
            self.ui.settings = stand.ui.settings.clone();
        }
        self.ui.theme = stand.ui.theme;
        self.ui.show_log = stand.ui.show_log;
        self.ui.show_preview = stand.ui.show_preview;
        self.allow_dirty = stand.allow_dirty;
        self.edits = std::mem::take(&mut stand.edits);
        let added = stand.log_pushed.min(stand.log.len());
        for (kind, line) in stand.log.split_off(stand.log.len() - added) {
            self.push_log(kind, line);
        }
        if stand.closed {
            self.close_target();
            self.session.parts.clear();
            self.write_mode = false;
        }
        // Another source or mode asked for meanwhile: the open that is queued
        // for it must find it.
        if stand.source_path != asked.source || stand.partition != asked.partition {
            self.source_path = std::mem::take(&mut stand.source_path);
            self.partition = stand.partition;
        }
        if stand.write_mode != asked.write_mode {
            self.write_mode = stand.write_mode;
        }
    }

    /// Opens the source path (image, partition or raw device).
    pub fn open_source(&mut self) {
        self.open_state.open_began = Some(std::time::Instant::now());
        self.open_state.members_missing = false;
        self.open_source_inner();
    }

    pub(super) fn open_source_inner(&mut self) {
        self.open_state.mmp_lost = false;
        self.open_state.lost_space = false;
        // Opened again: what was read before may have changed outside.
        crate::disk::clear_read_cache();
        self.session.parts.clear();
        self.needs_admin = false;
        let path = self.source_path.trim().to_string();
        if path.is_empty() {
            self.status = self.ui.lang.tr("status.enter_source");
            return;
        }
        crate::applog::info(&format!(
            "open source: {}, partition {}, write requested {}",
            source_kind(&path),
            self.partition,
            self.write_mode
        ));
        if lvm::is_lv_path(&path) {
            return self.open_lv_volume(&path);
        }
        let src = match FileSource::open(&path) {
            Ok(s) => s,
            Err(e) => {
                crate::applog::io_error("open source", &e);
                let status = format!("{}: {}", self.ui.lang.tr("status.open_error"), e);
                self.report_open_failure(&path, is_access_denied(&e), status, &e);
                return;
            }
        };
        self.session.parts = crate::disk::gpt::scan_partitions(&src);
        match src.container_format() {
            Some(format) => crate::applog::info(&format!("image format: {format}")),
            None if source_kind(&path) == "image file" => crate::applog::info("image format: raw"),
            None => {}
        }
        self.log_source(&src, &path);
        let Some((base, probed)) = self.volume_offset(&src, &path) else {
            return;
        };
        let mut kind = probed.or_else(|| probe::probe_fs_at(&src, base));
        md::probe_override(&src, base, &self.session.parts, &mut kind);
        drop(src);
        // Where the volume lies on the device itself (LUKS changes `base`).
        let phys_base = base;
        let Some((path, base, kind)) = self.enter_layers(path, base, kind) else {
            return;
        };
        self.open_at(&path, base, phys_base, &kind);
    }

    /// Takes the write lock, opens the engine of `kind` and says how it went:
    /// the one order of these steps.
    pub(crate) fn open_at(&mut self, path: &str, base: u64, phys_base: u64, kind: &Option<String>) {
        let (writable, lock_refused) = self.lock_volume_for_write(path, phys_base);
        self.dispatch_open(path, base, writable, kind);
        if std::mem::take(&mut self.open_state.recover_space) && writable {
            self.recover_space();
        }
        self.say_lock_refused(lock_refused);
        self.settle_write_open(path, base, writable, kind);
    }

    /// Why writing could not be taken, after the volume opened read-only.
    pub(crate) fn say_lock_refused(&mut self, lock_refused: Option<String>) {
        if let Some(text) = lock_refused {
            self.refuse_write(vec![text.clone()]);
            self.status = text.clone();
            self.push_log(LogKind::Err, text);
        }
    }

    /// Goes through the layers over the file system at `base` of `path` (an
    /// md array, then a LUKS container): what is inside and where it is, or
    /// `None` when a layer did not open (said to the user).
    pub(super) fn enter_layers(
        &mut self,
        mut path: String,
        mut base: u64,
        mut kind: Option<String>,
    ) -> Option<(String, u64, Option<String>)> {
        if kind.as_deref() == Some(MDRAID) {
            (path, base, kind) = self.md_enter(&path, base)?;
        }
        self.open_state.luks_key = None;
        // A key kept for another container (or for no container) is dropped.
        let is_luks = VolumeKind::of(kind.as_deref()) == VolumeKind::Luks;
        if !is_luks
            || self.open_state.luks_unlocked.as_ref().is_some_and(|k| k.path != path || k.base != base)
        {
            self.open_state.luks_unlocked = None;
        }
        if is_luks {
            kind = self.luks_enter(&path, base)?;
            base = 0;
        }
        Some((path, base, kind))
    }

    /// Takes what writing needs (the claim among the windows of the program
    /// and the locks of Windows over the volume at `phys_base`): whether the
    /// volume is opened for writing, and why not when it was asked for.
    pub(crate) fn lock_volume_for_write(&mut self, path: &str, phys_base: u64) -> (bool, Option<String>) {
        let mut writable = self.write_mode;
        self.write_reasons.clear();
        if writable && !self.md_can_write(path) {
            writable = false;
        }
        // What was locked for the last write mode is let go; a new write mode
        // locks again the Windows volumes on the range it will write.
        crate::volume_lock::release_all();
        let mut lock_refused = None;
        // Another window of the program may already write to this volume.
        if writable && crate::volume_lock::mounted_here(path, phys_base) {
            // Shown in Explorer by this program: the view is the one that writes.
            writable = false;
            lock_refused = Some(self.ui.lang.tr("ui.mount_is_shown"));
        } else if writable && !crate::volume_lock::claim(path, phys_base) {
            writable = false;
            lock_refused = Some(self.ui.lang.tr("img_lock.claimed"));
        }
        if writable && crate::disk::is_device_path(path) {
            // The handles of the volume that is open must not stand in the lock's way.
            self.session.target = None;
            self.session.opened = None;
            let span = self.session.parts.iter().find(|p| p.start_offset == phys_base).map_or(0, |p| p.size_bytes);
            if let Err(text) = self.lock_for_write(path, phys_base, span) {
                crate::volume_lock::unclaim(path, phys_base);
                writable = false;
                lock_refused = Some(text);
            }
        }
        (writable, lock_refused)
    }

    /// The log lines about the source: its size, the disk it is, and the
    /// partitions with the filesystem each one holds. Only kinds, sizes and
    /// numbers: never a name, a label or an identifier.
    pub(super) fn log_source(&self, src: &FileSource, path: &str) {
        let size = DiskSource::size(src).map_or("unknown size".to_string(), human_bytes);
        match src.describe_device() {
            Some(model) => crate::applog::info(&format!("source: {size}, disk {model}")),
            None => crate::applog::info(&format!("source: {size}, {}", source_kind(path))),
        }
        if self.session.parts.is_empty() {
            crate::applog::info("no partition table; filesystem at the start of the source");
            return;
        }
        let list: Vec<String> = self
            .session.parts
            .iter()
            .map(|p| {
                format!(
                    "{}: {} {}",
                    p.index,
                    p.fs_guess.as_deref().unwrap_or("unrecognized"),
                    human_bytes(p.size_bytes)
                )
            })
            .collect();
        crate::applog::info(&format!(
            "partition table: {}, {} partition(s): {}",
            self.session.parts[0].kind,
            self.session.parts.len(),
            list.join("; ")
        ));
    }

    /// Where the volume starts: the partition asked for, the start of the
    /// source when a filesystem is there, or the single partition that
    /// carries a Linux filesystem, with the kind when it was probed here.
    /// `None`: the status says why not.
    pub(super) fn volume_offset(&mut self, src: &FileSource, path: &str) -> Option<(u64, Option<String>)> {
        let base = if self.partition > 0 {
            if let Some(p) = self.session.parts.iter().find(|p| p.index == self.partition) { p.start_offset } else {
                self.status = format!(
                    "{} {}",
                    self.ui.lang.tr("status.partition_missing"),
                    self.partition
                );
                return None;
            }
        } else if let Some(kind) = probe::probe_fs_at(src, 0) {
            return Some((0, Some(kind)));
        } else {
            let with_fs: Vec<_> = self
                .session.parts
                .iter()
                .filter(|p| p.fs_guess.as_deref().is_some_and(is_linux_fs))
                .collect();
            match with_fs.len() {
                0 => {
                    // A partition table was read but none of its partitions
                    // holds a Linux filesystem: say so, instead of saying that
                    // nothing was recognized.
                    self.status = self.ui.lang.tr(if self.session.parts.is_empty() {
                        "status.no_fs"
                    } else {
                        "status.no_known_partition"
                    });
                    crate::applog::warn("open source: no Linux filesystem found");
                    self.push_log(LogKind::Err, self.say("ui.log_no_table", &[&path]));
                    return None;
                }
                1 => with_fs[0].start_offset,
                _ => {
                    self.status = self.ui.lang.tr("status.multiple_partitions");
                    crate::applog::warn("open source: several partitions, one must be chosen");
                    return None;
                }
            }
        };
        Some((base, None))
    }

    /// The volume is not written although that was asked: it stays read-only
    /// and every reason is kept, for the window to tell.
    pub(super) fn refuse_write(&mut self, reasons: Vec<String>) {
        self.write_mode = false;
        self.write_reasons = reasons;
    }

    /// After the open: a volume with devices missing, or a write open that was
    /// refused, stays read-only and says why.
    pub(super) fn settle_write_open(&mut self, path: &str, base: u64, writable: bool, kind: &Option<String>) {
        // A volume that spans devices not found is never opened for writing:
        // the missing part would be written around, or not at all. It opens
        // read-only until the user names the device.
        if writable && self.open_state.members_missing {
            self.session.target = None;
            self.session.opened = None;
            self.dispatch_open(path, base, false, kind);
            // Not written after all: the claim and the locks of the write
            // open do not stay.
            crate::volume_lock::release_all();
            self.refuse_write(vec![self.ui.lang.tr("status.write_needs_devices")]);
            self.status = self.ui.lang.tr("status.write_needs_devices");
            return;
        }
        // said where it is seen even when the question was not asked again
        if writable && self.session.target.as_ref().is_some_and(|t| t.writable() && t.kind() == ZFS) {
            self.push_log(LogKind::Warn, self.ui.lang.tr("ui.zfs_uncompressed"));
        }
        // The write open was refused: stay read-only, so reloading works, and
        // say every reason (the open reports the first one it meets).
        if writable && !self.session.target.as_ref().is_some_and(|t| t.writable()) {
            let first = self.status.clone();
            if self.session.target.is_none() {
                self.dispatch_open(path, base, false, kind);
            }
            let mut reasons: Vec<String> = Vec::new();
            for b in self.session.target.as_ref().map(|t| t.write_blockers()).unwrap_or_default() {
                if !reasons.contains(&b.why) {
                    reasons.push(b.why);
                }
            }
            if reasons.is_empty() {
                reasons.push(first.clone());
            }
            crate::volume_lock::release_all();
            self.refuse_write(reasons);
            self.status = first;
            self.open_state.lost_space =
                matches!(&self.session.target, Some(Target::Other(f)) if f.has_lost_space());
        }
    }

    /// A LUKS container at `base` of `path`. With the key at hand it becomes
    /// the source of the volumes inside and the kind found there is
    /// returned; without it a locked placeholder asks for the passphrase.
    pub(super) fn luks_enter(&mut self, path: &str, base: u64) -> Option<Option<String>> {
        let known = self
            .open_state.luks_unlocked
            .clone()
            .filter(|k| k.path == path && k.base == base);
        if let Some(k) = known {
            let w = match open_volume_source(path, Access::Read, &Some(k.clone())) {
                Ok(w) => w,
                Err(e) => {
                    self.status = format!("luks: {e}");
                    self.push_log(LogKind::Err, format!("luks: {e}"));
                    return None;
                }
            };
            let inner = probe::probe_fs_at(&*w, 0);
            if inner.is_none() {
                self.status = self.ui.lang.tr("status.no_fs");
                self.push_log(LogKind::Err, self.say("ui.log_no_table", &[&path]));
                return None;
            }
            self.open_state.luks_key = Some(k);
            return Some(inner);
        }
        let info = open_volume_source(path, Access::Read, &None)
            .map_err(FsError::Io)
            .and_then(|s| crate::fs_luks::Header::read(&*s, base));
        match info {
            Ok(h) => {
                let i = h.info();
                let label = format!("LUKS{} {}", i.version, i.uuid);
                self.status = self.say("status.passphrase_needed", &[&label]);
                self.push_log(LogKind::Info, format!("{label} ({})", i.cipher));
                self.session.target = Some(Target::Away(Box::new(Away {
                    info: FsInfo {
                        kind: LUKS_PART.into(),
                        label: label.clone(),
                        uuid: i.uuid.clone(),
                        block_size: 512,
                        block_count: 0,
                        free_blocks: 0,
                        free_inodes: 0,
                        features: vec![i.cipher.clone()],
                        unknown_features: Vec::new(),
                        needs_journal_recovery: false,
                        warnings: Vec::new(),
                    },
                    writable: false,
                    kind: LUKS_PART,
                    locked: vec![crate::fs_core::LockedPart {
                        id: LUKS_PART.into(),
                        label,
                        accepts: crate::fs_core::SecretKind::Passphrase,
                    }],
                })));
                self.session.opened = Some(OpenedVolume {
                    luks: None,
                    keys: Default::default(),
                    path: path.to_string(),
                    base,
                    partition: self.partition,
                    kind: LUKS_PART.into(),
                    members: Vec::new(),
                });
                self.enter_root();
            }
            Err(e) => {
                crate::applog::fs_error("open luks container", &e);
                self.status = format!("luks: {e}");
                self.push_log(LogKind::Err, format!("luks: {e}"));
            }
        }
        None
    }

    /// Inside a LUKS container: finds the other containers of the same
    /// passphrase, so that a volume over several of them can be opened. The
    /// result is kept with the key (reopening does not search again).
    pub(super) fn luks_find_members(&mut self) {
        if let Some(k) = &mut self.open_state.luks_key
            && !k.scanned {
                k.find_siblings(&self.open_state.extra_devices);
                self.open_state.luks_unlocked = Some(k.clone());
            }
    }

    pub(super) fn open_btrfs(&mut self, path: &str, base: u64, writable: bool) {
        self.luks_find_members();
        let members = btrfs_members(path, base, &self.open_state.luks_key, &self.open_state.extra_devices, &mut self.open_state.members_missing);
        match open_btrfs_devices(&members, writable, &self.open_state.luks_key) {
            Ok(fs) => {
                let info = fs.info();
                let shown = shown_of(FsInfo { kind: "btrfs".into(), ..info });
                self.finish_open(Opening {
                    devices: Some(members.len()),
                    kind: BTRFS.into(),
                    members,
                    ..Opening::new(Target::Btrfs(Box::new(fs)), shown, writable, path, base)
                });
            }
            Err(e) => self.report_open_error("open btrfs volume", "btrfs", &e),
        }
    }

    /// Success of any open: logs it, keeps what is needed to reopen it and
    /// enters the root folder.
    pub(super) fn finish_open(&mut self, o: Opening<'_>) {
        let (kind, label, uuid) = o.shown;
        let rw = if o.writable { "read-write" } else { "read-only" };
        let ms = self.open_state.open_began.take().map_or(0, |t| t.elapsed().as_millis());
        crate::applog::info(&match o.devices {
            Some(n) => format!("volume opened: {kind}, {rw}, {n} device(s), {ms} ms"),
            None => format!("volume opened: {kind}, {rw}, {ms} ms"),
        });
        let badge = self.ui.lang.tr(if o.writable { "badge.read_write" } else { "badge.read_only" });
        let tail = match o.devices.filter(|&n| n > 1 && VolumeKind::of(Some(&o.kind)) == VolumeKind::Zfs) {
            Some(n) => format!("{n}, {badge}"),
            None => badge,
        };
        self.push_log(LogKind::Ok, format!("{kind} '{label}': {uuid} ({tail})"));
        self.session.target = Some(o.target);
        self.session.opened = Some(OpenedVolume {
            luks: self.open_state.luks_key.clone(),
            keys: Default::default(),
            path: o.path.to_string(),
            base: o.base,
            partition: self.partition,
            kind: o.kind,
            members: o.members,
        });
        self.enter_root();
    }

    /// Failure of any open: the log, the status line and the Administrator
    /// hint when the system said "access denied".
    pub(super) fn report_open_error(&mut self, what: &str, kind: &str, e: &FsError) {
        crate::applog::fs_error(what, e);
        let status = format!("{kind}: {e}");
        self.report_open_failure(kind, fs_is_access_denied(e), status, e);
    }

    /// Failure to open the source of a volume.
    pub(super) fn report_source_error(&mut self, path: &str, writable: bool, e: &std::io::Error) {
        crate::applog::io_error("open source for the volume", e);
        let status = if let Some(why) = lvm::refusal(e) {
            why
        } else if writable {
            self.ui.lang.tr("status.write_needs_rw_source")
        } else {
            format!("{}: {e}", self.ui.lang.tr("status.open_error"))
        };
        self.report_open_failure(path, is_access_denied(e), status, e);
    }

    /// The part every failed open shares: "access denied" takes the place of
    /// the status and raises the Administrator hint; the log names `subject`.
    pub(super) fn report_open_failure(&mut self, subject: &str, denied: bool, status: String, e: &dyn std::fmt::Display) {
        self.needs_admin = denied;
        self.status = if denied { self.ui.lang.tr("status.access_denied") } else { status };
        let line = self.say("ui.log_open", &[&subject, &e.to_string()]);
        self.push_log(LogKind::Err, line);
    }

    pub(super) fn dispatch_open(&mut self, path: &str, base: u64, writable: bool, kind: &Option<String>) {
        match Opener::of(kind.as_deref()) {
            Opener::Btrfs => self.open_btrfs(path, base, writable),
            Opener::Lvm => self.open_lvm_pv(path, base),
            Opener::Named(k) => self.open_engine(path, base, writable, k),
            Opener::Ext4 => self.open_ext4(path, base, writable, kind),
        }
    }

    pub(super) fn open_engine(&mut self, path: &str, base: u64, writable: bool, kind: &str) {
        if VolumeKind::of(Some(kind)).spans() {
            self.luks_find_members();
        }
        let members = match VolumeKind::of(Some(kind)) {
            VolumeKind::Zfs => zfs_members(path, base, &self.open_state.luks_key, &self.open_state.extra_devices, &mut self.open_state.members_missing),
            VolumeKind::F2fs => f2fs_members(path, base, &self.open_state.luks_key, &self.open_state.extra_devices, &mut self.open_state.members_missing),
            VolumeKind::Hfsplus => hfsplus_members(path, base, &self.open_state.luks_key, &self.open_state.extra_devices),
            VolumeKind::Apfs => apfs_members(path, base, &self.open_state.luks_key, &self.open_state.extra_devices),
            VolumeKind::Xfs => {
                let rt = self.open_state.xfs_rt.as_ref().filter(|(src, _)| src == path).map(|(_, rt)| rt.as_str());
                xfs_members(path, base, &self.open_state.luks_key, &self.open_state.extra_devices, rt)
            }
            _ => Vec::new(),
        };
        if members.len() > 1 && VolumeKind::of(Some(kind)) == VolumeKind::Zfs {
            return self.open_zfs_pool(path, base, writable, members);
        }
        let src = match open_volume_source(path, Access::when(writable), &self.open_state.luks_key) {
            Ok(src) => src,
            Err(e) => return self.report_source_error(path, writable, &e),
        };
        self.open_state.xfs_rt_missing = VolumeKind::of(Some(kind)) == VolumeKind::Xfs
            && crate::fs_xfs::has_realtime(&*src, base)
            && !self.open_state.xfs_rt.as_ref().is_some_and(|(s, _)| s == path);
        let opened = if members.len() > 1 {
            drop(src);
            Some(open_members_engine(kind, &members, writable, &self.open_state.luks_key))
        } else {
            crate::fs_engine::open(kind, src, base, writable)
        };
        match opened {
            Some(Ok(fs)) => {
                let members = if members.len() > 1 { members } else { Vec::new() };
                self.finish_engine_open(path, base, writable, fs, kind, members, None);
            }
            Some(Err(e)) => self.report_open_error(&format!("open {kind} volume"), kind, &e),
            None => {
                self.status = self.ui.lang.tr("status.no_fs");
            }
        }
    }

    /// Success of an open by one of the engines of `fs_engine`. A volume the
    /// engine cannot write opens read-only.
    #[allow(clippy::too_many_arguments)] // the parts of one opening
    pub(super) fn finish_engine_open(
        &mut self,
        path: &str,
        base: u64,
        writable: bool,
        fs: Box<dyn Engine>,
        kind: &str,
        members: Vec<(String, u64)>,
        devices: Option<usize>,
    ) {
        let writable = writable && fs.writable();
        let shown = shown_of(fs.info());
        self.finish_open(Opening {
            devices,
            kind: kind.to_string(),
            members,
            ..Opening::new(Target::Other(fs), shown, writable, path, base)
        });
    }

    /// A ZFS pool of several devices.
    pub(super) fn open_zfs_pool(
        &mut self,
        path: &str,
        base: u64,
        writable: bool,
        members: Vec<(String, u64)>,
    ) {
        match open_zfs_devices(&members, writable, &self.open_state.luks_key) {
            Ok(fs) => {
                let devices = Some(members.len());
                self.finish_engine_open(path, base, writable, fs, ZFS, members, devices);
            }
            Err(e) => self.report_open_error("open zfs pool", "zfs", &e),
        }
    }

    pub(super) fn open_ext4(&mut self, path: &str, base: u64, writable: bool, kind: &Option<String>) {
        self.luks_find_members();
        let open = open_volume_source(path, Access::when(writable), &self.open_state.luks_key);
        let src = match open {
            Ok(src) => src,
            Err(e) => return self.report_source_error(path, writable, &e),
        };
        let journal_dev = ext4_journal_device(path, base, &self.open_state.luks_key, &self.open_state.extra_devices);
        let opts = Ext4OpenOptions {
            allow_dirty: self.allow_dirty,
            writable,
        };
        // Writing a volume without the journal it keeps elsewhere would leave
        // that journal behind: a journal that cannot be opened stops it. A
        // read-only open goes on without it.
        let journal = match journal_dev.as_ref() {
            Some((jp, jb)) => match open_volume_source(jp, Access::when(writable), &self.open_state.luks_key) {
                Ok(s) => Some((s, *jb)),
                Err(e) if writable => return self.report_source_error(jp, writable, &e),
                Err(_) => None,
            },
            None => None,
        };
        match Ext4Fs::open_with_journal(src, base, journal, &opts) {
            Ok(fs) => {
                let info = fs.info();
                let shown = shown_of(info);
                self.finish_open(Opening {
                    members: journal_dev.iter().cloned().collect(),
                    ..Opening::new(Target::Ext4(Box::new(fs)), shown, writable, path, base)
                });
            }
            Err(e) => {
                let k = kind.clone().unwrap_or_else(|| "unknown".into());
                self.report_open_error(&format!("open {k} volume"), &k, &e);
            }
        }
    }

    /// Whether any key or typed secret is still kept in memory.
    ///
    /// For the test suite (`tests/all`): the program itself does not call it.
    /// Used by the tests only.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn holds_keys(&self) -> bool {
        self.open_state.luks_key.is_some()
            || self.open_state.luks_unlocked.is_some()
            || self.session.opened.as_ref().is_some_and(|o| !o.keys.is_empty())
    }

    /// Drops every key kept for the volume: the master key of the LUKS
    /// container (both copies) and, through `opened`, the typed secrets. The
    /// `Secret` and `KeyRing` types overwrite their bytes when dropped.
    pub fn forget_keys(&mut self) {
        self.open_state.luks_key = None;
        self.open_state.luks_unlocked = None;
    }

    /// Identity of the volume that is open (a working copy belongs to one).
    pub fn volume_key(&self) -> String {
        self.session.opened.as_ref().map_or_else(String::new, |o| {
            VolumeId {
                path: &o.path,
                base: o.base,
                partition: o.partition,
                kind: &o.kind,
            }
            .to_string()
        })
    }

    /// Ends every editing session: copies with nothing left to save are
    /// deleted, the others are kept and reported.
    pub fn edits_end(&mut self) {
        self.sweep_edits(None);
    }

    /// Ends the sessions (all but `keep`) and reports what stays on disk.
    pub(super) fn sweep_edits(&mut self, keep: Option<&str>) {
        for left in self.edits.sweep(keep) {
            let path = left.local.to_string_lossy().into_owned();
            let line = self.say("ui.log_edit_left", &[&left.name, &path]);
            self.push_log(LogKind::Err, line);
        }
    }

    /// Edits whose saved changes have not gone back yet.
    pub fn edits_waiting(&self) -> usize {
        self.edits.waiting()
    }

    /// What double click / Edit does on the selected file.
    pub fn edit_start(&mut self) -> EditStart {
        if !self.can_write() {
            self.status = self.ui.lang.tr("status.write_unavailable");
            return EditStart::No;
        }
        let Some(entry) = self.view.selected.and_then(|i| self.view.entries.get(i)).cloned() else {
            self.status = self.ui.lang.tr("status.need_select");
            return EditStart::No;
        };
        if entry.is_dir || entry.is_symlink {
            return EditStart::No;
        }
        // Room for the working copy where Windows keeps temporary files.
        if let Some(free) = crate::editing::free_space(&std::env::temp_dir()) {
            let need = crate::editing::space_needed(entry.size);
            if free < need {
                let mb = |n: u64| n.div_ceil(1 << 20);
                let (need, free) = (mb(need), mb(free));
                self.status = self.say("ui.edit_nospace", &[&need, &free]);
                return EditStart::No;
            }
        }
        let (volume, folder) = (self.volume_key(), self.current_path());
        if let Some(local) = self.edits.find(&volume, &folder, &entry.name) {
            return EditStart::Reopen(local);
        }
        let Some(vol) = self.session.opened.clone() else {
            return EditStart::No;
        };
        let dir = match self.edits.make_dir() {
            Ok(d) => d,
            Err(e) => {
                self.fail_status("ui.edit_open_fail", &e);
                return EditStart::No;
            }
        };
        let dest = dir.join(host_name(&entry.name));
        let plan = ExtractPlan {
            vol,
            allow_dirty: self.allow_dirty,
            src: join_path(&folder, &entry.name),
            entry: entry.clone(),
            dest: dest.to_string_lossy().into_owned(),
        };
        EditStart::Extract {
            plan: Box::new(plan),
            volume,
            folder,
            size: entry.size,
            name: entry.name,
            dir,
        }
    }

    /// The working copy is extracted: start watching it.
    pub fn edit_register(&mut self, volume: &str, folder: &str, name: &str, dir: &std::path::Path, local: &std::path::Path) -> bool {
        self.edits
            .add(volume, folder, name, dir, local, std::time::Instant::now())
    }

    /// Looked at every second: the next saved file to put back, if any.
    pub fn edit_poll(&mut self) -> Option<TaskOp> {
        if self.edits.is_empty() {
            return None;
        }
        let key = self.volume_key();
        // Sessions of another volume end here.
        if !self.edits.only(&key) {
            self.sweep_edits(Some(&key));
        }
        if !self.can_write() || self.is_away() {
            return None;
        }
        let i = self.edits.ready(&key, std::time::Instant::now())?;
        let (folder, name, local) = self.edits.job(i)?;
        self.edits.sent(i);
        Some(TaskOp::SaveEdit {
            folder,
            name,
            local: local.to_string_lossy().into_owned(),
        })
    }

    /// Closes the current volume.
    pub fn close_target(&mut self) {
        crate::volume_lock::release_all();
        self.close_keeping_locks();
    }

    /// [`close_target`](Self::close_target) without letting go of the locks:
    /// the caller does that (`volume_lock::release_all`, which may wait for
    /// the elevated helper) once it no longer holds the state.
    pub fn close_keeping_locks(&mut self) {
        self.write_reasons.clear();
        self.open_state.extra_devices.clear();
        self.open_state.members_missing = false;
        self.edits_end();
        md::forget_all();
        self.session.target = None;
        self.session.opened = None;
        self.open_state.xfs_rt = None;
        self.open_state.xfs_rt_missing = false;
        self.forget_keys();
        self.view.entries.clear();
        self.view.cwd.clear();
        self.view.selected = None;
        self.view.preview.clear();
        self.status = self.ui.lang.tr("status.closed");
        self.closed = true;
    }

    /// Whether the volume just opened for writing holds space that is marked
    /// as used and that nothing uses: it stays read-only until the user lets
    /// it be recovered ([`allow_space_recovery`](Self::allow_space_recovery),
    /// then open again).
    pub fn has_lost_space(&self) -> bool {
        self.open_state.lost_space
    }

    /// The next open recovers the lost space.
    pub fn allow_space_recovery(&mut self) {
        self.open_state.recover_space = true;
    }

    pub(super) fn recover_space(&mut self) {
        let Some(Target::Other(volume)) = &mut self.session.target else { return };
        if let Err(e) = volume.recover_lost_space() {
            crate::applog::fs_error("recover lost space", &e);
            let line = self.ui.lang.shown(&e.to_string());
            self.push_log(LogKind::Err, line);
        }
    }

    /// Toggles write mode; reopens the volume when one is loaded.
    pub fn set_write_mode(&mut self, on: bool) {
        if self.write_mode && !on {
            self.push_log(LogKind::Info, self.ui.lang.tr("log.write_mode_off"));
        }
        self.write_mode = on;
        if on {
            self.push_log(LogKind::Warn, self.ui.lang.tr("log.write_mode_on"));
        }
        if self.session.target.is_some() {
            self.open_source();
        }
    }
}
