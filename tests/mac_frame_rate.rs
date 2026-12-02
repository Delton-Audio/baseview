//! macOS frames follow the screen (fps-3): `on_frame` runs at the refresh rate of the window's
//! screen (upstream: a fixed 15 ms timer, 66 Hz on every screen), a cap lowers it, and frames keep
//! coming while the run loop is in AppKit's event-tracking mode (a mouse drag, where upstream's
//! default-mode timer stopped). AppKit pauses the display link while a window is hidden, and a
//! slow keep-alive keeps `on_frame` running there, so a hidden editor still does its non-visual work.
//!
//! Own `main` (`harness = false`): AppKit needs the process main thread. A display link fires only
//! for a visible window, so the test shows a small window in the bottom-left corner for about five
//! seconds; the app is `Accessory` and never activated, so it does not take the keyboard. It does
//! nothing off macOS.

#![allow(
    clippy::print_stdout,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::float_arithmetic,
    clippy::cast_precision_loss,
    reason = "a test reports through stdout, fails by panicking, and measures rates"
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
    use std::time::{Duration, Instant};

    use baseview::dpi::LogicalSize;
    use baseview::{
        Event, EventStatus, HandlerError, Window, WindowContext, WindowHandler, WindowSettings,
        WindowSize,
    };
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEventTrackingRunLoopMode};
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSRunLoop, NSRunLoopMode};

    /// What the handler shares with the test: frames counted, the screen's rate it saw, and the cap
    /// the test wants applied (`set_frame_rate_cap` is called from the handler, as a real one does).
    #[derive(Default)]
    struct Shared {
        frames: Cell<usize>,
        refresh_hz: Cell<Option<f64>>,
        wanted_cap: Cell<Option<Option<f64>>>,
    }

    struct Handler {
        cx: WindowContext,
        shared: Rc<Shared>,
    }

    impl WindowHandler for Handler {
        fn on_frame(&self) -> Result<(), HandlerError> {
            let s = &self.shared;
            s.frames.set(s.frames.get() + 1);
            s.refresh_hz.set(self.cx.display_refresh_rate());
            if let Some(cap) = s.wanted_cap.take() {
                self.cx.set_frame_rate_cap(cap);
            }
            Ok(())
        }

        fn resized(&self, _new_size: WindowSize) -> Result<(), HandlerError> {
            Ok(())
        }

        fn on_event(&self, _event: Event) -> EventStatus {
            EventStatus::Ignored
        }
    }

    /// The builder closure must be `Send`, but runs here on the main thread.
    struct SendRc(Rc<Shared>);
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

    /// Runs the main run loop in `mode` for `seconds`.
    fn pump(mode: &NSRunLoopMode, seconds: f64) {
        let run_loop = NSRunLoop::currentRunLoop();
        let end = Instant::now() + Duration::from_secs_f64(seconds);
        while Instant::now() < end {
            let until = NSDate::dateWithTimeIntervalSinceNow(0.005);
            run_loop.runMode_beforeDate(mode, &until);
        }
    }

    /// Frames per second over `seconds` of running in `mode`, after a short settle.
    fn rate(shared: &Shared, mode: &NSRunLoopMode, seconds: f64) -> f64 {
        pump(mode, 0.25);
        let before = shared.frames.get();
        let start = Instant::now();
        pump(mode, seconds);
        (shared.frames.get() - before) as f64 / start.elapsed().as_secs_f64()
    }

    pub fn main() {
        let mtm = MainThreadMarker::new().expect("the test must run on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.finishLaunching();

        let shared = Rc::new(Shared::default());
        let shared_in = SendRc(Rc::clone(&shared));
        let settings = WindowSettings::new()
            .with_title("baseview frame rate")
            .with_size(LogicalSize::new(120.0, 80.0));
        let window = Window::create(settings, move |cx| {
            let shared = shared_in;
            Ok(Handler { cx, shared: shared.0 })
        })
        .expect("baseview window creation failed");
        window.show().expect("show");

        let default = unsafe { NSDefaultRunLoopMode };
        let tracking = unsafe { NSEventTrackingRunLoopMode };
        let mut c = Checks { passed: 0, failed: 0 };

        let free = rate(&shared, default, 1.5);
        let refresh = shared.refresh_hz.get();
        println!("screen {refresh:?} Hz, frames {free:.1} per second");
        c.check("the window reports its screen's refresh rate", refresh.is_some());
        let refresh = refresh.unwrap_or(60.0);
        c.check(
            "frames run at the screen's refresh rate (within 10%)",
            (free - refresh).abs() <= refresh * 0.1,
        );

        // The keep-alive adds no frame while the link runs (it would be about 10 per second more).
        c.check(
            "no keep-alive frames while the display link runs (at most 3% above the screen's rate)",
            free <= refresh * 1.03,
        );

        let in_drag = rate(&shared, tracking, 0.75);
        println!("frames {in_drag:.1} per second in the event-tracking mode");
        c.check(
            "frames continue in the event-tracking run-loop mode",
            in_drag >= refresh * 0.5,
        );

        // Half the screen's rate is a rate every screen supports exactly.
        let cap = refresh / 2.0;
        shared.wanted_cap.set(Some(Some(cap)));
        let capped = rate(&shared, default, 1.5);
        println!("cap {cap:.1} Hz, frames {capped:.1} per second");
        c.check("a cap of half the screen's rate halves the frames (within 15%)", {
            (capped - cap).abs() <= cap * 0.15
        });

        shared.wanted_cap.set(Some(None));
        let uncapped = rate(&shared, default, 1.0);
        println!("cap removed, frames {uncapped:.1} per second");
        c.check(
            "removing the cap returns to the screen's rate (within 10%)",
            (uncapped - refresh).abs() <= refresh * 0.1,
        );

        // Hidden: the display link stops; the keep-alive ticks about ten times a second.
        window.hide().expect("hide");
        let hidden = rate(&shared, default, 1.5);
        println!("hidden, frames {hidden:.1} per second");
        c.check(
            "a hidden window keeps a slow frame (5 to 15 per second)",
            (5.0..=15.0).contains(&hidden),
        );
        window.show().expect("show");
        let shown = rate(&shared, default, 1.0);
        println!("shown again, frames {shown:.1} per second");
        c.check(
            "shown again, frames return to the screen's rate (within 10%)",
            (shown - refresh).abs() <= refresh * 0.1,
        );

        window.close();
        let after = shared.frames.get();
        pump(default, 0.2);
        c.check("no frame runs after the window is closed", shared.frames.get() == after);

        println!();
        if c.failed == 0 {
            println!("test result: ok. {} passed; 0 failed", c.passed);
        } else {
            println!("test result: FAILED. {} passed; {} failed", c.passed, c.failed);
            exit(1);
        }
    }
}
