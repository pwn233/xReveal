# Stay awake: OS calls (issue #255)

Question: which OS calls keep both the computer and the display awake while xReveal is open, and how do they sit beside #215?

Sources: macOS SDK headers on this machine (`IOKit/pwr_mgt/IOPMLib.h`, `Foundation/NSProcessInfo.h`, `man pmset`, `man caffeinate`; the same text Apple publishes), Microsoft Learn pages (URLs inline), and `windows` 0.62.2 source. Claims I could not tie to a primary source are marked **unverified**.

## Today (read from the repo)

- macOS `src/platform/macos/awake.rs`: `IOPMAssertionCreateWithName("PreventUserIdleDisplaySleep", 255, name, &id)`, released in `Drop` by `IOPMAssertionRelease`.
- Windows `src/platform/windows/awake.rs`: `SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED)`, cleared by `SetThreadExecutionState(ES_CONTINUOUS)`. Thread-bound, so the value is `!Send` and lives on the UI thread.
- One holder: `App.display_awake: Option<DisplayAwake>`, set by `keep_display_awake(bool)` in `src/app.rs` (~line 748). It only acts when the wanted state differs from the held state. Already single calls on change, no polling.

## macOS

### Assertion types (IOPMLib.h)

| Type string | What it holds off | Notes from the header |
|---|---|---|
| `PreventUserIdleSystemSleep` (`kIOPMAssertPreventUserIdleSystemSleep`) | System idle sleep. | "The display may dim and idle sleep while [it] is enabled, but the system may not idle sleep. The system may still sleep for lid close, Apple menu, low battery, or other sleep reasons." "No effect if the system is in Dark Wake." |
| `PreventUserIdleDisplaySleep` (`kIOPMAssertPreventUserIdleDisplaySleep`) | Display dimming/off from idle. | "While the display is prevented from dimming, the system cannot go into idle sleep." Display may still sleep for lid close or the machine sleeping. Does not light a display that is already off (`IOPMAssertionDeclareUserActivity` does that). |
| `NoIdleSleepAssertion`, `NoDisplaySleepAssertion` | Legacy names. | Header: deprecated in 10.7, "use PreventUserIdle..." instead. Do not use. |
| `PreventSystemSleep` | Not supported. | Header: deprecated in 10.9, "not supported in any OS X releases". It is also not what the issue wants: a lid close or Sleep must still sleep. |

- Display assertion implies system awake: yes, per the header sentence above. So #215's current assertion already stops idle system sleep while the picture is live. A separate system assertion is still needed for the screens where #215 lets go (No signal, Card unplugged, access screens), and for the case where the display is allowed to sleep but the Mac must not.
- But a system assertion alone does not stop the display turning off: the display may "dim and idle sleep". "Stay awake" needs both assertions.
- Lid close, explicit Sleep (Apple menu / `pmset sleepnow`), low battery: all still sleep the Mac. The header says so for both types. This is the required behaviour.
- Battery: the header gives the "may not be honored on battery" caveat only on the network-client assertion (`IOPMLib.h` ~line 358-361: "IOKit power assertions are suggestions and OS X may not honor them under battery, thermal, or user circumstances"). The two types we use carry no AC-only limit in the header. `man caffeinate`: `-s` (the "system sleep" assertion) "is valid only when system is running on AC power"; `-i` (idle sleep, same as `PreventUserIdleSystemSleep`) and `-d` have no such limit. So use the idle assertion, not `-s`/`PreventSystemSleep`.
- Low Power Mode, clamshell with external display and power: **unverified**. No header or man page covers them. Known behaviour (secondary): closing the lid on a Mac with an external display, power and a keyboard/mouse keeps it awake in clamshell mode; that is the OS's rule and independent of our assertion. The issue says "no battery special case", so no code depends on this. Worth a manual check in the build issue.
- Visibility: `pmset -g assertions` lists processes holding assertions with type and name ("Whenever processes override any system power settings, pmset will list those processes and their power assertions", `man pmset`). Activity Monitor's "Preventing Sleep" column is **unverified** from a primary source here, but is fed by the same assertions. The reason string we pass is what users see, so name it plainly ("xReveal is set to stay awake").
- Crash: assertions are owned by the creating process; the header documents no cleanup call, and `caffeinate` docs say its assertions "persist until caffeinate exits". powerd removing a dead process's assertions is **unverified** in the header text. Practical check: `kill -9` the app and read `pmset -g assertions`. Put this in the build issue's test steps.
- App Nap / minimised window: App Nap throttles timers and CPU of hidden apps; it does not affect a held IOPMAssertion. Holding one is the documented way to say the app is doing something. **Unverified** as to exact wording, but nothing in the headers ties assertions to window visibility. xReveal's own minimise behaviour is independent.

