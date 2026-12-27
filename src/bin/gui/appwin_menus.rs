//! The context menu of the file list and the menu of the program.
use super::*;

/// Opens the Explorer context menu of the file list at a screen point.
// What the items of the menus do besides a plain command.
pub(super) const CTX_SUBVOLUME: u16 = 1;
pub(super) const CTX_SYMLINK: u16 = 2;
pub(super) const CTX_HARDLINK: u16 = 3;
pub(super) const CTX_MOVE: u16 = 4;
pub(super) const CTX_COMPARE: u16 = 5;
pub(super) const CTX_LANGUAGE: u16 = 6;
pub(super) const CTX_ABOUT: u16 = 7;
pub(super) const CTX_DS_NEW: u16 = 8;
pub(super) const CTX_DS_SNAP: u16 = 9;
pub(super) const CTX_DS_CLONE: u16 = 10;
pub(super) const CTX_DS_DESTROY: u16 = 11;
pub(super) const CTX_REFLINK: u16 = 12;

pub fn show_file_context_menu(x: i32, y: i32) {
    let items = file_menu_items();
    let tags: Vec<(u16, Vec<u16>)> =
        items.iter().map(|i| (i.cmd, i.sub.iter().map(|s| s.cmd).collect())).collect();
    if let Some((picked, inner)) = menu::pick_context_nested(items, x, y, theme::s(240)) {
        let (cmd, sub) = &tags[picked];
        run_file_menu(inner.map_or(*cmd, |j| sub[j]));
    }
}

/// The items of the context menu of the file list, as things stand now. What
/// cannot be used stays in place, greyed; when the reason is the kind of the
/// volume, the item says which kind has it.
fn file_menu_items() -> Vec<Item> {
    // Read outside `with_app`: the marks take the state lock themselves.
    let marked = crate::filelist::marked_names();
    let several = marked.len() > 1;
    let any_file = several
        && with_app(|app| {
            app.view.entries
                .iter()
                .any(|e| marked.contains(&e.name) && !e.is_dir && !e.is_symlink)
        });
    with_app(|app| {
        let can_write = app.can_write();
        let has_sel = app.view.selected.is_some();
        let t = |k: &str| app.ui.lang.tr(k);
        let kind = app.session.target.as_ref().map_or("", |v| v.kind());
        // "Label", or "Label<tab>XFS only" on a volume of another kind.
        let of_kind = |key: &str, has: &str, name: &str| {
            if kind == has {
                t(key)
            } else {
                format!("{}\t{}", t(key), rawfscore::lang::fill_text(&t("menu.only"), &[&name]))
            }
        };
        let ds = app.dataset_target();
        let in_fs = ds.as_ref().is_some_and(|d| can_write && d.1.kind == DatasetKind::Filesystem);
        // Properties are read in any mode; the window changes them only in write mode.
        let one = has_sel;
        // What names or compares one entry is off with several marked.
        let single = !several;
        let new = vec![
            Item::new(&t("menu.new_folder")).enabled(can_write).cmd(CMD_NEWFOLDER),
            Item::new(&t("menu.new_symlink")).enabled(can_write && single).cmd(CTX_SYMLINK),
            Item::new(&t("menu.new_hardlink"))
                .enabled(can_write && has_sel && single)
                .cmd(CTX_HARDLINK),
            Item::new(&of_kind("menu.new_subvolume", "btrfs", "btrfs"))
                .enabled(can_write && app.is_btrfs())
                .cmd(CTX_SUBVOLUME),
        ];
        let check = vec![
            Item::new(&t("menu.verify_short"))
                .enabled(if several { any_file } else { app.can_verify() })
                .cmd(CMD_VERIFY),
            Item::new(&t("menu.tools.compare"))
                .enabled(app.can_verify() && single)
                .cmd(CTX_COMPARE),
        ];
        let zfs = vec![
            Item::new(&of_kind("zfs_create.menu_new", "zfs", "ZFS")).enabled(in_fs).cmd(CTX_DS_NEW),
            Item::new(&of_kind("zfs_create.menu_snapshot", "zfs", "ZFS"))
                .enabled(in_fs)
                .cmd(CTX_DS_SNAP),
            Item::new(&of_kind("zfs_create.menu_clone", "zfs", "ZFS"))
                .enabled(ds.as_ref().is_some_and(|d| can_write && d.1.kind == DatasetKind::Snapshot))
                .cmd(CTX_DS_CLONE),
            Item::sep(),
            Item::new(&of_kind("zfs_create.menu_destroy", "zfs", "ZFS"))
                .enabled(ds.as_ref().is_some_and(|d| can_write && !d.1.is_pool_root))
                .danger(true)
                .cmd(CTX_DS_DESTROY),
        ];
        let mut items = vec![
            Item::new(&t("menu.file.extract"))
                .enabled(has_sel)
                .tip(&t("dialog.extract_hint"))
                .cmd(CMD_EXTRACT),
            Item::new(&t("menu.file.edit"))
                .enabled(can_write && app.can_verify() && single)
                .tip(&t("dialog.edit_hint"))
                .cmd(CMD_EDIT),
            Item::sep(),
            Item::new(&t("menu.new")).sub(new),
            Item::new(&t("menu.file.import")).enabled(can_write).cmd(CMD_IMPORT),
            Item::sep(),
            Item::new(&format!("{}\tF2", t("menu.file.rename")))
                .enabled(can_write && has_sel && single)
                .cmd(CMD_RENAME),
            Item::new(&t("menu.file.move")).enabled(can_write && has_sel).cmd(CTX_MOVE),
            Item::new(&of_kind("xfsw.reflink_menu", "xfs", "XFS"))
                .enabled(can_write && has_sel && single && app.can_reflink())
                .cmd(CTX_REFLINK),
            Item::sep(),
            Item::new(&format!("{}\tDel", t("menu.file.delete")))
                .enabled(can_write && has_sel)
                .danger(true)
                .cmd(CMD_DELETE),
            Item::sep(),
            Item::new(&t("menu.check")).sub(check),
            Item::new("ZFS").sub(zfs),
            Item::sep(),
            Item::new(&format!("{}\tAlt+Enter", t("menu.file.properties")))
                .enabled(one)
                .cmd(CMD_PROPERTIES),
        ];
        // One line says why the writing items are greyed, not each of them.
        if !can_write {
            items.splice(0..0, [Item::new(&t("menu.read_only")).enabled(false), Item::sep()]);
        }
        items
    })
}

