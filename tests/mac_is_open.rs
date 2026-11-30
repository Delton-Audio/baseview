//! `Window::is_open` on macOS must report the window's real state. The anchor is AppKit itself:
//! whether the baseview `NSView` is among the parent view's subviews.
//!
//! This test has its own `main` (`harness = false`): AppKit needs the process main thread, and
//! libtest runs tests on other threads. It does nothing off macOS.

// A test binary reports through stdout and may panic on a setup failure.
#![allow(
    clippy::print_stdout,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::clone_on_ref_ptr,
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

    use baseview::dpi::LogicalSize;
    use baseview::{
        Event, EventStatus, HandlerError, Window, WindowContext, WindowHandler, WindowSettings,
        WindowSize,
    };
    use objc2::rc::Retained;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSBackingStoreType, NSView, NSWindow, NSWindowStyleMask};
    use objc2_core_foundation::{kCFRunLoopDefaultMode, CFRunLoop};
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    use raw_window_handle::HasWindowHandle;

    /// Closes itself on its first frame, when asked to.
    struct Handler {
        cx: WindowContext,
        close_on_frame: bool,
        frames: Rc<Cell<usize>>,
    }

    impl WindowHandler for Handler {
        fn on_frame(&self) -> Result<(), HandlerError> {
            self.frames.set(self.frames.get() + 1);
            if self.close_on_frame {
                self.cx.request_close();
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

    fn pump(seconds: f64) {
        CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, seconds, false);
    }

    fn pump_until(limit: Duration, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() && start.elapsed() < limit {
            pump(0.01);
        }
    }

    fn in_subviews(parent: &NSView, view: usize) -> bool {
        parent.subviews().iter().any(|v| Retained::as_ptr(&v) as usize == view)
    }

    struct Opened {
        window: Window,
        view: usize,
        frames: Rc<Cell<usize>>,
    }

    fn open(parent: &NSView, close_on_frame: bool) -> Opened {
        let view = Arc::new(AtomicUsize::new(0));
        let frames = Rc::new(Cell::new(0));
        let (view_in, frames_in) = (view.clone(), SendRc(frames.clone()));
        let settings = WindowSettings::new()
            .with_size(LogicalSize::new(100.0, 80.0))
            .with_parent(Some(&ParentRef(parent)));
        let window = Window::create(settings, move |cx| {
            if let Ok(handle) = cx.window_handle() {
                if let raw_window_handle::RawWindowHandle::AppKit(h) = handle.as_raw() {
                    view_in.store(h.ns_view.as_ptr() as usize, Ordering::SeqCst);
                }
            }
            let frames = frames_in;
            Ok(Handler { cx, close_on_frame, frames: frames.0 })
        })
        .expect("baseview window creation failed");
        Opened { window, view: view.load(Ordering::SeqCst), frames }
    }

    /// The builder closure must be `Send`, but runs here on the main thread.
    struct SendRc(Rc<Cell<usize>>);
    // SAFETY: the closure is called synchronously on this thread before `create` returns.
    unsafe impl Send for SendRc {}

    /// Lends an `NSView` as a parent window handle.
    struct ParentRef<'a>(&'a NSView);

    impl HasWindowHandle for ParentRef<'_> {
        fn window_handle(
            &self,
        ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
            let ptr = std::ptr::NonNull::from(self.0).cast();
            let raw = raw_window_handle::RawWindowHandle::AppKit(
                raw_window_handle::AppKitWindowHandle::new(ptr),
            );
            // SAFETY: the view outlives this borrow.
            Ok(unsafe { raw_window_handle::WindowHandle::borrow_raw(raw) })
        }
    }

    pub fn main() {
        let mtm = MainThreadMarker::new().expect("the test must run on the main thread");
        let _app = NSApplication::sharedApplication(mtm);

        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(300.0, 200.0));
        // SAFETY: a plain window created on the main thread.
        let parent_window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                mtm.alloc(),
                rect,
                NSWindowStyleMask::Titled,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        let parent = parent_window.contentView().expect("the parent window has no content view");

        let mut c = Checks { passed: 0, failed: 0 };

        // Path one: the host drops the window.
        let opened = open(&parent, false);
        c.check(
            "the baseview NSView is in the parent's subviews",
            in_subviews(&parent, opened.view),
        );
        c.check(
            "is_open is true for a window that is attached to its parent",
            opened.window.is_open(),
        );
        pump_until(Duration::from_secs(2), || opened.frames.get() > 0);
        c.check("the window is still open after it has run frames", opened.window.is_open());
        let view = opened.view;
        opened.window.close();
        c.check("close removes the NSView from the parent's subviews", !in_subviews(&parent, view));

        // Path two: the window asks to be closed while the host still holds the handle.
        let opened = open(&parent, true);
        c.check("is_open is true before the window asks to close", opened.window.is_open());
        pump_until(Duration::from_secs(2), || !in_subviews(&parent, opened.view));
        let gone = !in_subviews(&parent, opened.view);
        c.check("request_close removes the NSView from the parent's subviews", gone);
        c.check(
            "is_open is false once the NSView is gone from the parent",
            !opened.window.is_open(),
        );
        drop(opened);

        println!();
        if c.failed == 0 {
            println!("test result: ok. {} passed; 0 failed", c.passed);
        } else {
            println!("test result: FAILED. {} passed; {} failed", c.passed, c.failed);
            exit(1);
        }
    }
}
