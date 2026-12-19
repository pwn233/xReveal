//! The app icon following the Accent (#305): WM_SETICON on the main window, so the title bar,
//! the taskbar button and Alt-Tab all follow. Explorer, Start-menu and pinned shortcuts keep
//! the exe's own icon (ticket #304).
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
