# Research: the app icon following Accent at runtime, and after close

Ticket: [#299](https://github.com/pwn233/xReveal/issues/299) (parent map [#296](https://github.com/pwn233/xReveal/issues/296)). Researched 2026-12-16.

The map's settled line: the icon follows the Accent (the six swatches), never the light/dark Theme; **Violet is exactly today's icon**; no new setting; **while running is the goal** (Windows title bar, taskbar button, Alt-Tab; macOS Dock); persisting after close is researched and adopted only if it's safe with in-place updates and code signing.

Labels: **[primary]** = Microsoft/Apple docs, or a dependency's own source. **[inference]** = my reasoning or arithmetic; no source says it outright. **[hands-on]** = not settled by docs; needs a test on the real machines.

## Answer

- **While running: yes, both OSes, and it's safe.** Windows: `WM_SETICON` (big and small) on the main window's `HWND` reaches the title bar, the taskbar button and Alt-Tab. macOS: `NSApplication.applicationIconImage` changes the Dock tile for the whole app. Neither touches the exe/bundle, the updater, or any signature.
- **Persisting after close: recommend dropping, on both OSes.** No mechanism found is both durable and safe. On Windows every candidate either gets reverted by the installer's own shortcut re-creation, needs the user's pinned shortcuts rewritten, or means editing the exe's resources (unsafe and pointless against the updater). On macOS `NSWorkspace setIcon:forFile:` writes into the signed bundle and is wiped anyway by the bundle-swap update. Details and the least-bad sketch below.
- **Timing: the right colour can be up before anything is visible.** `setup.toml` is loaded before the window exists ([src/main.rs:54](../../src/main.rs) vs the window at line 75), so the remembered Accent is in hand at window creation. On macOS the Dock icon can be set before any window exists at all. Violet — the default and every first run — is today's icon exactly, so the common cases show no flash by construction.
- **Images: pre-render all six accents into the binary** with an extended `scripts/make-icons.sh` (the same Mac-only script that makes today's `.ico`/`.icns`; outputs stay committed). Recolouring at runtime from the one SVG would need an SVG rasteriser xReveal doesn't have. Rough added size: ~55 KB of `.ico` data for Windows (16–64 px set) plus ~0.4–1.5 MB of Dock PNGs for macOS, depending on 512 vs 1024.

## What the icon is today

- `assets/icon/xreveal.svg` (729 B): a 1024×1024 viewBox, a violet rounded-square tile with a two-stop vertical gradient (`#4a3585` → `#2a1d4d`) and the lavender "XL" glyphs (`#d4c6ff`). The tile is inset like macOS app icons.
- **Windows**: `packaging/windows/xreveal.rc` line 2 declares `1 ICON "xreveal.ico"`; `build.rs` compiles it into the exe via `embed-resource`. The `.ico` holds 7 PNG-compressed images — 16, 24, 32, 48, 64, 128 and 256 px — 41 KB total (the 256 px entry alone is 22.5 KB). GPUI loads it once as the window-class icon: `LoadImageW(module, resource id 1, IMAGE_ICON, LR_DEFAULTSIZE)` in gpui-pre-windows' `load_icon()` → `register_window_class` sets `WNDCLASSW.hIcon` (registered once; only the big class icon, no `hIconSm`).
- **macOS**: `AppIcon.icns` (351 KB, 16–1024 px at 1x/2x) copied into `Contents/Resources/`, picked by `Info.plist`'s `CFBundleIconFile = AppIcon` (`NSHighResolutionCapable` is set).
- `scripts/make-icons.sh` regenerates both from the SVG **on a Mac** (AppKit's `NSImage` renders the SVG via `scripts/render-svg.swift`, `iconutil` packs the `.icns`, a small embedded Python packs the `.ico`), and the generated files are committed — builds and CI never run the script. This is the production pipeline to extend.

## Windows

### What WM_SETICON reaches

`WM_SETICON` "associates a new large or small icon with a window. The system displays the large icon in the ALT+TAB dialog box, and the small icon in the window caption" [primary: [WM_SETICON](https://learn.microsoft.com/en-us/windows/win32/winmsg/wm-seticon)].

- **Title bar**: the small icon (`ICON_SMALL`). Live change, no restart needed. In Borderless/Fullscreen window modes there's no caption, so the small icon has nowhere to show — the taskbar and Alt-Tab keep the big one [inference].
- **Taskbar button**: yes — "The window button typically contains the application icon and title" [primary: [The Taskbar](https://learn.microsoft.com/en-us/windows/win32/shell/taskbar)]. The Shell resolves a window's icon by asking the window (`WM_GETICON`, small/big), falling back to the class icon, then to the exe's first icon resource. That order is long-standing behaviour but isn't spelled out on one official page [inference, commonly observed; **hands-on** to confirm the exact fallback xReveal's window hits]. With `WM_SETICON` set, the window-level icon wins over the class icon, so the button follows the Accent live.
- **Alt-Tab**: yes — the big icon, per the quote above.
- **Task Manager**: the Apps list draws windows and follows the window icon; the Processes and Details tabs draw the exe's own resource. Not stated in any doc [**hands-on**].
- **Pinned taskbar button**: see the AppUserModelID section — the pinned shortcut's icon does not change.

Everything `WM_SETICON` **doesn't** reach keeps the exe's embedded icon (violet, by design):

- **Explorer** and file Properties: exe resource.
- **The installer's Start-menu shortcut**: `installer.nsi` creates it with `CreateShortCut "$SMPROGRAMS\xReveal.lnk" "$INSTDIR\xreveal.exe"` and no icon argument, so it resolves to the target exe's first icon.
- **The Uninstall entry**: `DisplayIcon = "$INSTDIR\xreveal.exe"` (installer.nsi line 74) — exe resource again.
- **Task Manager Details**, and anything else that reads the file's resource fork of icons.

These stay violet even while running — that's inherent to "the exe's icon" and exactly what Violet-is-today's-icon makes harmless.

### Pinned taskbar buttons and the AppUserModelID

- xReveal sets **no explicit AppUserModelID** anywhere in `src/` (no `SetCurrentProcessExplicitAppUserModelID`, no `System.AppUserModel.ID` on windows or the shortcut) [verified by search]. Microsoft: explicit IDs are optional; the system then assigns an internal one by heuristics, and an explicit ID "is the only way to guarantee an exact user experience" [primary: [AppUserModelIDs](https://learn.microsoft.com/en-us/windows/win32/shell/appids)].
- With no explicit ID, the pinned shortcut and the running window may be **separate taskbar buttons**; the running one shows the window's icon (accent, live), the pinned one shows the pinned shortcut's icon (violet) [inference from the docs above; **hands-on** on Windows 11]. When the window is launched from the pinned/Start shortcut, Windows' heuristics usually group it onto the pinned button; which icon a grouped button shows (window's vs shortcut's) is exactly the kind of detail the docs leave to heuristics [**hands-on**].
- Making the running window reliably merge with the pin would mean: an explicit AUMID set on the process before any UI (`SetCurrentProcessExplicitAppUserModelID`), the same AUMID written into the shortcut when the installer creates it, and then the taskbar identifies the running app with the pin. That's a real taskbar-identity change (grouping, jump lists, pinning behaviour), well beyond an icon change — flag it as a separate decision if it's ever wanted; the icon feature works without it.

### Launch timing on Windows

- `main.rs`: `setup::Store::open()` ([src/main.rs:54](../../src/main.rs)) runs **before** `open_window` (line 75). The remembered Accent is known when the window is created.
- `XReveal::new` runs inside `open_window`'s build closure and already applies the remembered look there ([src/app.rs:376](../../src/app.rs)) — the `WM_SETICON` call can sit in the same place: the HWND exists (the platform window is created before the build closure runs), and the apply lands before the first frame paints. gpui creates the window visible when `WindowOptions.show` is true (`SetWindowPlacement` right after `CreateWindowExW`), so a cold launch could show violet for a few milliseconds on a non-violet Accent [inference; **hands-on** whether it's perceptible].
- A guaranteed-no-flash path if testing shows one: open with `show: false`, set both icons, then `window.activate()` — gpui-pre-windows stores the placement and shows the window on activate [primary: gpui-pre-windows source].
- Violet (the default, and the only Accent a first run can have) **is** today's exe icon, so the common case has no flash regardless.

### Building the HICONs at runtime

- Embed each accent's `.ico` as `include_bytes!`. Parse the ICO directory in memory (6-byte header, then 16-byte entries with size/offset), pick the entry matching the wanted size, and call **`CreateIconFromResourceEx`** on that entry's bits: it "creates an icon … from resource bits describing the icon", with `LR_DEFAULTSIZE` falling back to `SM_CXICON`/`SM_CYICON` when the desired size is 0 [primary: [CreateIconFromResourceEx](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-createiconfromresourceex)]. Entries in a modern `.ico` may be PNG-compressed; `CreateIconFromResourceEx` is the documented way the shell itself turns RT_ICON bits into `HICON`s. PNG entries inside `.ico` files are Vista-and-later material [inference; **hands-on** one explicit test of PNG entries through this call].
- Send `WM_SETICON` twice per window: `ICON_BIG` with an entry at `GetSystemMetrics(SM_CXICON)` (32 px at 96 DPI) and `ICON_SMALL` at `GetSystemMetrics(SM_CXSICON)` (16 px). Keep 20/24/32/48/64 in the runtime `.ico` so 125–200 % DPI finds an exact match; Alt-Tab at high DPI can want more than 32 [inference; **hands-on**]. Under per-monitor DPI, `GetSystemMetricsForDpi` with the window's DPI is the precise variant [**hands-on** what gpui's manifest declares].
- **`HICON` lifetime**: keep the created handles alive for as long as the window shows them; `DestroyIcon` the replaced ones after the `WM_SETICON` returns, and all of them on quit [inference].
- Today gpui registers the class icon from the exe (once, `WNDCLASSW.hIcon`, no small class icon); `WM_SETICON` overrides per window, so nothing in gpui needs to change [primary: gpui-pre-windows source].

### What can't move on Windows, and what could

- **The exe's icon resource** (Explorer, Properties, the installer shortcut's default, `DisplayIcon`, Task Manager Details): fixed until the exe is replaced. The updater replaces the exe **in place at the same path** — `installer.nsi` does `File "/oname=xreveal.exe" "${EXE}"` into `$INSTDIR` — so these surfaces always show whatever the shipped exe embeds: violet. Editing the resources at runtime is out on three counts: `UpdateResource` can't open the running exe (the file is locked), it would need a helper process, and it breaks any future Authenticode signing while inviting antivirus heuristics [inference]. (Windows ships unsigned today — `scripts/package-windows.ps1` runs no signing — but that's a reason not to *add* a problem, not to rely on it.)
- **The Start-menu shortcut's icon**: `IShellLink::SetIconLocation(path, index)` "sets the location (path and index) of the icon for a Shell link object" [primary: [SetIconLocation](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ishelllinka-seticonlocation)]. It could point the `.lnk` at a per-accent `.ico` under `%LOCALAPPDATA%\xReveal\` — a folder the installer and updater never touch (that's where `setup.toml` lives; the uninstaller leaves it alone). **But**: `installer.nsi` re-runs `CreateShortCut` on **every** install — including every silent in-app update — with no icon argument, which resets the `.lnk` to the exe icon; xReveal would have to re-apply after each update at launch, and the shell's icon cache may need `SHChangeNotify` nudges before it redraws. Possible, fiddly, and it silently reverts whenever an update lands before the re-apply.
- **Pinned taskbar buttons**: the pin is its own `.lnk` in `Quick Launch\User Pinned\TaskBar` (per-user, writable), but Windows caches the pinned button's icon, may not refresh until Explorer restarts, and any unpin/repin reverts to the shortcut's own resolution. Rewriting the user's pins from an app is invasive and the least durable of all the paths.
- **Verdict: drop Windows persistence.** Nothing here is both safe and durable; while-running already covers every surface a person sees while xReveal is open, which is the map's stated goal.

## macOS

### While running

- `NSApplication.applicationIconImage` — Apple's own words: "Assign an image to this property when you want to **temporarily** change the app icon in the dock app tile. The image you provide is scaled as needed so that it fits in the tile. To restore your app's original icon, set this property to nil." [primary: [applicationIconImage](https://developer.apple.com/documentation/appkit/nsapplication/applicationiconimage)]. It's app-wide — one Dock tile, no per-window notion (the drawer/overlay windows make no difference).
- **On quit**: the tile disappears entirely; Finder, Launchpad and any Dock-less surface show the bundle's `AppIcon.icns` (violet). Nothing persists — Apple's word is "temporarily".
- **Reachable from Rust without new dependencies**: objc2-app-kit 0.3.2 (already a macOS dependency) generates `NSApplication::applicationIconImage` and its setter directly [primary: objc2-app-kit source]; `NSApplication::sharedApplication(nil)` is the standard entry, and gpui itself runs on an `NSApplication` subclass (`GPUIApplication`) [primary: gpui-pre-macos source]. No raw `msg_send!` needed. Main thread only.
- **Timing**: set it in the `run` closure right after `setup::Store::open()` ([src/main.rs:54](../../src/main.rs)) — before any window exists. The Dock shows the bundle icon during launch regardless of what the app does; Violet is unchanged; other Accents switch within milliseconds of launch [inference; **hands-on** only if anyone can perceive it].

### setIcon:forFile: (persistence) — why it's dropped

- Apple: `setIcon(_:forFile:options:)` — "Sets the icon for the file or directory at the specified path… The image can be an arbitrary image… The method automatically scales this image (as needed) to generate the icon representations. **The file or folder must exist and be writable by the user.** This method uses the image to set an icon with a size of 512 pixels by 512 pixels." [primary: [setIcon:forFile:options:](https://developer.apple.com/documentation/appkit/nsworkspace/seticon(_:forfile:options:))].
- For a directory it sets the Finder custom-icon flag and stores the icon inside the folder itself (the invisible `Icon` file within the bundle) [commonly known mechanism; **hands-on** to confirm modern behaviour]. Three problems for `xReveal.app`:
  1. **It writes into the bundle — the thing code signing seals.** xReveal's macOS signature is the stable self-signed certificate ("xReveal Self-Signed", `scripts/package-macos.sh` + `release.yml`'s `MACOS_SIGNING_P12`; ad-hoc only as fallback), chosen specifically so Camera/Microphone grants survive updates (#162) — the grant follows the signature's designated requirement. Modifying the bundle after signing is exactly the class of change that puts those grants and Gatekeeper's view of the app at risk; even if the icon file lands outside `Contents/`, a custom-flagged bundle is modified identity-wise [inference; **hands-on** on a signed bundle before anyone reconsiders].
  2. **The update wipes it anyway.** The in-app update renames the running bundle to `xReveal.app.old` and renames the new one in ([src/platform/macos/install.rs](../../src/platform/macos/install.rs)), so persistence survives no update and must be re-applied at launch; what Finder shows between runs then depends on whether the last run re-applied. Launchpad additionally caches bundle icons and is slow to notice changes.
  3. **Undocumented rendering.** Whether Dock/Finder/Launchpad honour a custom icon on an `.app` bundle (vs preferring `CFBundleIconFile`) is not documented and historically inconsistent [**hands-on**; reports vary].
- **Verdict: drop macOS persistence.**

### macOS 26 (Tahoe) tinted and clear appearances

- macOS 26 offers system-wide icon styles — default, dark, clear, tinted, plus a tint colour — in System Settings [secondary: [eclecticlight.co on Tahoe's theming](https://eclecticlight.co/2025/06/22/last-week-on-my-mac-tahoe-the-iconoclast)]. The variants are generated from the new layered Icon Composer `.icon` format in asset catalogs; apps still shipping only a legacy `.icns` get their icon re-framed, and under the non-default styles that's reported to look degraded (grey backdrop, monochrome wash) [secondary: [successfulsoftware.net's Tahoe icon guide](https://successfulsoftware.net/2025/09/26/updating-application-icons-for-macos-26-tahoe-and-liquid-glass); **hands-on** with xReveal's `.icns` on a Tahoe install].
- A runtime `applicationIconImage` is a plain `NSImage`; nothing documents the tint/clear pipeline applying to it. Expect it to draw **as-is, in full colour, in every style** [inference; **hands-on** on macOS 26]. Practical meaning: on a Tinted or Clear system, xReveal's Dock tile shows its accent colour fully while neighbours render tinted — a visible difference, not a functional clash. Note xReveal's existing `.icns` is already re-framed on such systems whether or not this feature ships.
- macOS 26 wasn't available on the reference machines for this research — this whole section needs a hands-on pass on Tahoe.

## Reaching the APIs from GPUI (gpui-kit 0.11)

- xReveal's lock resolves gpui-kit 0.11.0 to **gpui-pre 0.3.14** (classic backend; `gpui-fast` is not enabled). `WindowOptions` has an `icon` field, but it is documented "Icon image (X11 only)" [primary: gpui-pre `platform.rs`]. There is **no** Windows or macOS icon API anywhere in gpui's platform layers: gpui-pre-windows handles no `WM_SETICON`/`WM_GETICON` (grep over its source), and gpui-pre-macos never touches `applicationIconImage`.
- So: reach the native handles directly. The codebase already does exactly this — `platform::raw_window()` ([src/platform/mod.rs](../../src/platform/mod.rs)) calls `HasWindowHandle::window_handle(&gpui_kit::Window)` and matches `RawWindowHandle::Win32 { hwnd }` / `RawWindowHandle::AppKit { ns_view }` (raw-window-handle 0.6.2; the same file has seven such call sites). From the AppKit handle, `[ns_view window]` gives the `NSWindow`; the Dock icon doesn't even need a window (`NSApplication`).
- Dependencies are already in place: `windows` 0.62 with `Win32_UI_WindowsAndMessaging` (WM_SETICON, SM_CXICON, CreateIconFromResourceEx, DestroyIcon), `Win32_UI_HiDpi` (GetSystemMetricsForDpi), `Win32_UI_Shell` (if shortcut work is ever revisited); objc2-app-kit on macOS (`NSApplication`, `NSImage`).
- Only the main window needs the Windows treatment: the drawer and overlay are owned popups without their own taskbar buttons [inference from `own_popup`/`make_overlay` in platform].

### Where the code hooks in

- **Launch, macOS**: in the `run` closure after `setup::Store::open()` (main.rs:54), before `open_window`.
- **Launch, Windows**: inside `XReveal::new` next to the remembered `theme::apply` (app.rs:376), or right after `open_window` via `window.update` — both before the first paint.
- **A change**: the `DrawerEvent::Look` arm ([src/app.rs:2022](../../src/app.rs)), right beside the existing `theme::apply` — one platform call, both OSes. The appearance-change observer (app.rs:378) is irrelevant: the icon follows the Accent only, never the Theme (map #296).
- No new setting; it always follows; Violet == today's icon exactly.

## Image production: pre-render six, don't recolour

**Recommendation: pre-render all six accents at "build" time with an extended `scripts/make-icons.sh`, commit the outputs** — the same workflow as today's icons (the script runs on a Mac, renders the SVG with AppKit, and the generated binaries are committed, so builds and CI never render).

- Extend the script to emit six SVG variants (swap the gradient's two stops and the glyph fill per Accent — the stop colours are a small design decision to derive from the existing accent palette in `src/theme.rs`), then per Accent: a Windows `.ico` (16, 20, 24, 32, 48, 64 px, PNG-compressed — same packer as today) and one Dock PNG (512² or 1024²).
- **Violet must be generated from today's unmodified SVG**, so it stays identical to the shipped icon — the map's "Violet is exactly today's icon" holds byte-for-byte.
- **Why not recolour at runtime**: nothing in the dependency tree rasterises SVG (gpui's internal SVG renderer draws into its own atlas and isn't an exportable rasteriser), so runtime recolouring means adding resvg/usvg — a heavyweight new dependency for a render that happens once per run — and pre-rendered data can't be recoloured trivially either (gradients + antialiasing) [inference].
- **Size cost** [measured + inference]: today's `.ico` is 41 KB total, of which the 256 px entry alone is 22.5 KB; a 16–64 px set lands around 9 KB per Accent (six ≈ 55 KB). A 1024² gradient PNG should come in around 150–250 KB per Accent (six ≈ 1–1.5 MB); 512² roughly halves that and is still ≥ 2× the largest Dock render (the Dock draws at most ~256 px on a Retina display). Order of half a megabyte to a bit over one, added to the exe/app as file bytes — paged in once at launch, no effect on xReveal's memory ceilings [inference].
- **No new decoders needed on either OS**: `CreateIconFromResourceEx` eats the PNG-compressed `.ico` entries directly, and `NSImage initWithData:` reads PNG natively [primary: docs above].

## Sizes checklist

- **Windows runtime `.ico` per Accent**: 16, 20, 24, 32, 48, 64 (PNG-compressed entries). `ICON_BIG` ← entry matching `GetSystemMetrics(SM_CXICON)`, `ICON_SMALL` ← `SM_CXSICON`; the 20/24/48/64 entries cover 125–200 % DPI; add 96/128 only if high-DPI Alt-Tab testing wants them [inference; **hands-on**].
- **macOS Dock image per Accent**: one 512² or 1024² PNG; Apple scales `applicationIconImage` "as needed" [primary]. 512 is Dock-safe; 1024 matches the SVG's native viewBox.
- **The shipped `.ico` / `.icns` / exe resource stay violet and untouched** — the persistence question doesn't change what's embedded.

## Persistence verdict

- **Keep**: while-running on both OSes. Safe, small, no interaction with updates or signing.
- **Drop**: persisting after close, on both OSes. Nothing found satisfies the map's bar ("adopted only if it's safe with in-place updates and code signing"):
  - Windows: shortcut icon paths work but get reset by the installer's own `CreateShortCut` on every update, may need cache nudges, and pinned buttons are the user's own files with an icon cache that refreshes on Explorer's schedule. Exe-resource edits are unsafe, pointless against the updater, and signing-hostile.
  - macOS: `setIcon:forFile:` writes into the signed bundle (TCC/Gatekeeper identity risk — the very thing the stable certificate exists to protect) and is wiped by the bundle-swap update anyway; Dock/Launchpad honouring is undocumented.
- If the stretch goal is ever revisited, the least-bad Windows sketch is: per-accent `.ico`s under `%LOCALAPPDATA%\xReveal\icons\`, `SetIconLocation` on **only** the Start-menu `.lnk` (never the user's pins), re-applied at launch after an update, with `SHChangeNotify(SHCNE_UPDATEITEM)`. Expected residual risks: cache staleness mid-session, revert-on-pin/repin, and "the app rewrites its own shortcut" as a behaviour. The macOS side has no least-bad sketch: writing into the bundle should stay off the table.

## Needs hands-on testing

1. **Windows 11, pinned taskbar**: which icon a grouped (running + pinned) button shows — the window's live icon or the pinned shortcut's.
2. **Task Manager**: which list uses the window icon vs the exe resource.
3. **Cold-launch flash** on Windows with a non-violet Accent: is the pre-paint apply inside the build closure fast enough, or is the `show: false` → set icons → `activate()` path needed?
4. **`CreateIconFromResourceEx` on PNG-compressed `.ico` entries** selected straight from an in-memory directory (Vista+ behaviour; one explicit test).
5. **macOS 26**: how xReveal's `.icns` and a runtime `NSImage` render under Tinted/Clear.
6. **macOS**: `setIcon:forFile:` on a signed `.app` — only if persistence is ever reopened.
7. **Per-monitor DPI**: which of `GetSystemMetrics` / `GetSystemMetricsForDpi` matches the window's actual DPI under gpui's manifest.

## Sources

Primary (vendor docs / dependency source):

- [WM_SETICON message](https://learn.microsoft.com/en-us/windows/win32/winmsg/wm-seticon) — big icon: Alt+Tab; small: caption.
- [The Taskbar](https://learn.microsoft.com/en-us/windows/win32/shell/taskbar) — "The window button typically contains the application icon and title."
- [Application User Model IDs](https://learn.microsoft.com/en-us/windows/win32/shell/appids) — explicit vs heuristic IDs; where to assign.
- [IShellLink::SetIconLocation](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ishelllinka-seticonlocation) — shortcut icon path + index.
- [CreateIconFromResourceEx](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-createiconfromresourceex) — HICON from resource bits; LR_DEFAULTSIZE.
- [NSApplication.applicationIconImage](https://developer.apple.com/documentation/appkit/nsapplication/applicationiconimage) — "temporarily change the app icon in the dock app tile… restore… to nil."
- [NSWorkspace setIcon:forFile:options:](https://developer.apple.com/documentation/appkit/nsworkspace/seticon(_:forfile:options:)) — writes into the file/directory; must be writable; builds 512×512 representations.
- gpui-pre 0.3.14 / gpui-pre-windows / gpui-pre-macos source (cargo registry): `WindowOptions.icon` "X11 only"; class icon from resource 1; no WM_SETICON handling; no applicationIconImage. objc2-app-kit 0.3.2 source: applicationIconImage bindings.
- xReveal repo: `build.rs`, `packaging/windows/xreveal.rc`, `packaging/windows/installer.nsi`, `packaging/macos/Info.plist`, `scripts/make-icons.sh`, `scripts/package-macos.sh`, `scripts/package-windows.ps1`, `.github/workflows/release.yml`, `src/main.rs`, `src/app.rs`, `src/platform/mod.rs`, `src/platform/macos/install.rs`, `src/platform/windows/install.rs`, `src/setup.rs`, `src/theme.rs`, `src/drawer.rs`, `src/drawer/nav.rs`.

Secondary (practitioner reports, not vendor docs):

- [eclecticlight.co: Tahoe the iconoclast](https://eclecticlight.co/2025/06/22/last-week-on-my-mac-tahoe-the-iconoclast) — the four icon styles and how legacy icons are treated.
- [successfulsoftware.net: Updating application icons for macOS 26 Tahoe](https://successfulsoftware.net/2025/09/26/updating-application-icons-for-macos-26-tahoe-and-liquid-glass) — legacy `.icns` degradation; variants come from the Icon Composer `.icon` format.
