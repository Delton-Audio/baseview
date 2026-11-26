//! `WindowContext::resize` asks the host (`request_resize`); `resize_without_request` does not, and both resize.
#![cfg(target_os = "windows")]

use baseview::dpi::LogicalSize;
use baseview::host::{Host, HostCallbacks};
use baseview::{
    Event, EventStatus, HandlerError, Window, WindowContext, WindowHandler, WindowSettings,
    WindowSize,
};
use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex};

/// The size the first call asks for, then the second's: both different from the opening size.
const OPENING: (f64, f64) = (100.0, 80.0);
const ASKING: (f64, f64) = (120.0, 90.0);
const SILENT: (f64, f64) = (140.0, 110.0);

#[derive(Default)]
struct Log {
    /// Every `request_resize` the host heard, as (width, height) in physical pixels.
    requests: Vec<(u32, u32)>,
    /// The child's physical size after each step: opening, after `resize`, after `resize_without_request`.
    sizes: Vec<(u32, u32)>,
    /// What `resize` and `resize_without_request` returned.
    results: Vec<bool>,
    done: bool,
}

struct Recorder(Arc<Mutex<Log>>);

impl HostCallbacks for Recorder {
    fn request_resize(&mut self, new_size: WindowSize) -> Result<(), HandlerError> {
        let mut log = self.0.lock().unwrap_or_else(|p| p.into_inner());
        log.requests.push((new_size.physical.width, new_size.physical.height));
        Ok(())
    }

    fn destroyed(&mut self) {}
}

struct Child {
    cx: WindowContext,
    frame: Cell<usize>,
    log: Arc<Mutex<Log>>,
}

fn physical(cx: &WindowContext) -> (u32, u32) {
    let size = cx.size();
    (size.physical.width, size.physical.height)
}

impl WindowHandler for Child {
    fn on_frame(&self) -> Result<(), HandlerError> {
        let frame = self.frame.get().saturating_add(1);
        self.frame.set(frame);
        // The log is NOT held across a resize call: the recorder locks it from inside `request_resize`.
        let record =
            |f: &dyn Fn(&mut Log)| f(&mut self.log.lock().unwrap_or_else(|p| p.into_inner()));
        match frame {
            3 => {
                record(&|log| log.sizes.push(physical(&self.cx)));
                let ok = self.cx.resize(LogicalSize::new(ASKING.0, ASKING.1)).is_ok();
                record(&|log| {
                    log.results.push(ok);
                    log.sizes.push(physical(&self.cx));
                });
            }
            6 => {
                let ok =
                    self.cx.resize_without_request(LogicalSize::new(SILENT.0, SILENT.1)).is_ok();
                record(&|log| {
                    log.results.push(ok);
                    log.sizes.push(physical(&self.cx));
                });
            }
            12 => record(&|log| log.done = true),
            _ => {}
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

struct Owner {
    cx: WindowContext,
    frame: Cell<usize>,
    log: Arc<Mutex<Log>>,
    child: RefCell<Option<Window>>,
}

impl WindowHandler for Owner {
    fn on_frame(&self) -> Result<(), HandlerError> {
        let frame = self.frame.get().saturating_add(1);
        self.frame.set(frame);

        if frame == 5 {
            let log = Arc::clone(&self.log);
            let settings = WindowSettings::new()
                .with_title("resize probe child")
                .with_size(LogicalSize::new(OPENING.0, OPENING.1))
                .with_parent(&self.cx);
            let host = Host::new().with_callbacks(Recorder(Arc::clone(&self.log)));
            let created = Window::create_with_host(
                settings,
                move |cx| Ok(Child { cx, frame: Cell::new(0), log }),
                host,
            );
            match created {
                Ok(window) => {
                    if let Err(e) = window.show() {
                        panic!("could not show the child: {e}");
                    }
                    *self.child.borrow_mut() = Some(window);
                }
                Err(e) => panic!("could not create the child: {e}"),
            }
        }

        let done = self.log.lock().unwrap_or_else(|p| p.into_inner()).done;
        if done || frame > 400 {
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

#[test]
fn only_resize_asks_the_host() {
    let log = Arc::new(Mutex::new(Log::default()));
    let handler_log = Arc::clone(&log);
    let window = match Window::create(
        WindowSettings::new()
            .with_title("resize probe owner")
            .with_size(LogicalSize::new(400.0, 300.0)),
        move |cx| {
            Ok(Owner { cx, frame: Cell::new(0), log: handler_log, child: RefCell::new(None) })
        },
    ) {
        Ok(window) => window,
        Err(e) => panic!("could not create the owner window: {e}"),
    };
    if let Err(e) = window.run_until_closed() {
        panic!("the message loop failed: {e}");
    }

    let log = log.lock().unwrap_or_else(|p| p.into_inner());
    assert!(log.done, "the child never ran its frames: {:?}", log.sizes);
    assert_eq!(log.results, vec![true, true], "a resize call failed");
    let scale_of = |logical: (f64, f64), physical: (u32, u32)| {
        // The test must not depend on the machine's scale: the sizes are compared by ratio to the opening size.
        (physical.0 as f64 / logical.0, physical.1 as f64 / logical.1)
    };
    let &[opening, asked, silent] = log.sizes.as_slice() else {
        panic!("three sizes recorded, got {:?}", log.sizes)
    };
    let scale = scale_of(OPENING, opening);
    let expect = |logical: (f64, f64)| {
        (((logical.0 * scale.0).round()) as u32, ((logical.1 * scale.1).round()) as u32)
    };
    assert_eq!(asked, expect(ASKING), "resize did not resize");
    assert_eq!(
        silent,
        expect(SILENT),
        "resize_without_request did not resize (sizes {:?})",
        log.sizes
    );
    // Exactly one request, from `resize`, with the first size: the second call was silent.
    assert_eq!(
        log.requests,
        vec![expect(ASKING)],
        "the host must hear exactly resize's size and nothing from resize_without_request"
    );
}
