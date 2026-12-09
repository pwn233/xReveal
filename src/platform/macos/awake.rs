//! Keeps the display awake while the picture is live (#215): an IOKit power assertion,
//! `PreventUserIdleDisplaySleep`, held for as long as the value lives. Only the display's idle sleep:
//! the Mac still sleeps on a lid close or when asked.

use objc2_core_foundation::CFString;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(assertion_type: *const CFString, level: u32, name: *const CFString, id: *mut u32) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

/// `kIOPMAssertionLevelOn`.
const LEVEL_ON: u32 = 255;

pub struct DisplayAwake(u32);

impl DisplayAwake {
    /// Takes the assertion, or `None` if macOS refused it (the display then sleeps as usual).
    pub fn hold() -> Option<Self> {
        let kind = CFString::from_static_str("PreventUserIdleDisplaySleep");
        let name = CFString::from_static_str("xReveal is showing the picture from your capture card");
        let mut id = 0;
        // SAFETY: both strings are CFStringRefs alive for the call; `id` is the u32 out-parameter.
        let status = unsafe { IOPMAssertionCreateWithName(&*kind, LEVEL_ON, &*name, &mut id) };
        (status == 0).then_some(Self(id))
    }
}

impl Drop for DisplayAwake {
    fn drop(&mut self) {
        // SAFETY: the id came from IOPMAssertionCreateWithName and is released once.
        unsafe { IOPMAssertionRelease(self.0) };
    }
}

/// Stay awake (#256): two assertions, `PreventUserIdleSystemSleep` and
/// `PreventUserIdleDisplaySleep`, held for as long as the value lives, on every screen. Shown
/// with their reason in `pmset -g assertions`. A lid close or Sleep still sleeps the Mac.
pub struct StayAwake([u32; 2]);

impl StayAwake {
    /// Takes both assertions, or `None` if macOS refused either (any taken is given back).
    pub fn hold() -> Option<Self> {
        let system = assertion("PreventUserIdleSystemSleep")?;
        match assertion("PreventUserIdleDisplaySleep") {
            Some(display) => Some(Self([system, display])),
            None => {
                // SAFETY: the id came from IOPMAssertionCreateWithName and is released once.
                unsafe { IOPMAssertionRelease(system) };
                None
            }
        }
    }
}

impl Drop for StayAwake {
    fn drop(&mut self) {
        for id in self.0 {
            // SAFETY: each id came from IOPMAssertionCreateWithName and is released once.
            unsafe { IOPMAssertionRelease(id) };
        }
    }
}

/// Takes one assertion of `kind` with Stay awake's reason.
fn assertion(kind: &'static str) -> Option<u32> {
    let kind = CFString::from_static_str(kind);
    let name = CFString::from_static_str(super::super::STAY_AWAKE_REASON);
    let mut id = 0;
    // SAFETY: both strings are CFStringRefs alive for the call; `id` is the u32 out-parameter.
    let status = unsafe { IOPMAssertionCreateWithName(&*kind, LEVEL_ON, &*name, &mut id) };
    (status == 0).then_some(id)
}
