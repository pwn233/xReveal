//! Keeps the display awake while the picture is live (#215): `SetThreadExecutionState` with
//! `ES_DISPLAY_REQUIRED`, held for as long as the value lives. Only the display's idle timeout:
//! the PC still sleeps when asked. The state belongs to the thread that set it, so the value is
//! made and dropped on the UI thread (it isn't `Send`).

use std::marker::PhantomData;
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, SetThreadExecutionState};

pub struct DisplayAwake(PhantomData<*const ()>);

impl DisplayAwake {
    /// Sets the state, or `None` if Windows refused it (the display then sleeps as usual).
    pub fn hold() -> Option<Self> {
        // SAFETY: plain flags, no pointers.
        let previous = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED) };
        (previous.0 != 0).then_some(Self(PhantomData))
    }
}

impl Drop for DisplayAwake {
    fn drop(&mut self) {
        // SAFETY: as above; `ES_CONTINUOUS` alone clears what `hold` set on this thread.
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    }
}

/// Stay awake (#256): a power request that keeps both the screen and the computer awake for as
/// long as the value lives, on every screen. Process-wide, unlike `DisplayAwake`, and shown with
/// its reason in `powercfg /requests`. A lid close or Sleep still sleeps the PC; on a Modern
/// Standby laptop on battery, Windows ends it 5 minutes after its own sleep timeout.
pub struct StayAwake {
    request: windows::Win32::Foundation::HANDLE,
    /// The reason string, kept for as long as the request that points at it.
    _reason: Vec<u16>,
}

impl StayAwake {
    /// Makes the request and sets it for the system and the display, or `None` if Windows refused.
    pub fn hold() -> Option<Self> {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Power::{PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired, PowerSetRequest};
        use windows::Win32::System::Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0};
        use windows::core::PWSTR;

        let mut reason: Vec<u16> = super::super::STAY_AWAKE_REASON.encode_utf16().chain([0]).collect();
        let context = REASON_CONTEXT {
            Version: 0, // POWER_REQUEST_CONTEXT_VERSION
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(reason.as_mut_ptr()) },
        };
        // SAFETY: `context` and the string it points at outlive the call.
        let request = unsafe { PowerCreateRequest(&context) }.ok()?;
        // SAFETY: `request` is the handle just made.
        let set = unsafe { PowerSetRequest(request, PowerRequestSystemRequired).and_then(|()| PowerSetRequest(request, PowerRequestDisplayRequired)) };
        if set.is_err() {
            // SAFETY: closed once; closing also ends any part of the request that was set.
            let _ = unsafe { CloseHandle(request) };
            return None;
        }
        Some(Self { request, _reason: reason })
    }
}

impl Drop for StayAwake {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Power::{PowerClearRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired};
        // SAFETY: the handle came from PowerCreateRequest; cleared, then closed once.
        unsafe {
            let _ = PowerClearRequest(self.request, PowerRequestSystemRequired);
            let _ = PowerClearRequest(self.request, PowerRequestDisplayRequired);
            let _ = CloseHandle(self.request);
        }
    }
}