fn run_file_menu(tag: u16) {
    match tag {
        CMD_EXTRACT | CMD_IMPORT | CMD_NEWFOLDER | CMD_RENAME | CMD_PROPERTIES | CMD_DELETE
        | CMD_VERIFY | CMD_EDIT => do_command(tag),
        CTX_SUBVOLUME | CTX_DS_NEW | CTX_DS_SNAP | CTX_DS_CLONE | CTX_DS_DESTROY
        | CTX_SYMLINK | CTX_HARDLINK | CTX_REFLINK | CTX_MOVE | CTX_COMPARE
            if is_working() => explain_wait(),
        CTX_SUBVOLUME => dialogs::ask_new_subvolume(),
        CTX_DS_NEW | CTX_DS_SNAP | CTX_DS_CLONE | CTX_DS_DESTROY => {
            let Some((path, info)) = with_app(|app| app.dataset_target()) else {
                return;
            };
            match tag {
                CTX_DS_NEW => dialogs::ask_new_dataset(&path),
                CTX_DS_SNAP => dialogs::ask_snapshot(&path),
                CTX_DS_CLONE => dialogs::ask_clone(&path),
                _ => dialogs::confirm_destroy(&path, &info.name, info.kind == DatasetKind::Snapshot),
            }
        }
        CTX_SYMLINK if !several_marked() => {
            let (target, at) = link_paths("link");
            dialogs::ask_symlink(&target, &at);
        }
        CTX_HARDLINK if !several_marked() => {
            let (source, at) = link_paths("link");
            dialogs::ask_hard_link(&source, &at);
        }
        CTX_REFLINK if !several_marked() => {
            let (source, at) = link_paths("copy");
            dialogs::ask_reflink(&source, &at);
        }
        CTX_MOVE => {
            let folder = with_app(|app| app.current_path());
            dialogs::ask_move(&folder);
        }
        CTX_COMPARE if !several_marked() => {
            if let Some(path) = dialogs::any_file(&tr("menu.tools.compare")) {
                send_job(Job::Change(TaskOp::Compare(path)));
            }
        }
        _ => {}
    }
}

