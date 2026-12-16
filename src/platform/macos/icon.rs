//! The app icon following the Accent (#305): NSApplication's applicationIconImage, so the Dock
//! follows. Apple calls the change temporary — once xReveal quits, the bundle's own icon
//! returns (ticket #304, where persistence was considered and dropped).

use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::{NSApplication, NSImage};
use objc2_foundation::NSData;

use crate::setup::Accent;

/// The Dock's icon sources: violet is today's icon rasterised with its exact colours; the
/// accents are the committed runtime images (scripts/make-accent-icons.py). The bundle's
/// AppIcon.icns stays violet — the app's own icon, shown whenever xReveal isn't running.
fn png(accent: Accent) -> &'static [u8] {
    match accent {
        Accent::Violet => include_bytes!("../../../assets/icons/violet.png").as_slice(),
        Accent::Blue => include_bytes!("../../../assets/icons/blue.png").as_slice(),
        Accent::Teal => include_bytes!("../../../assets/icons/teal.png").as_slice(),
        Accent::Green => include_bytes!("../../../assets/icons/green.png").as_slice(),
        Accent::Amber => include_bytes!("../../../assets/icons/amber.png").as_slice(),
        Accent::Pink => include_bytes!("../../../assets/icons/pink.png").as_slice(),
    }
}

/// Shows `accent`'s icon in the Dock. Call on the main thread.
pub fn apply(accent: Accent) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let data = NSData::with_bytes(png(accent));
    let Some(icon) = (unsafe { NSImage::initWithData(NSImage::alloc(), &data) }) else { return };
    unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&icon)) };
}