### NSProcessInfo alternative

`beginActivityWithOptions:reason:` with `NSActivityIdleSystemSleepDisabled` (1<<20) and `NSActivityIdleDisplaySleepDisabled` (1<<40) (`NSProcessInfo.h`). Same effect (it creates the IOPM assertions underneath), but it needs an ObjC call and returns an object to end with `endActivity:`. It adds nothing over IOKit, and the repo already links IOKit. Use IOPMAssertion.

## Windows

### SetThreadExecutionState (https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-setthreadexecutionstate)

- `ES_SYSTEM_REQUIRED`: "Forces the system to be in the working state by resetting the system idle timer." `ES_DISPLAY_REQUIRED`: "Forces the display to be on by resetting the display idle timer." `ES_CONTINUOUS`: state "should remain in effect until the next call that uses ES_CONTINUOUS and one of the other state flags is cleared."
- Per thread: it is the "thread's execution requirements". The docs do not state what happens when the thread exits; the state is tracked per thread, which is why #215 holds it on the UI thread.
- "cannot be used to prevent the user from putting the computer to sleep. Applications should respect that the user expects a certain behavior when they close the lid ... or press the power button." That matches the requirement.
- Does not stop the screen saver. Return is the previous state, NULL on failure (the existing `previous.0 != 0` check).
- Single call with `ES_CONTINUOUS`, no polling needed.

### PowerCreateRequest / PowerSetRequest / PowerClearRequest

- https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-powercreaterequest (Win7+): returns a handle, `INVALID_HANDLE_VALUE` on failure; free with `CloseHandle`. Takes a `REASON_CONTEXT`.
- https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-powersetrequest:
  - `PowerRequestDisplayRequired`: display stays on. "A **PowerRequestSystemRequired** must be taken in addition to a **PowerRequestDisplayRequired** to ensure the display stays on and the system does not enter sleep for the duration of the request." So take both.
  - `PowerRequestSystemRequired`: system keeps running instead of sleeping after inactivity.
  - It "increments the count" (set twice needs two clears); the page says to clear as soon as the scenario ends and clean up before the process exits.
  - Not thread-bound: the handle belongs to the process, so any thread can set/clear, and it can live in `App` without `PhantomData<*const ()>`.