/// The menu of the program (the "..." button).
pub fn show_app_menu(x: i32, y: i32) {
    let items = with_app(|app| {
        let t = |k: &str| app.ui.lang.tr(k);
        let open = app.session.target.is_some();
        vec![
            // One refresh: the folder on screen with a volume open, the disks
            // on the start page.
            Item::new(&format!("{}\tF5", t("menu.view.refresh"))).cmd(CMD_REOPEN),
            Item::new(&format!("{}\tCtrl+L", t("ui.open_path"))).cmd(CMD_OPEN_PATH),
            Item::new(&t("img_lock.menu")).cmd(CMD_CREATE_IMAGE),
            Item::sep(),
            Item::new(&format!("{}\tCtrl+W", t("ui.close_volume")))
                .enabled(open)
                .cmd(CMD_CLOSE_VOLUME),
            Item::sep(),
            Item::new(&format!("{}\tCtrl+I", t("menu.view.info")))
                .enabled(open)
                .cmd(CMD_VOLUME_INFO),
            Item::new(&t("recover.menu")).enabled(app.can_undelete()).cmd(CMD_RECOVER),
            Item::new(&t("ui.mount_menu")).enabled(open).cmd(CMD_MOUNT),
            Item::new(&t("ui.mount_list_menu"))
                .enabled(crate::mountwin::running())
                .cmd(CMD_MOUNT_WINDOW),
            Item::new(&format!("{}\tF3", t("menu.view.preview")))
                .checked(app.ui.show_preview)
                .cmd(CMD_TOGGLE_PREVIEW),
            Item::new(&format!("{}\tF4", t("menu.view.log")))
                .checked(app.ui.show_log)
                .cmd(CMD_TOGGLE_LOG),
            Item::sep(),
            Item::new(&t("page.appearance")).sub(
                [
                    (
                        "menu.view.theme.system",
                        rawfscore::theme::ThemeChoice::System,
                        CMD_THEME_SYSTEM,
                    ),
                    (
                        "menu.view.theme.light",
                        rawfscore::theme::ThemeChoice::Light,
                        CMD_THEME_LIGHT,
                    ),
                    (
                        "menu.view.theme.dark",
                        rawfscore::theme::ThemeChoice::Dark,
                        CMD_THEME_DARK,
                    ),
                ]
                .map(|(key, choice, cmd)| {
                    Item::new(&t(key)).checked(app.ui.theme == choice).cmd(cmd)
                })
                .into(),
            ),
            Item::new(&t("page.language")).cmd(CTX_LANGUAGE).sub(
                rawfscore::lang::SUPPORTED
                    .iter()
                    .zip(rawfscore::lang::DISPLAY_NAMES)
                    .map(|(tag, name)| {
                        Item::new(&format!("{name}\t{tag}")).checked(app.ui.locale == *tag)
                    })
                    .collect(),
            ),
            Item::new(&format!("{}\tF1", t("page.help"))).cmd(CMD_HELP),
            Item::new(&t("page.about")).cmd(CTX_ABOUT),
            Item::new(&t("ui.open_logs")).cmd(CMD_OPEN_LOGS),
            Item::sep(),
            Item::new(&t("menu.file.exit")).cmd(CMD_EXIT),
        ]
    });
    let tags: Vec<(u16, Vec<u16>)> = items
        .iter()
        .map(|i| (i.cmd, i.sub.iter().map(|s| s.cmd).collect()))
        .collect();
    let Some((picked, sub)) = menu::pick_nested(items, x, y, theme::s(240)) else {
        return;
    };
    let (cmd, subs) = &tags[picked];
    match (*cmd, sub) {
        (CTX_LANGUAGE, Some(i)) => set_language(i),
        (_, Some(i)) => do_command(subs[i]),
        (CTX_ABOUT, None) => select_page(ABOUT_PAGE),
        (cmd, None) => do_command(cmd),
    }
}
