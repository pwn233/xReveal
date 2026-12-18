# Frame generation engines: vendor fillers behind xReveal's pacing

ADR 0003 rejected vendor frame generation while the map banned vendor SDKs. [#303](https://github.com/pwn233/xReveal/issues/303) lifted that ban for machines where the hardware exists, so Frame generation grows an **engine** choice: xReveal's own shaders (its Quality: Blend / Flow / Fine motion) as the everywhere default, plus **DLSS** (RTX 40/50, Windows), **FSR 3** (any DX12 GPU, Windows) and **MetalFX** (Apple Silicon, macOS 14+) where they can run.

## The pacing contract (what makes an engine admissible)

The cadence lock, the game clock, the hold and the Target are always xReveal's: an engine only fills the in-between picture. On each locked pair xReveal asks the engine once for its intermediate — in the same ahead-running slot the motion pre-pass uses (ADR 0003) — and the refreshes that aren't covered repeat it, so a 2× engine shows at twice the game's rate (its Target row says so, and keeps any Custom number for xReveal's engine). An engine that insists on **owning presentation** cannot join: §3.3's per-refresh phase-true drawing is a contract, which is why Intel's XeSS FG is not offered. The hold, its stated lag and the sound delay are engine-independent — engines change how in-between frames look, never when frames are held.

## Consequences

- **The Windows engines run on their own D3D12 device.** FSR 3 and DLSS FG require D3D12; xReveal's pipeline is D3D11 (ADR 0001). Frames cross by shared, synchronised textures (A and B in, the intermediate out): two to three extra copies per pair, budgeted in the build ticket's measurements. MetalFX attaches to the view's own Metal device — no interop.
- **Availability per machine:** xReveal always; DLSS only on RTX 40/50; FSR 3 on any DX12 GPU; MetalFX on Apple Silicon with macOS 14+. Engines a machine can't run never appear; a *remembered* engine the current machine lacks falls back to xReveal's for the session, keeps the preference, and says why it's greyed. An engine over budget (§4: GPU ≤ 20% on the Reference PC while On, the M3 holding its refresh) hides, judged by a startup probe — the same probe that hides Fine motion.
- **Switching engines or Quality applies live:** generation pauses (frames show as with it Off), the new engine starts at the next pair, the lock is kept, and if the engine fails to start, xReveal's takes over with a plain reason.
- **SDK runtimes live beside the exe, never in the repo**, with recorded SHA-256s (FSR 3's FidelityFX DLLs are redistributable; DLSS FG is NGX, redistributable under NVIDIA's SDK licence, RTX 40/50 only — the RTX 30 unlock paths stay rejected); MetalFX is macOS's own.
- The performance box names the engine (and, for xReveal's, the Quality) while On in its Verdict and Table styles.
- The engines make their own motion estimates from the frames alone; console capture has no motion vectors to give them.

## Considered Options

- **Provider-owned presentation** (XeSS FG's model): rejected — it would take the refresh away from the game clock. Revisit if Intel ships an app-presented mode.
- **Engines filling every refresh on high-refresh screens** (xReveal backfilling the gaps between a 2× engine's frames with its own warps): rejected — mixing two engines' pictures in one cadence looks worse than repeating; the Target row explains the shown rate instead.
- **RTX 30 DLSS unlock paths**: rejected — vendor unlock hacks, exactly what the map's rule was about.

Decided in [Exactly how do Frame generation's options behave, and what are their budgets?](https://github.com/pwn233/xReveal/issues/303).
