//! xReveal's own video surface on macOS: a Metal layer in a native view placed *under* GPUI's
//! view, so GPUI draws only the UI on top (ADR 0001, docs/spec/v1.md §3.4).

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Mutex;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSView, NSWindowOrderingMode};
use objc2_foundation::NSObject;
use objc2_metal::{MTLCreateSystemDefaultDevice, MTLDevice, MTLPixelFormat};
use objc2_quartz_core::{CACurrentMediaTime, CADisplayLink, CAMetalLayer};

/// What the video thread draws into.
pub struct RenderTarget {
    pub layer: Retained<CAMetalLayer>,
    pub device: Retained<ProtocolObject<dyn MTLDevice>>,
    /// The refresh clock Frame generation paces by (macOS 14+; #265).
    pub clock: Option<Clock>,
}

// SAFETY: Metal devices are thread-safe, and CAMetalLayer is designed to be drawn into (nextDrawable,
// drawableSize) from a dedicated render thread. The view hierarchy is only touched on the main thread.
unsafe impl Send for RenderTarget {}

/// Adds a full-size view backed by a `CAMetalLayer` beneath `gpui_view` (GPUI's `NSView`) in the
/// window's content view. The GPUI window must use a transparent background to show it.
pub fn attach_below(gpui_view: NonNull<c_void>) -> Result<RenderTarget, String> {
    let mtm = MainThreadMarker::new().ok_or("the video surface must be created on the main thread")?;
    // SAFETY: GPUI's raw window handle on macOS is a valid NSView for the window's lifetime.
    let gpui_view: &NSView = unsafe { gpui_view.cast().as_ref() };
    let content = unsafe { gpui_view.superview() }.ok_or("GPUI's view has no parent view")?;
    let device = MTLCreateSystemDefaultDevice().ok_or("no Metal device")?;

    let layer = CAMetalLayer::new();
    layer.setDevice(Some(&device));
    layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    layer.setFramebufferOnly(true);
    // Hand each frame to the window server as soon as it is drawn: the window server already
    // composites in step with the display, so the layer's own vsync only added a second wait
    // (~45 ms → ~8 ms arrival → screen, issue #54). The picture doesn't tear: the window is
    // composited (docs/spec/v1.md §3.3).
    layer.setDisplaySyncEnabled(false);
    // Two drawables, not three: with a third, a finished frame queued behind the one before it and
    // reached the screen a refresh later. xReveal's share went from ~14 ms to ~5 ms with two, with
    // fewer late frames and one 17 MB drawable less (#56, #118). At 50–60 fps on a 120 Hz screen
    // the earlier drawable is back long before the next frame needs one.
    layer.setMaximumDrawableCount(2);
    layer.setOpaque(true);
    if let Some(window) = gpui_view.window() {
        layer.setContentsScale(window.backingScaleFactor());
    }

    let view = NSView::initWithFrame(NSView::alloc(mtm), content.bounds());
    view.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    // Layer-hosting: set the layer before asking for one, so AppKit uses ours.
    view.setLayer(Some(&layer));
    view.setWantsLayer(true);
    content.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Below, Some(gpui_view));

    let clock = super::frame_generation_supported().then(|| Clock::new(&view));
    Ok(RenderTarget { layer, device, clock })
}

/// One refresh, as the clock saw it: when it woke the video thread.
#[derive(Clone, Copy, Debug)]
pub struct Tick {
    pub woke: f64,
}

struct ClockIvars {
    last: Mutex<Option<Tick>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and this class has no Drop of its own.
    #[unsafe(super(NSObject))]
    #[name = "XRevealRefreshClock"]
    #[ivars = ClockIvars]
    struct ClockTarget;

    impl ClockTarget {
        #[unsafe(method(tick:))]
        fn tick(&self, _link: &CADisplayLink) {
            let tick = Tick { woke: CACurrentMediaTime() };
            *self.ivars().last.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tick);
        }
    }
);

/// The video view's display link, used only as a clock: it wakes the run loop it's added to once
/// per refresh of the view's screen, and follows the view to another screen. Unlike
/// `CAMetalDisplayLink` it leaves the layer alone, so the video thread still takes its own
/// drawables and presents at once, as with Frame generation Off: a `CAMetalDisplayLink` presented
/// each picture at its own target, ~31 ms after it woke the thread on the built-in screen (#265).
/// Made on the main thread (it comes from the view) and paused until Frame generation runs.
pub struct Clock {
    pub link: Retained<CADisplayLink>,
    target: Retained<ClockTarget>,
}

// SAFETY: a display link is driven from whichever run loop it's added to (the video thread's);
// the main thread only makes it. The target's state is behind a mutex.
unsafe impl Send for Clock {}

impl Clock {
    fn new(view: &NSView) -> Self {
        let target = ClockTarget::alloc().set_ivars(ClockIvars { last: Mutex::new(None) });
        let target: Retained<ClockTarget> = unsafe { msg_send![super(target), init] };
        let link = unsafe { view.displayLinkWithTarget_selector(&target, sel!(tick:)) };
        link.setPaused(true);
        Self { link, target }
    }

    /// The last refresh since the last call, if one came.
    pub fn take(&self) -> Option<Tick> {
        self.target.ivars().last.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }
}
