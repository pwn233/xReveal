//! The app icon following the Accent (#305): WM_SETICON on the main window, so the title bar,
//! the taskbar button and Alt-Tab all follow. Explorer, Start-menu and pinned shortcuts keep
//! the exe's own icon (ticket #304).
//!
//! Pinning from the running button (#305, 2026-12-23) builds the pinned shortcut from the
//! window's relaunch properties, so `set_relaunch` points them at an on-disk copy of the
//! current accent's .ico, kept at one stable path and rewritten when the accent changes.
//!
//! The icons come from the PNG entries of committed .ico files, handed to
//! `CreateIconFromResourceEx` — no new image decoder. Violet reads the exe's very own
//! packaging/windows/xreveal.ico, so the violet icon is the shipped one down to the bytes.

use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, DestroyIcon, GetSystemMetrics, SendMessageW, SetClassLongPtrW, HICON, ICON_BIG,
    ICON_SMALL, LR_DEFAULTSIZE, GCLP_HICON, GCLP_HICONSM, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON,
    WM_SETICON,
};
use windows::Win32::Foundation::{LPARAM, WPARAM};

use crate::setup::Accent;

/// The icon sources: violet is the shipped exe icon itself; the accents are the committed
/// runtime .ico files (scripts/make-accent-icons.py, scripts/make-icons.sh).
fn ico(accent: Accent) -> &'static [u8] {
    match accent {
        Accent::Violet => include_bytes!("../../../packaging/windows/xreveal.ico").as_slice(),
        Accent::Blue => include_bytes!("../../../assets/icons/blue.ico").as_slice(),
        Accent::Teal => include_bytes!("../../../assets/icons/teal.ico").as_slice(),
        Accent::Green => include_bytes!("../../../assets/icons/green.ico").as_slice(),
        Accent::Amber => include_bytes!("../../../assets/icons/amber.ico").as_slice(),
        Accent::Pink => include_bytes!("../../../assets/icons/pink.ico").as_slice(),
    }
}

/// The PNG entry closest to `side`, the larger one on a tie, so scaling shrinks rather than
/// grows. An .ico directory is a 6-byte header, then 16-byte entries (width, height, colours,
/// reserved, planes, bits per pixel, size, offset) over the images themselves; a width byte of
/// 0 means 256.
fn png_entry(ico: &'static [u8], side: i32) -> Option<&'static [u8]> {
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let mut best: Option<(i32, usize)> = None;
    for i in 0..count {
        let at = 6 + 16 * i;
        let width = if ico[at] == 0 { 256 } else { ico[at] as i32 };
        let better = match best {
            None => true,
            Some((w, _)) => {
                let d = (width - side).abs();
                let dw = (w - side).abs();
                d != dw && d < dw || d == dw && width > w
            }
        };
        if better {
            best = Some((width, at));
        }
    }
    let (_, at) = best?;
    let size = u32::from_le_bytes(ico[at + 8..at + 12].try_into().ok()?) as usize;
    let offset = u32::from_le_bytes(ico[at + 12..at + 16].try_into().ok()?) as usize;
    if offset + size > ico.len() {
        return None;
    }
    Some(&ico[offset..offset + size])
}

/// One HICON at the system's icon size, from the PNG entry nearest `cx`.
fn icon(ico: &'static [u8], cx: i32, cy: i32) -> Option<HICON> {
    let png = png_entry(ico, cx)?;
    unsafe { CreateIconFromResourceEx(png, true, 0x00030000, cx, cy, LR_DEFAULTSIZE).ok() }
}

/// The icons xReveal is currently showing, so the previous pair can go when an accent lands.
static SHOWN: [AtomicIsize; 2] = [AtomicIsize::new(0), AtomicIsize::new(0)];

/// Shows `accent`'s icon on `window`: big for Alt-Tab, small for the title bar and the
/// taskbar button. The **class** icons are set too — the taskbar's grouping button uses the
/// window class's icon (registered with the exe's violet), and WM_SETICON alone doesn't reach
/// it; spotted live on the reference PC (amber run, violet taskbar button). Call on the main
/// thread.
pub fn apply(window: HWND, accent: Accent) {
    let ico = ico(accent);
    let (cx, cy) = unsafe { (GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON)) };
    let (sx, sy) = unsafe { (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)) };
    let big = icon(ico, cx, cy);
    let small = icon(ico, sx, sy);
    unsafe {
        if let Some(icon) = big {
            SendMessageW(window, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(icon.0 as isize)));
        }
        if let Some(icon) = small {
            SendMessageW(window, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(icon.0 as isize)));
        }
        // The class swap returns the previous class icon; destroying the one we installed last
        // time is right, and destroying the exe's original (a shared resource icon) is a no-op.
        let old_big = SetClassLongPtrW(window, GCLP_HICON, big.map_or(0, |i| i.0 as isize));
        let old_small = SetClassLongPtrW(window, GCLP_HICONSM, small.map_or(0, |i| i.0 as isize));
        let _ = (old_big, old_small);
    }
    for (slot, icon) in SHOWN.iter().zip([big, small]) {
        let old = slot.swap(icon.map_or(0, |i| i.0 as isize), Ordering::Relaxed);
        if old != 0 {
            unsafe { let _ = DestroyIcon(HICON(old as *mut _)); };
        }
    }
}