- Visible in `powercfg /requests` (https://learn.microsoft.com/en-us/windows-hardware/design/device-experiences/powercfg-command-line-options: "Enumerates application and driver Power Requests"). The reason string is what shows. `SetThreadExecutionState` also appears there (not stated on that page; **unverified** whether it shows the exact caller thread).
- Crash: handle is closed by the kernel when the process dies; request objects are handle-based. Microsoft's page says only to clean up before exit; kernel release on process exit is standard handle behaviour, **unverified** in a power-specific doc. Same manual check as macOS (`powercfg /requests` after killing).

### Modern Standby (S0ix), battery, Sleep, lid

- PowerSetRequest remarks: "On Modern Standby systems on DC power, system and execution required power requests are terminated 5 minutes after the system sleep timeout has expired." "Except for PowerRequestAwayModeRequired on Traditional Sleep (S3) systems, power requests are terminated upon user-initiated system sleep entry (power button, lid close or selecting **Sleep** from the **Start** menu)."
- https://learn.microsoft.com/en-us/windows-hardware/design/device-experiences/prepare-software-for-modern-standby: power requests "block the NoCS phase indefinitely on AC power, and for up to 5 minutes on DC power".
- Consequence: on a Modern Standby laptop on battery, "stay awake" is capped: the system sleep timeout plus 5 minutes after the display is allowed to go off. Neither API avoids it. `SetThreadExecutionState` is documented the same way in practice but its page is silent on Modern Standby, so assume the same cap. The issue says "no battery special case"; the spec should still say on a Modern Standby laptop on battery the OS ends it. The display request itself is not in the 5-minute rule (only system/execution); with Display + System taken together the cap above is what applies.
- Explicit Sleep and lid close: both APIs end up asleep, as required.

### `windows` 0.62 features

- `SetThreadExecutionState` + `ES_*`: `Win32_System_Power` (already used).
- `PowerCreateRequest`, `PowerSetRequest`, `PowerClearRequest`, `POWER_REQUEST_TYPE`, `PowerRequestDisplayRequired` (=0), `PowerRequestSystemRequired` (=1): `Win32_System_Power`. `PowerCreateRequest` is gated by both `Win32_System_Power` and `Win32_System_Threading` (it takes `REASON_CONTEXT`), per `windows-0.62.2/src/Windows/Win32/System/Power/mod.rs:115-117`.
- `REASON_CONTEXT { Version: 0, Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING (1), Reason.SimpleReasonString: PWSTR }` and `POWER_REQUEST_CONTEXT_FLAGS`: `Win32_System_Threading`.
- `CloseHandle`, `HANDLE`: `Win32_Foundation`. `POWER_REQUEST_CONTEXT_VERSION` lives in `Win32_System_SystemServices`, which is not enabled: use literal `0`.
- Result: no Cargo.toml change needed.

## Composition with #215

Option A, two independent holders: keep `DisplayAwake` (#215, unchanged) and add `StayAwake` (new, display + system). They stack with no new logic: on macOS each is its own assertion id (the OS counts assertions per type; both live, `pmset` shows two); on Windows `SetThreadExecutionState` state (UI thread) and a power request object (process) are separate mechanisms. Cost: on Windows the picture-live case has display held twice (harmless, ES_ and a request), and `powercfg /requests` shows two entries. One real trap: `SetThreadExecutionState(ES_CONTINUOUS)` on drop only clears that thread's state, so it cannot cancel a power request. No interference.

Option B, one holder computing "what to hold now": `Wanted { display: bool, system: bool }` = display if (picture live or stay-awake on), system if stay-awake on; the holder diffs against what it holds and calls the OS on change. One `pmset` line per type, cleaner diagnostics, but it rewrites #215's working code and, on Windows, the thread-bound `ES_` state would have to move to a power request to pair with `System`.

Recommendation: A. It is smallest, leaves #215 untouched, and failure of either side is independent (each warns on refusal). Both are "single call on change, no polling": macOS `IOPMAssertionCreateWithName` once per hold and `IOPMAssertionRelease` once per release; Windows `SetThreadExecutionState` once, and `PowerCreateRequest` + two `PowerSetRequest` once, `PowerClearRequest` x2 + `CloseHandle` on release. The setting toggles, and app start (setting is persisted), are the only change points.

## Exact calls per OS

macOS (IOKit already linked; types strings via `CFString::from_static_str`):

```
IOPMAssertionCreateWithName("PreventUserIdleSystemSleep",  255, name, &mut id_sys)
IOPMAssertionCreateWithName("PreventUserIdleDisplaySleep", 255, name, &mut id_disp)
// release: IOPMAssertionRelease(id_sys); IOPMAssertionRelease(id_disp);
```
Reuse the existing extern block. If the display one fails, still keep the system one; log a warning like #215 does.

Windows (no feature change):

```
let reason = REASON_CONTEXT { Version: 0, Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
    Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(wide("xReveal is set to stay awake").as_mut_ptr()) } };
let h = PowerCreateRequest(&reason)?;            // keep `wide` alive through the call
PowerSetRequest(h, PowerRequestSystemRequired)?;
PowerSetRequest(h, PowerRequestDisplayRequired)?;
// release: PowerClearRequest(h, PowerRequestDisplayRequired); PowerClearRequest(h, PowerRequestSystemRequired); CloseHandle(h);
```
Skip `ES_SYSTEM_REQUIRED` via `SetThreadExecutionState`: it works, but is thread-bound and would force the holder onto the UI thread like #215; the request is simpler and `Send`.

## Suggested shape (for the build issue)

1. New module per OS next to `awake.rs`: `StayAwake::hold() -> Option<Self>` with `Drop` (same pattern as `DisplayAwake`; Windows version is `Send`, holds the `HANDLE`).
2. `src/platform/mod.rs`: re-export `StayAwake` under the same cfg lines as `DisplayAwake`.
3. `App`: new field `stay_awake: Option<StayAwake>` and `fn keep_stay_awake(&mut self, on: bool)` copied from `keep_display_awake` (same no-op-if-unchanged check, same warn on refusal). Call it at startup from the persisted setting and when the setting toggles. Not tied to screen state, so every screen is covered.
4. Settings: boolean `stay-awake`, default off, in `setup.toml`; a toggle in the drawer. Docs: §2.8 gets a paragraph next to the #215 one: the two coexist; lid close/Sleep still sleep; on a Modern Standby laptop on battery Windows ends it after the sleep timeout plus 5 minutes.
5. Tests: unit-test the toggle logic only (hold/release on change); manual checks: `pmset -g assertions` / `powercfg /requests` show/hide with the toggle; lid close sleeps; `kill -9` releases; Modern Standby on battery.
