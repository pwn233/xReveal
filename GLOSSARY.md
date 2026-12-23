# Glossary

xReveal is a lightweight desktop viewer for playing a console live through a capture card on a computer monitor.

## Terms

**Source**
The capture device the picture and sound come from, such as a USB or PCIe capture card with a PS5 plugged into it.
_Avoid_: input, camera, device (alone)

**Reference card**
The specific capture card (the user's Onten card) that xReveal is tested against. xReveal supports capture cards in general; the Reference card is just the one every claim is checked on.

**Video format**
The resolution, frame rate and pixel encoding that xReveal asks the Source to deliver.
_Avoid_: mode, quality

**Game frame rate**
How often the picture really changes: the rate the game itself draws at. It can be lower than the Video format's frame rate: a 30 fps game captured at 1080p50 has a Game frame rate of 30, and the other captures are Repeated frames.
_Avoid_: content rate, real fps, source fps

**Frame generation**
A Display setting that draws in-between frames from the game's own frames, so motion fills the monitor's refresh (a 30 fps game shown at 180 fps on a 180 Hz screen). Off by default. It adds about one game frame of lag, and the sound is delayed to match. It does nothing when the Game frame rate already meets the refresh. Its **Target** is how many pictures a second it shows: Your refresh (the default) or a Custom number such as 60. Its **Engine** is what makes the in-between frames: xReveal's own by default, or a vendor's (Apple MetalFX) where it runs well. With xReveal's engine, its **Mode** sets how much work each frame gets: Performance, Balanced (the default) or Quality, named like DLSS and FSR presets. In code and the rest of the spec they are the methods Blend, Flow and Fine motion.
_Avoid_: interpolation (alone), motion smoothing, LSFG, frame doubling

**Repeated frame**
A captured frame that shows the same game picture as the one before it, because the game draws fewer frames than the Source delivers. It is not a Hiccup.
_Avoid_: duplicate, dropped frame

**Buffering**
A Source setting that holds back the newest frames to even out uneven delivery from the card: Off (always show the newest frame, the default), 1 frame or 2 frames. Each frame held back adds that much input lag.
_Avoid_: queue, latency mode

**Target ratio**
The shape xReveal fills on screen, such as 4:3, 16:9, 16:10, 21:9 or a custom ratio. It is independent of the Source's own 16:9 shape.
_Avoid_: aspect, scale, resolution

**Fill mode**
How the Source picture is fitted into the Target ratio. One of Fit, Stretch, Crop or Smart stretch.
_Avoid_: scaling mode, zoom

**Fit**
The Fill mode that keeps the picture's true shape and adds black bars where it doesn't reach the Target ratio.
_Avoid_: letterbox, pillarbox

**Stretch**
The Fill mode that distorts the picture evenly so it exactly fills the Target ratio.

**Crop**
The Fill mode that enlarges the picture until it fills the Target ratio, cutting off whatever falls outside.
_Avoid_: zoom

**Smart stretch**
The Fill mode that fills the Target ratio with a stretch that grows smoothly from the centre of the picture towards the edges, so the centre keeps closer to its true shape than with Stretch. When the Target ratio is narrower than the Source, the edges are squeezed instead.
_Avoid_: panorama, non-linear scale

**Smart stretch strength**
How far Smart stretch moves away from plain Stretch: 0% looks exactly like Stretch, 100% keeps the centre fully undistorted and puts all the stretching at the edges. Starts at 50%.

**Colour range**
Whether the Source's levels use the full scale (Full) or reserve the ends for headroom (Limited). Auto assumes Full. Each Source remembers its own choice.
_Avoid_: RGB range, levels, black level

**Colour space**
Which colour formula the Source's picture follows: BT.709 for HD, BT.601 for standard definition. Auto picks by picture size (720 lines and up is BT.709). Each Source remembers its own choice.
_Avoid_: colour matrix, colour profile

**Picture adjustments**
xReveal's own brightness, contrast and saturation (always shown), plus gamma and hue (in a collapsed "More" group), applied to the Source picture the same way on every card and OS.
_Avoid_: filters, colour correction, card settings

**Card settings**
The settings window supplied by the capture card's maker, opened from xReveal only where the operating system offers one.
_Avoid_: vendor dialog, properties

**Settings drawer**
The see-through panel that slides in over the live picture (it floats on top, never pushes or shrinks the picture) to change settings. Opens from the right by default; the side can be changed. Looks the same on every OS.
_Avoid_: sidebar, settings window, overlay menu

**Drawer swipe**
A sideways two-finger swipe on a trackpad (or Magic Mouse) that pulls the Settings drawer in or pushes it away: fingers moving away from the drawer's side open it, fingers moving toward it close it. On by default; it can be turned off.
_Avoid_: gesture, swipe (alone)

**Accent**
The colour that marks what's selected (Look tab): violet — the app icon's colour and the default — blue, teal, green, amber or pink. The app icon follows the Accent while xReveal runs (its tile takes it, its letters stay light); Explorer, shortcuts and Finder keep the app's own icon, and macOS's Dock returns to it when xReveal quits. Saved as `accent`.
_Avoid_: theme colour, primary colour

**Stay awake**
A setting, off by default, that keeps the screen and the computer from going to sleep for as long as xReveal is open, even when no picture is showing. Closing the lid or choosing Sleep still sleeps the computer. Without it, xReveal keeps only the screen awake, and only while the picture shows.
_Avoid_: caffeinate, keep-alive, no sleep

**Access screen**
On macOS, the screen shown before any picture until Camera access is given and Microphone access is given or skipped: two cards, Camera (needed) and Microphone (optional), each with its own button. Windows has no prompt; when its camera switch is off, the Blocked screen says so instead.
_Avoid_: welcome screen, onboarding, permission dialog

**No-input screen**
The centred screen shown when no Source is on screen: "No input selected" (None was chosen, or there was nothing to show at the first launch), or "<input> isn't connected" when the Remembered setup's Source isn't plugged in at launch. Nothing starts by itself; the Source is chosen in the Settings drawer.
_Avoid_: welcome screen, card-not-found picker, error screen

**No-signal screen**
The black screen with a centred message that xReveal shows when no frame has arrived from the Source for a second. It goes away by itself when frames return. A picture that is merely black (a loading screen, a card's own blank output) is shown as it is, not as a No-signal screen.
_Avoid_: error screen, blank screen

**Source busy**
When another app holds the Source so xReveal cannot open it. xReveal says so and keeps retrying until the other app lets go.
_Avoid_: device locked, in use error

**Card-unplugged screen**
The last picture, dimmed, with a "waiting for it" message, shown when the Source is unplugged during a session. When the same Source comes back, xReveal resumes by itself.
_Avoid_: disconnected error

**Stats overlay**
A small corner readout, toggled by F3, showing the lag from the console to the screen, the frame rate, Hiccups and the picture the Source sends. Off by default. The app calls it the **performance box**. It comes in four **box styles**: One line (the default), Verdict, Meters and Table.
_Avoid_: debug overlay, FPS counter

**Hiccup**
A frame from the Source that was skipped or shown late, counted over the last minute. Nothing in the last minute reads as smooth; a few is a few hiccups; many is struggling.
_Avoid_: dropped frame (alone), stutter

**Audio route**
Which audio input (usually the Source's own audio) xReveal plays, and which output device it plays to.

**A/V sync offset**
A delay, in milliseconds, applied to the sound or the picture so they line up. Positive delays the sound (free); negative delays the picture, which adds the same amount of input lag. Ranges from −500 to +500 ms.

**Remembered setup**
The single saved set of choices (Source, Video format, Target ratio, Fill mode and Smart stretch strength, Picture adjustments, Audio route, A/V sync offset and the monitor to go fullscreen on) that xReveal applies automatically on launch. There is one, not several named ones.
_Avoid_: profile, preset, scene

**What's new**
The notes for the version just installed, shown once on the first launch after xReveal is updated. They come with the app, so showing them needs no network.
_Avoid_: changelog popup, release notes (alone)

**Update available**
A newer xReveal release that xReveal has found by asking GitHub, at most once a day and only while **Check for updates** is on. The update button at the foot of the drawer's tab rail then offers its notes; pressing it downloads that release inside xReveal, checks it, and restarts into it.
_Avoid_: auto-update, new version (alone)

## Relationships

- A **Source** delivers frames in one **Video format** at a time.
- The **Target ratio** and **Fill mode** together decide how those frames appear on screen.
- The **Remembered setup** holds exactly one choice of each.

## Flagged ambiguities

- "Profile" was first used for a saved setup. Resolved as **Remembered setup**: there is one, and named profiles are out of scope.
- "Welcome screen" and "Card-not-found picker" named the first-launch and missing-card pickers. Both were dropped in [#83](https://github.com/pwn233/xReveal/issues/83): what shows now is the **Access screen** (macOS) and the **No-input screen**.
- "Real fps" in the performance box counts captured frames, which include Repeated frames. While Frame generation is On, the box shows the **Game frame rate** instead (Game frame rate → shown fps).
- "Scale ratio" was used for the on-screen shape. Resolved as **Target ratio**. How the picture is fitted into it is a separate term: **Fill mode**.
