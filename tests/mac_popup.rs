//! Popup, owned popup and tooltip windows on macOS (`Window::create_popup`,
//! `create_owned_popup`, `create_tooltip`).
//!
//! The anchors are AppKit's own answers: which window is key, a window's level, whether it is a
//! child window, whether it takes mouse events. The Windows tests (`win_owned_popup`,
//! `win_tooltip`, `win_popup_closes_on_focus_loss`) are the behaviour spec.
//!
//! This test has its own `main` (`harness = false`): AppKit needs the process main thread, and
//! libtest runs tests on other threads. It must never take the keyboard focus or come to the
//! front (people type in other apps while it runs): the app is `Accessory` and is never
//! activated, and every window is small and sits in the bottom-left corner of the main screen.
//! Key state is AppKit's per-app key window, which `makeKeyAndOrderFront:` sets even while the
//! app is inactive. It does nothing off macOS.
//!
//! The pure coordinate tests live in the library (`cargo test --lib`), next to the function.

#![allow(
    clippy::print_stdout,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::clone_on_ref_ptr,
    clippy::float_cmp,
    reason = "a test reports through stdout, fails by panicking, and counts"
)]

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    macos::main();
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::Cell;
    use std::process::exit;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use baseview::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
    use baseview::{
        Event, EventStatus, HandlerError, MouseEvent, Window, WindowContext, WindowHandler,
        WindowSettings, WindowSize,
    };
    use objc2::rc::Retained;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSApplicationDidResignActiveNotification,
        NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSPopUpMenuWindowLevel, NSScreen,
        NSTrackingAreaOptions, NSView, NSWindow,
    };
    use objc2_core_foundation::{kCFRunLoopDefaultMode, CFRunLoop};
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSNotificationCenter, NSPoint};
    use raw_window_handle::HasWindowHandle;

    /// Counts the events a test cares about.
    #[derive(Default)]
    struct Counts {
        moved: Cell<usize>,
        pressed: Cell<usize>,
    }

    struct Handler {
        _cx: WindowContext,
        counts: Rc<Counts>,
    }

    impl WindowHandler for Handler {
        fn on_frame(&self) -> Result<(), HandlerError> {
            Ok(())
        }

        fn resized(&self, _new_size: WindowSize) -> Result<(), HandlerError> {
            Ok(())
        }

        fn on_event(&self, event: Event) -> EventStatus {
            match event {
                Event::Mouse(MouseEvent::CursorMoved { .. }) => {
                    self.counts.moved.set(self.counts.moved.get() + 1);
                }
                Event::Mouse(MouseEvent::ButtonPressed { .. }) => {
                    self.counts.pressed.set(self.counts.pressed.get() + 1);
                }
                _ => {}
            }
            EventStatus::Ignored
        }
    }

    /// The builder closure must be `Send`, but runs here on the main thread.
    struct SendRc(Rc<Counts>);
    // SAFETY: the closure is called synchronously on this thread before `create` returns.
    unsafe impl Send for SendRc {}

    struct Checks {
        passed: usize,
        failed: usize,
    }

    impl Checks {
        fn check(&mut self, name: &str, ok: bool) {
            println!("check {name} ... {}", if ok { "ok" } else { "FAILED" });
            if ok {
                self.passed += 1;
            } else {
                self.failed += 1;
            }
        }
    }

    /// Runs the application's event loop for `seconds`: the run loop for timers and sources, and
    /// NSApplication's own queue, which is where activation and key changes arrive.
    fn pump(seconds: f64) {
        let mtm = MainThreadMarker::new().expect("main thread");
        let app = NSApplication::sharedApplication(mtm);
        let end = Instant::now() + Duration::from_secs_f64(seconds);
        loop {
            let until = NSDate::dateWithTimeIntervalSinceNow(0.005);
            // SAFETY: the default run loop mode constant.
            let mode = unsafe { NSDefaultRunLoopMode };
            let event = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                Some(&until),
                mode,
                true,
            );
            if let Some(event) = event {
                app.sendEvent(&event);
            }
            CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, 0.0, false);
            if Instant::now() >= end {
                break;
            }
        }
    }

    fn pump_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while !done() && start.elapsed() < limit {
            pump(0.01);
        }
        done()
    }

    /// A baseview window plus what the test needs to see of it.
    struct Opened {
        window: Window,
        view: usize,
        counts: Rc<Counts>,
    }

    impl Opened {
        /// The `NSWindow`. Only call while the baseview window is open.
        fn ns(&self) -> Retained<NSWindow> {
            // SAFETY: the view is alive while its baseview window is open.
            let view = unsafe { &*(self.view as *const NSView) };
            view.window().expect("the view has no window")
        }

        fn is_key(&self) -> bool {
            self.ns().isKeyWindow()
        }
    }

    fn capture(
        view: &Arc<AtomicUsize>, counts: &Rc<Counts>,
    ) -> impl FnOnce(WindowContext) -> Result<Handler, HandlerError> + Send + 'static {
        let (view, counts) = (view.clone(), SendRc(counts.clone()));
        move |cx| {
            if let Ok(handle) = cx.window_handle() {
                if let raw_window_handle::RawWindowHandle::AppKit(h) = handle.as_raw() {
                    view.store(h.ns_view.as_ptr() as usize, Ordering::SeqCst);
                }
            }
            let counts = counts;
            Ok(Handler { _cx: cx, counts: counts.0 })
        }
    }

    fn popup_settings(width: f64, height: f64) -> WindowSettings {
        WindowSettings::new()
            .with_size(PhysicalSize::new(width as u32, height as u32))
            .with_fallback_scale_factor(1.0)
    }

    fn opened(window: Window, view: &Arc<AtomicUsize>, counts: Rc<Counts>) -> Opened {
        Opened { window, view: view.load(Ordering::SeqCst), counts }
    }

    /// An ordinary titled baseview window, shown (and made key by `show`).
    fn open_plain(title: &str) -> Opened {
        let view = Arc::new(AtomicUsize::new(0));
        let counts = Rc::new(Counts::default());
        let settings =
            WindowSettings::new().with_title(title).with_size(LogicalSize::new(100.0, 100.0));
        let window = Window::create(settings, capture(&view, &counts)).expect("window");
        window.show().expect("show");
        opened(window, &view, counts)
    }

    /// Every popup sits at the bottom-left corner of the main screen: the x shrunk so windows
    /// stay in the corner, the y so the bottom edge is the screen's bottom.
    fn corner(at: (i32, i32), height: f64) -> PhysicalPosition<i32> {
        let mtm = MainThreadMarker::new().expect("main thread");
        let top = NSScreen::screens(mtm).firstObject().expect("a screen").frame().size.height;
        PhysicalPosition::new(at.0.div_euclid(4), top as i32 - height as i32)
    }

    fn open_root(at: (i32, i32), size: (f64, f64)) -> Opened {
        let view = Arc::new(AtomicUsize::new(0));
        let counts = Rc::new(Counts::default());
        let window = Window::create_popup(
            corner(at, size.1),
            popup_settings(size.0, size.1),
            capture(&view, &counts),
        )
        .expect("create_popup");
        opened(window, &view, counts)
    }

    fn open_owned(owner: &Opened, at: (i32, i32)) -> Opened {
        let view = Arc::new(AtomicUsize::new(0));
        let counts = Rc::new(Counts::default());
        let window = Window::create_owned_popup(
            &owner.window,
            corner(at, 80.0),
            popup_settings(120.0, 80.0),
            capture(&view, &counts),
        )
        .expect("create_owned_popup");
        opened(window, &view, counts)
    }

    fn open_tooltip(at: (i32, i32)) -> Opened {
        let view = Arc::new(AtomicUsize::new(0));
        let counts = Rc::new(Counts::default());
        let window = Window::create_tooltip(
            corner(at, 30.0),
            popup_settings(80.0, 30.0),
            capture(&view, &counts),
        )
        .expect("create_tooltip");
        opened(window, &view, counts)
    }

    /// Delivers a synthetic mouse event to `window` the way the event loop does.
    fn send_mouse(app: &NSApplication, window: &NSWindow, kind: NSEventType, at: (f64, f64)) {
        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind,
            NSPoint::new(at.0, at.1),
            NSEventModifierFlags::empty(),
            0.0,
            window.windowNumber(),
            None,
            0,
            1,
            1.0,
        )
        .expect("could not make a synthetic mouse event");
        app.sendEvent(&event);
    }

    fn is_child_of(parent: &NSWindow, child: &NSWindow) -> bool {
        parent.childWindows().is_some_and(|c| c.iter().any(|w| &*w == child))
    }

    pub fn main() {
        let mtm = MainThreadMarker::new().expect("the test must run on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        // Accessory: no Dock icon, never activated. Nothing here activates the app.
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.finishLaunching();

        let mut c = Checks { passed: 0, failed: 0 };

        let host = open_plain("host");
        let other = open_plain("other");
        host.ns().setFrameOrigin(NSPoint::new(0.0, 0.0));
        other.ns().setFrameOrigin(NSPoint::new(0.0, 0.0));
        let active = pump_until(Duration::from_secs(3), || other.is_key());
        c.check("setup: a window can be the (inactive) app's key window", active);
        if !active {
            println!("a window did not become key; the checks below cannot run");
            println!("test result: FAILED. {} passed; {} failed", c.passed, c.failed + 1);
            exit(1);
        }
        host.ns().makeKeyAndOrderFront(None);
        pump_until(Duration::from_secs(2), || host.is_key());

        // 1. A root popup is the key window, is open, at the pop-up menu level, and is placed by
        //    the flip: top-left at (x / S, H - y / S) with H the PRIMARY screen's height.
        let root = open_root((300, 200), (100.0, 60.0));
        pump_until(Duration::from_secs(2), || root.is_key());
        c.check("1a root popup is the key window", root.is_key());
        c.check("1b root popup is open", root.window.is_open());
        c.check(
            "1c root popup is at NSPopUpMenuWindowLevel",
            root.ns().level() == NSPopUpMenuWindowLevel,
        );
        let primary = NSScreen::screens(mtm).firstObject().expect("a screen").frame().size.height;
        let frame = root.ns().frame();
        c.check(
            "1d root popup top-left is the flipped point at scale 1",
            frame.origin.x == 75.0
                && frame.origin.y == 0.0
                && frame.origin.y + frame.size.height == primary - (primary - 60.0)
                && frame.size.width == 100.0
                && frame.size.height == 60.0,
        );
        c.check("1e root popup is a child window of the host window", {
            let host_ns = host.ns();
            is_child_of(&host_ns, &root.ns())
        });
        drop(root);
        pump(0.05);

        // 2. Another window becoming key closes the root (resign key) and its owned popup.
        host.ns().makeKeyAndOrderFront(None);
        pump_until(Duration::from_secs(2), || host.is_key());
        let root = open_root((300, 200), (100.0, 60.0));
        pump_until(Duration::from_secs(2), || root.is_key());
        let owned = open_owned(&root, (420, 220));
        pump(0.05);
        other.ns().makeKeyAndOrderFront(None);
        pump_until(Duration::from_secs(2), || !root.window.is_open());
        c.check("2a making another window key closes the root", !root.window.is_open());
        c.check("2b ... and closes its owned popup", !owned.window.is_open());
        drop(owned);
        drop(root);

        // 2c. The app deactivating closes the root. The notification is posted by hand: the test
        //     must never really deactivate (or activate) anything.
        host.ns().makeKeyAndOrderFront(None);
        pump_until(Duration::from_secs(2), || host.is_key());
        let root = open_root((300, 200), (100.0, 60.0));
        pump_until(Duration::from_secs(2), || root.is_key());
        let owned = open_owned(&root, (420, 220));
        // SAFETY: a read-only constant, and the application object as the poster.
        unsafe {
            NSNotificationCenter::defaultCenter()
                .postNotificationName_object(NSApplicationDidResignActiveNotification, Some(&app));
        }
        c.check(
            "2c an app-resign-active notification closes the root and its chain",
            !root.window.is_open() && !owned.window.is_open(),
        );
        drop((owned, root));

        // 3. A mouse-down on another window closes the root through the local monitor, and the
        //    event still reaches that window. The click is sent with sendEvent, which does NOT
        //    change the key window, so only the monitor can have closed it.
        host.ns().makeKeyAndOrderFront(None);
        pump_until(Duration::from_secs(2), || host.is_key());
        let root = open_root((300, 200), (100.0, 60.0));
        pump_until(Duration::from_secs(2), || root.is_key());
        let before = other.counts.pressed.get();
        // The middle of the content: an edge of a titled window starts AppKit's drag/resize
        // tracking loop, which waits for a mouse-up that never comes.
        send_mouse(&app, &other.ns(), NSEventType::LeftMouseDown, (50.0, 50.0));
        c.check("3a a click on another window closes the root", !root.window.is_open());
        c.check("3b ... and that window still gets the click", other.counts.pressed.get() > before);
        drop(root);

        // 3d. A click on a window that cannot take key (a host's non-activating palette; here an
        //     owned popup of the host) closes the root only through the monitor, since no key
        //     change happens. The click still reaches the palette.
        host.ns().makeKeyAndOrderFront(None);
        pump_until(Duration::from_secs(2), || host.is_key());
        let palette = open_owned(&host, (700, 500));
        let root = open_root((300, 200), (100.0, 60.0));
        pump_until(Duration::from_secs(2), || root.is_key());
        let before = palette.counts.pressed.get();
        send_mouse(&app, &palette.ns(), NSEventType::LeftMouseDown, (10.0, 10.0));
        c.check("3d a click on a non-key palette closes the root", !root.window.is_open());
        c.check(
            "3e ... and the palette still gets the click",
            palette.counts.pressed.get() > before,
        );
        drop((root, palette));

        // 3c. A click inside the chain leaves it open.
        host.ns().makeKeyAndOrderFront(None);
        pump_until(Duration::from_secs(2), || host.is_key());
        let root = open_root((300, 200), (100.0, 60.0));
        pump_until(Duration::from_secs(2), || root.is_key());
        send_mouse(&app, &root.ns(), NSEventType::LeftMouseDown, (10.0, 10.0));
        c.check("3c a click inside the root leaves it open", root.window.is_open());

        // 4. An owned popup never takes key, even when clicked, and is a child of the root.
        let owned = open_owned(&root, (420, 220));
        pump(0.05);
        send_mouse(&app, &owned.ns(), NSEventType::LeftMouseDown, (10.0, 10.0));
        pump(0.05);
        c.check("4a the root is still key after a click on its owned popup", root.is_key());
        c.check("4b the owned popup is not key", !owned.is_key());
        c.check("4c the owned popup is a child window of the root", {
            let root_ns = root.ns();
            is_child_of(&root_ns, &owned.ns())
        });
        c.check("4d the click reached the owned popup", owned.counts.pressed.get() > 0);
        c.check("4e both are still open", root.window.is_open() && owned.window.is_open());
        c.check(
            "4f the owned popup is at NSPopUpMenuWindowLevel",
            owned.ns().level() == NSPopUpMenuWindowLevel,
        );

        // 8. A popup that is not key still gets CursorMoved, through its tracking area.
        let options = {
            let view = unsafe { &*(owned.view as *const NSView) };
            let areas = view.trackingAreas();
            areas.iter().next().map(|a| a.options())
        };
        c.check(
            "8a the tracking area is ActiveInActiveApp and not ActiveInKeyWindow",
            options.is_some_and(|o| {
                o.contains(NSTrackingAreaOptions::ActiveInActiveApp)
                    && !o.contains(NSTrackingAreaOptions::ActiveInKeyWindow)
            }),
        );
        let moved = owned.counts.moved.get();
        send_mouse(&app, &owned.ns(), NSEventType::MouseMoved, (20.0, 20.0));
        c.check(
            "8b a non-key popup receives CursorMoved",
            !owned.is_key() && owned.counts.moved.get() > moved,
        );

        // 5. Dropping the owned popup leaves its owner open and key.
        drop(owned);
        pump(0.05);
        c.check("5a dropping an owned popup leaves its owner open", root.window.is_open());
        c.check("5b ... and key", root.is_key());
        c.check("5c ... and the owner has no child window left", {
            let root_ns = root.ns();
            root_ns.childWindows().is_none_or(|c| c.is_empty())
        });

        // 6. A closed owner gives OwnerClosed, not a window.
        let stale = open_owned(&root, (420, 220));
        let gone = open_owned(&root, (440, 240));
        other.ns().makeKeyAndOrderFront(None);
        pump_until(Duration::from_secs(2), || !root.window.is_open());
        let view = Arc::new(AtomicUsize::new(0));
        let counts = Rc::new(Counts::default());
        let result = Window::create_owned_popup(
            &root.window,
            PhysicalPosition::new(0, 0),
            popup_settings(50.0, 50.0),
            capture(&view, &counts),
        );
        c.check(
            "6a create_owned_popup with a closed owner fails with OwnerClosed",
            result.err().is_some_and(|e| e.to_string().contains("owner")),
        );
        c.check(
            "6b closing the root closed both owned popups (the cascade)",
            !stale.window.is_open() && !gone.window.is_open(),
        );
        drop((stale, gone, root));

        // 7. A tooltip never becomes key and lets the pointer through.
        host.ns().makeKeyAndOrderFront(None);
        pump_until(Duration::from_secs(2), || host.is_key());
        let tip = open_tooltip((500, 300));
        pump(0.05);
        c.check("7a the key window is unchanged by a tooltip", host.is_key() && !tip.is_key());
        c.check("7b the tooltip ignores mouse events", tip.ns().ignoresMouseEvents());
        c.check("7c the tooltip is open", tip.window.is_open());
        c.check("7d the tooltip is a child window of the key window", {
            let host_ns = host.ns();
            is_child_of(&host_ns, &tip.ns())
        });
        drop(tip);
        pump(0.05);
        c.check("7e closing a tooltip leaves the host key and open", host.is_key());

        // A deeper chain closes from the top: root -> owned -> owned.
        let root = open_root((300, 200), (100.0, 60.0));
        pump_until(Duration::from_secs(2), || root.is_key());
        let first = open_owned(&root, (420, 220));
        let second = open_owned(&first, (540, 240));
        let tip = open_tooltip((500, 300));
        pump(0.05);
        c.check("10a a chain of three is open", first.window.is_open() && second.window.is_open());
        drop(root);
        c.check(
            "10b dropping the root closes the whole chain, tooltip included",
            !first.window.is_open() && !second.window.is_open() && !tip.window.is_open(),
        );

        // Closing a middle popup closes only its subtree.
        let root = open_root((300, 200), (100.0, 60.0));
        pump_until(Duration::from_secs(2), || root.is_key());
        let first = open_owned(&root, (420, 220));
        let second = open_owned(&first, (540, 240));
        drop(first);
        c.check(
            "10c closing a middle popup closes what it owns and not its owner",
            !second.window.is_open() && root.window.is_open(),
        );
        drop((second, root));

        // Every test window is closed before the process ends.
        drop((host, other));
        pump(0.05);

        println!();
        if c.failed == 0 {
            println!("test result: ok. {} passed; 0 failed", c.passed);
        } else {
            println!("test result: FAILED. {} passed; {} failed", c.passed, c.failed);
            exit(1);
        }
    }
}
