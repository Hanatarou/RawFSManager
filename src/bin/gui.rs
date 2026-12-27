//! Raw FS Manager — GUI entry point (Windows).
//!
//! One executable, no console: the subsystem attribute below keeps the black
//! prompt window from appearing (the user starts the exe and gets the
//! program window, nothing else). Everything is painted with GDI/GDI+ in the
//! DefenderManager style; the engine (this workspace's library) has no
//! Windows dependency.
#![windows_subsystem = "windows"]
// Every window procedure in this crate is an `unsafe extern "system" fn` by
// Win32 contract, and every statement inside them is a deliberate, plain FFI
// call (the reference program keeps the same discipline). The lint would ask
// for an `unsafe` block around each line of every proc.
#![allow(unsafe_op_in_unsafe_fn)]

#[cfg(windows)]
#[path = "gui/appwin.rs"]
mod appwin;
#[cfg(windows)]
#[path = "gui/com.rs"]
mod com;

#[cfg(windows)]
#[path = "gui/crashlog.rs"]
mod crashlog;
#[cfg(windows)]
#[path = "gui/dialogs.rs"]
mod dialogs;
#[cfg(windows)]
#[path = "gui/dirstat.rs"]
mod dirstat;
#[cfg(windows)]
#[path = "gui/dragout.rs"]
mod dragout;
#[cfg(windows)]
#[path = "gui/dropin.rs"]
mod dropin;
#[cfg(windows)]
#[path = "gui/helper.rs"]
mod helper;
#[cfg(windows)]
#[path = "gui/peer.rs"]
mod peer;

#[cfg(windows)]
#[path = "gui/conflictbox.rs"]
mod conflictbox;
#[cfg(windows)]
#[path = "gui/dragtarget.rs"]
mod dragtarget;
#[cfg(windows)]
#[path = "gui/draw.rs"]
mod draw;
#[cfg(windows)]
#[path = "gui/filelist.rs"]
mod filelist;
#[cfg(windows)]
#[path = "gui/folderpick.rs"]
mod folderpick;
#[cfg(windows)]
#[path = "gui/keybox.rs"]
mod keybox;
#[cfg(windows)]
#[path = "gui/imgdlg.rs"]
mod imgdlg;
#[cfg(windows)]
#[path = "gui/volinfo.rs"]
mod volinfo;
#[cfg(windows)]
#[path = "gui/undelwin.rs"]
mod undelwin;
#[cfg(windows)]
#[path = "gui/mountwin.rs"]
mod mountwin;
#[cfg(windows)]
#[path = "gui/mountwin_list.rs"]
mod mountwin_list;
#[cfg(windows)]
#[path = "gui/logcard.rs"]
mod logcard;
#[cfg(windows)]
#[path = "gui/resultscard.rs"]
mod resultscard;
#[cfg(windows)]
#[path = "gui/searchbar.rs"]
mod searchbar;
#[cfg(windows)]
#[path = "gui/menu.rs"]
mod menu;
#[cfg(windows)]
#[path = "gui/msgbox.rs"]
mod msgbox;
#[cfg(windows)]
#[path = "gui/pagescard.rs"]
mod pagescard;
#[cfg(windows)]
#[path = "gui/permdialog.rs"]
mod permdialog;
#[cfg(windows)]
#[path = "gui/previewcard.rs"]
mod previewcard;
#[cfg(windows)]
#[path = "gui/progress.rs"]
mod progress;
#[cfg(windows)]
#[path = "gui/running.rs"]
mod running;
#[cfg(windows)]
#[path = "gui/shell.rs"]
mod shell;
#[cfg(windows)]
#[path = "gui/start.rs"]
mod start;
#[cfg(windows)]
#[path = "gui/theme.rs"]
mod theme;
#[cfg(windows)]
#[path = "gui/topbar.rs"]
mod topbar;
#[cfg(windows)]
#[path = "gui/util.rs"]
mod util;
#[cfg(windows)]
#[path = "gui/vfiles.rs"]
mod vfiles;

fn main() {
    #[cfg(windows)]
    {
        // The elevated copy that opens disks for the window: no window of
        // its own.
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.first().is_some_and(|a| a == helper::FLAG) {
            std::process::exit(helper::run(&args[1..]));
        }
        helper::install();
        rawfscore::applog::init();
        crashlog::install();
        appwin::run();
    }

    #[cfg(not(windows))]
    {
        // The Windows GUI is the only front end; on other platforms the
        // engine is still built (the tests run there).
        eprintln!(
            "Raw FS Manager: the GUI is Windows-only ({}).",
            rawfscore::APP_VERSION
        );
        std::process::exit(1);
    }
}