/// AppUserModel property keys (propkey.h): one format ID, a pid each. Defined here so the
/// windows crate's EnhancedStorage feature isn't pulled in for four constants.
const AUMID_FMTID: windows::core::GUID = windows::core::GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3);
const RELAUNCH_COMMAND: u32 = 2;
const RELAUNCH_ICON_RESOURCE: u32 = 3;
const RELAUNCH_DISPLAY_NAME: u32 = 4;
const APP_USER_MODEL_ID: u32 = 5;

/// The name every relaunch icon file starts with, so xReveal's own pins can be told apart.
const RELAUNCH_ICON_PREFIX: &str = "taskbar-icon";

/// The relaunch icon for `accent`: one file per accent in the settings folder. A path that
/// changes with the accent is what makes the shell refresh its images: one stable path whose
/// bytes were rewritten left the taskbar menu's header on the first accent (its image is cached
/// by path, and an unchanged property gave the shell no reason to look again — seen live).
fn relaunch_icon_path(accent: Accent) -> Option<std::path::PathBuf> {
    let name = format!("{RELAUNCH_ICON_PREFIX}-{}.ico", format!("{accent:?}").to_lowercase());
    crate::crash::folder().map(|dir| dir.join(name))
}

/// Points the window's relaunch properties at the current accent (#305): Windows builds a pin
/// made from the running button out of them — the AUMID (the same `xReveal.icon` the process
/// set in main), the exe to relaunch, a display name and the icon file. Without them the pin
/// took the exe's own violet icon whatever the accent, and the running button, grouped under
/// the pin, showed violet too (spotted live, 2026-12-23). When the accent changes, xReveal's
/// existing pins are repointed at the new accent's file, so they follow. Call on the main
/// thread.
pub fn set_relaunch(window: HWND, accent: Accent) {
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
    let Some(path) = relaunch_icon_path(accent) else { return };
    let bytes = ico(accent);
    if std::fs::read(&path).ok().as_deref() != Some(bytes) && std::fs::write(&path, bytes).is_err() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let key = |pid| PROPERTYKEY { fmtid: AUMID_FMTID, pid };
    unsafe {
        let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(window) else { return };
        let _ = set_string(&store, &key(APP_USER_MODEL_ID), "xReveal.icon");
        let _ = set_string(&store, &key(RELAUNCH_COMMAND), &format!("\"{}\"", exe.display()));
        let _ = set_string(&store, &key(RELAUNCH_DISPLAY_NAME), "xReveal");
        let _ = set_string(&store, &key(RELAUNCH_ICON_RESOURCE), &format!("{},0", path.display()));
        let _ = store.Commit();
    }
    // xReveal's shortcuts still showing another accent — a pin, or the one Windows leaves
    // behind after an unpin, which goes on deciding the running button's image: point each at
    // this accent's file. The order is what worked live (2026-12-23): drop the shell's cached
    // images first (ASSOCCHANGED), then re-save each shortcut and say it changed, so the
    // taskbar re-reads it. Re-saving before the refresh left the button on the old accent.
    let Some(folder) = path.parent() else { return };
    let ours = folder.join(RELAUNCH_ICON_PREFIX);
    let current = path.to_string_lossy().to_string();
    let stale: Vec<_> = pinned_shortcuts(&ours).into_iter().filter(|lnk| !std::fs::read(lnk).is_ok_and(|bytes| mentions(&bytes, &current))).collect();
    if stale.is_empty() {
        return;
    }
    use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNE_UPDATEITEM, SHCNF_IDLIST, SHCNF_PATHW};
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    for lnk in stale {
        if unsafe { repoint_icon(&lnk, &path) }.is_ok() {
            let wide = windows::core::HSTRING::from(lnk.as_os_str());
            unsafe { SHChangeNotify(SHCNE_UPDATEITEM, SHCNF_PATHW, Some(wide.as_ptr().cast()), None) };
        }
    }
}

