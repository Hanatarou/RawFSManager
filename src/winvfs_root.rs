//! The sync root of the folder of the views, registered the way the platform documents for a
//! cloud storage provider: `StorageProviderSyncRootManager.Register` with a
//! `StorageProviderSyncRootInfo` (the call OneDrive's own provider model
//! uses). That one call registers the folder with the Cloud Files API and
//! with the shell, which is what gives the view its entry in the navigation
//! pane of Explorer (one entry, `RawFSManager`, with the views inside it);
//! nothing is written to the registry by hand.
//!
//! The call runs on a thread of its own that joins the multithreaded
//! apartment, so it never waits on a window thread.

use crate::winvfs_core::wide;
use std::path::Path;
use windows::Storage::Provider::{
    StorageProviderHardlinkPolicy, StorageProviderHydrationPolicy, StorageProviderHydrationPolicyModifier,
    StorageProviderInSyncPolicy, StorageProviderPopulationPolicy, StorageProviderProtectionMode,
    StorageProviderSyncRootInfo, StorageProviderSyncRootManager,
};
use windows::Storage::{IStorageFolder, StorageFolder};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::{HSTRING, Interface};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_WRITE, RegCloseKey, RegDeleteKeyW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW,
};

/// The provider part of every id (the shell lists sync roots by it).
const PROVIDER: &str = "RawFSManager";
/// The account part of the id (one account: the user of the program).
const ACCOUNT: &str = "User";

/// `E_FAIL`.
const E_FAIL: i32 = 0x8000_4005_u32 as i32;

/// What the first versions wrote by hand for the entry in the pane; it is
/// taken away so that the pane does not show it twice.
const OLD_CLSID: &str = "{5B1F4C6A-8D2E-4F3B-9A71-3C0E2D6B7F85}";

/// `provider!SID!account`: the form the platform asks for.
fn root_id() -> Option<String> {
    Some(format!("{PROVIDER}!{}!{ACCOUNT}", crate::elevate::user_sid()?))
}

/// Runs `f` on a thread that is in the multithreaded apartment.
#[allow(unsafe_code)] // raw FFI by design; the call is SAFETY-commented.
fn in_mta<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    std::thread::Builder::new()
        .name("rawfs-sync-root".into())
        .spawn(move || {
            // Already initialised or another mode is not an error here.
            // SAFETY: plain call; the thread ends with the apartment.
            let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
            f()
        })
        .ok()?
        .join()
        .ok()
}

fn describe(root: &Path, id: &str) -> windows::core::Result<StorageProviderSyncRootInfo> {
    let info = StorageProviderSyncRootInfo::new()?;
    info.SetId(&HSTRING::from(id))?;
    let folder = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(root.as_os_str()))?.join()?;
    info.SetPath(&folder.cast::<IStorageFolder>()?)?;
    info.SetDisplayNameResource(&HSTRING::from(PROVIDER))?;
    if let Ok(exe) = std::env::current_exe() {
        info.SetIconResource(&HSTRING::from(format!("{},0", exe.display())))?;
    }
    info.SetVersion(&HSTRING::from("1.0"))?;
    info.SetHydrationPolicy(StorageProviderHydrationPolicy::Progressive)?;
    info.SetHydrationPolicyModifier(
        StorageProviderHydrationPolicyModifier::StreamingAllowed | StorageProviderHydrationPolicyModifier::AutoDehydrationAllowed,
    )?;
    info.SetPopulationPolicy(StorageProviderPopulationPolicy::Full)?;
    info.SetInSyncPolicy(StorageProviderInSyncPolicy::Default)?;
    info.SetHardlinkPolicy(StorageProviderHardlinkPolicy::None)?;
    info.SetProtectionMode(StorageProviderProtectionMode::Unknown)?;
    info.SetShowSiblingsAsGroup(false)?;
    info.SetAllowPinning(true)?;
    Ok(info)
}

/// Registers `root` (the folder of the views) as a sync root. The error is the
/// HRESULT.
pub fn register(root: &Path) -> Result<(), i32> {
    let Some(id) = root_id() else {
        return Err(E_FAIL); // the user could not be named
    };
    let root = root.to_path_buf();
    let shown = root.display().to_string();
    let result = in_mta(move || {
        let info = describe(&root, &id)?;
        StorageProviderSyncRootManager::Register(&info)
    })
    .unwrap_or_else(|| Err(windows::core::Error::from_hresult(windows::core::HRESULT(E_FAIL))));
    match result {
        Ok(()) => {
            crate::applog::info(&format!("sync root registered for {shown}"));
            Ok(())
        }
        Err(e) => {
            crate::applog::error(&format!("sync root not registered for {shown}: 0x{:08X} {}", e.code().0 as u32, e.message()));
            Err(e.code().0)
        }
    }
}

/// Takes the sync root back from the shell. A root that is not registered is
/// not an error.
pub fn unregister() {
    let Some(id) = root_id() else { return };
    let _ = in_mta(move || StorageProviderSyncRootManager::Unregister(&HSTRING::from(id)));
}

/// Removes what the first versions wrote by hand for the entry in the pane
/// (once per run).
pub fn remove_old_entry() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(remove_old_keys);
}

#[allow(unsafe_code)] // raw FFI by design; each call is SAFETY-commented.
fn remove_old_keys() {
    let class = wide(&format!("Software\\Classes\\CLSID\\{OLD_CLSID}"));
    let ns = wide(&format!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Desktop\\NameSpace\\{OLD_CLSID}"));
    let hide = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\HideDesktopIcons\\NewStartPanel");
    let value = wide(OLD_CLSID);
    // SAFETY: NUL-terminated wide strings that live through the calls.
    unsafe {
        RegDeleteTreeW(HKEY_CURRENT_USER, class.as_ptr());
        RegDeleteKeyW(HKEY_CURRENT_USER, ns.as_ptr());
        let mut h: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, hide.as_ptr(), 0, KEY_WRITE, &mut h) == 0 {
            RegDeleteValueW(h, value.as_ptr());
            RegCloseKey(h);
        }
    }
}