/// Rewrites one shortcut's icon location through the shell's own shortcut object (Load,
/// SetIconLocation, Save), as Explorer's Properties dialog would.
unsafe fn repoint_icon(lnk: &std::path::Path, icon: &std::path::Path) -> windows::core::Result<()> {
    use windows::core::{Interface, HSTRING, PCWSTR};
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, STGM_READWRITE};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    // COM is usually up on the UI thread already; a successful call here is balanced below.
    let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let result = (|| unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let file: IPersistFile = link.cast()?;
        let lnk = HSTRING::from(lnk.as_os_str());
        file.Load(PCWSTR(lnk.as_ptr()), STGM_READWRITE)?;
        let icon = HSTRING::from(icon.as_os_str());
        link.SetIconLocation(PCWSTR(icon.as_ptr()), 0)?;
        file.Save(PCWSTR(lnk.as_ptr()), true)
    })();
    if init.is_ok() {
        unsafe { CoUninitialize() };
    }
    result
}

/// xReveal's own pinned shortcuts: the taskbar's pin folders' .lnk files whose icon path
/// starts with `icon_prefix` (only a pin made from xReveal's relaunch properties points there,
/// so nothing else is ever touched). Windows 11 keeps a pin made from a running button under
/// `ImplicitAppShortcuts\<hash>\`, a classic pin directly in `TaskBar\`.
fn pinned_shortcuts(icon_prefix: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Some(appdata) = std::env::var_os("APPDATA") else { return Vec::new() };
    let pinned = std::path::PathBuf::from(appdata).join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned");
    let mut folders = vec![pinned.join("TaskBar")];
    if let Ok(entries) = std::fs::read_dir(pinned.join("ImplicitAppShortcuts")) {
        folders.extend(entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
    }
    let needle = icon_prefix.to_string_lossy().to_string();
    folders
        .iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|entries| entries.flatten().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")))
        .filter(|p| std::fs::read(p).is_ok_and(|bytes| mentions(&bytes, &needle)))
        .collect()
}

/// Whether a shortcut's bytes carry `text` — .lnk string data is UTF-16LE (ANSI in old ones).
fn mentions(bytes: &[u8], text: &str) -> bool {
    let wide: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let find = |needle: &[u8]| !needle.is_empty() && bytes.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle));
    find(&wide) || find(text.as_bytes())
}

/// A string property, as the shell wants it: VT_LPWSTR, the string owned by COM's allocator.
unsafe fn set_string(store: &windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore, key: &windows::Win32::Foundation::PROPERTYKEY, value: &str) -> windows::core::Result<()> {
    use std::mem::ManuallyDrop;
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
    use windows::Win32::System::Variant::VT_LPWSTR;
    let text = windows::core::HSTRING::from(value);
    let owned = unsafe { windows::Win32::UI::Shell::SHStrDupW(windows::core::PCWSTR(text.as_ptr()))? };
    let mut pv = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 { vt: VT_LPWSTR, wReserved1: 0, wReserved2: 0, wReserved3: 0, Anonymous: PROPVARIANT_0_0_0 { pwszVal: owned } }),
        },
    };
    let result = unsafe { store.SetValue(key, &pv) };
    unsafe { let _ = PropVariantClear(&mut pv); };
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_shortcut_is_ours_only_when_it_names_our_icon_file() {
        let ours = r"C:\Users\a\AppData\Local\xReveal\taskbar-icon.ico";
        let wide = |s: &str| s.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        let mut lnk = b"L\0\0\0 header ".to_vec();
        lnk.extend(wide(&format!("{ours},0")));
        assert!(super::mentions(&lnk, ours));
        // Windows paths compare case-insensitively.
        assert!(super::mentions(&wide(&ours.to_uppercase()), ours));
        assert!(!super::mentions(&wide(r"C:\Program Files\Other\app.exe,0"), ours));
        assert!(!super::mentions(&[], ours));
    }
}
