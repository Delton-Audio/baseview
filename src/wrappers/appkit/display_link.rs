//! A view's display link (`-[NSView displayLinkWithTarget:selector:]`, macOS 14 and later): a
//! callback once per refresh of the screen the view is on, following the view when it moves to
//! another screen, and paused by AppKit while the view is not visible.
//!
//! The link calls a selector on a target object. The target is an instance of a small `NSObject`
//! subclass registered once per binary under a unique name (two plugins each carry their own copy
//! of this crate, so a fixed class name would collide in the host process), and it owns the
//! closure the tick runs. The link retains its target; the handle invalidates the link when it
//! drops, which releases the target and with it the closure.

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, ClassBuilder, NSObject, Sel};
use objc2::{msg_send, sel, ClassType, Encode, Encoding};
use objc2_app_kit::NSView;
use objc2_foundation::{NSRunLoop, NSRunLoopCommonModes};
use std::ffi::{c_void, CStr};
use std::sync::OnceLock;

use super::new_class_name;

/// The target's instance variable holding the closure: a `Box<Box<dyn Fn()>>` as a raw pointer.
const CLOSURE_IVAR: &CStr = c"baseviewDisplayLinkClosure";

/// `CAFrameRateRange` from QuartzCore: the rates a display link may run at.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct FrameRateRange {
    minimum: f32,
    maximum: f32,
    preferred: f32,
}

// SAFETY: the layout and the encoding match QuartzCore's `CAFrameRateRange` (three `float`s).
unsafe impl Encode for FrameRateRange {
    const ENCODING: Encoding =
        Encoding::Struct("CAFrameRateRange", &[Encoding::Float, Encoding::Float, Encoding::Float]);
}

impl FrameRateRange {
    /// `None`: the screen's own rate (`CAFrameRateRangeDefault`, all zero). `Some(hz)`: that rate.
    fn for_cap(cap: Option<f64>) -> Self {
        match cap {
            Some(hz) if hz.is_finite() && hz > 0.0 => {
                let hz = hz as f32;
                Self { minimum: hz, maximum: hz, preferred: hz }
            }
            _ => Self { minimum: 0.0, maximum: 0.0, preferred: 0.0 },
        }
    }
}

type Closure = Box<dyn Fn()>;

/// A running display link. Dropping it stops the link.
pub struct DisplayLinkHandle {
    link: Retained<AnyObject>,
}

impl DisplayLinkHandle {
    /// A link on `view`'s screen that runs `closure` every refresh, in the main run loop's common
    /// modes (so frames continue while AppKit tracks a mouse drag or runs a modal loop). `None`
    /// before macOS 14, where `NSView` has no display link.
    pub fn new(view: &NSView, closure: impl Fn() + 'static) -> Option<Self> {
        let create = sel!(displayLinkWithTarget:selector:);
        // SAFETY: `respondsToSelector:` is safe to send to any NSObject.
        let supported: bool = unsafe { msg_send![view, respondsToSelector: create] };
        if !supported {
            return None;
        }

        let class = target_class();
        // SAFETY: `new` on an NSObject subclass returns a +1 object of that class.
        let target: Retained<AnyObject> = unsafe { msg_send![class, new] };
        let closure: Box<Closure> = Box::new(Box::new(closure));
        let ivar = class.instance_variable(CLOSURE_IVAR)?;
        // SAFETY: the ivar was declared as `*mut c_void` on this class, and `target` is an
        // instance of it. Ownership of the box moves into the target (freed in its `dealloc`).
        unsafe { *ivar.load_ptr::<*mut c_void>(&target) = Box::into_raw(closure).cast() };

        // SAFETY: the selector and its argument types match `-[NSView displayLinkWithTarget:
        // selector:]` (macOS 14, checked above); it returns an autoreleased `CADisplayLink`.
        let link: Option<Retained<AnyObject>> = unsafe {
            msg_send![view, displayLinkWithTarget: &*target, selector: sel!(baseviewDisplayLinkTick:)]
        };
        let link = link?;

        let run_loop = NSRunLoop::mainRunLoop();
        // SAFETY: `addToRunLoop:forMode:` takes a run loop and a mode string; the common-modes
        // constant is a valid, static `NSRunLoopMode`.
        unsafe {
            let () = msg_send![&*link, addToRunLoop: &*run_loop, forMode: NSRunLoopCommonModes];
        }

        Some(Self { link })
    }

    /// Asks for `cap` frames a second (`None`: the screen's rate). AppKit picks the nearest rate
    /// the screen supports.
    pub fn set_frame_rate_cap(&self, cap: Option<f64>) {
        let range = FrameRateRange::for_cap(cap);
        // SAFETY: `setPreferredFrameRateRange:` takes a `CAFrameRateRange` by value.
        unsafe {
            let () = msg_send![&*self.link, setPreferredFrameRateRange: range];
        }
    }
}

impl Drop for DisplayLinkHandle {
    fn drop(&mut self) {
        // SAFETY: `invalidate` removes the link from every run loop and releases its target. It
        // is safe to call from inside the link's own callback (the tick retains the target for
        // the duration, see `tick`).
        unsafe {
            let () = msg_send![&*self.link, invalidate];
        }
    }
}

/// The per-binary target class. Registered once and never disposed: a link can outlive its handle
/// briefly through autorelease, and disposing a class with live instances is undefined.
fn target_class() -> &'static AnyClass {
    static CLASS: OnceLock<&'static AnyClass> = OnceLock::new();

    CLASS.get_or_init(|| {
        let class_name = new_class_name("BaseviewDisplayLinkTarget_");
        let Some(mut builder) = ClassBuilder::new(&class_name, NSObject::class()) else {
            panic!(
                "Failed to construct new class '{}' using ClassBuilder",
                class_name.to_string_lossy()
            );
        };
        builder.add_ivar::<*mut c_void>(CLOSURE_IVAR);

        // SAFETY: the signatures match `-[target baseviewDisplayLinkTick:(CADisplayLink *)]` and
        // `-[NSObject dealloc]`.
        unsafe {
            builder.add_method(
                sel!(baseviewDisplayLinkTick:),
                tick as unsafe extern "C-unwind" fn(_, _, _),
            );
            builder.add_method(sel!(dealloc), dealloc as unsafe extern "C-unwind" fn(_, _));
        }

        builder.register()
    })
}

/// The closure stored on `this`, if any.
///
/// # Safety
///
/// `this` must be an instance of [`target_class`].
unsafe fn closure_of(this: &AnyObject) -> *mut Closure {
    let Some(ivar) = this.class().instance_variable(CLOSURE_IVAR) else {
        return std::ptr::null_mut();
    };
    *ivar.load_ptr::<*mut c_void>(this) as *mut Closure
}

unsafe extern "C-unwind" fn tick(this: &AnyObject, _sel: Sel, _link: *mut AnyObject) {
    // The closure may drop the handle (a frame that closes the window), which invalidates the
    // link and releases the target; holding a reference keeps the closure alive until it returns.
    let _keep: Option<Retained<AnyObject>> =
        Retained::retain(this as *const AnyObject as *mut AnyObject);
    let closure = closure_of(this);
    if let Some(closure) = closure.as_ref() {
        closure();
    }
}

unsafe extern "C-unwind" fn dealloc(this: *mut AnyObject, _sel: Sel) {
    if let Some(object) = this.as_ref() {
        let closure = closure_of(object);
        if !closure.is_null() {
            drop(Box::from_raw(closure));
        }
    }
    // Our superclass is NSObject, whose `dealloc` must run last.
    let () = msg_send![super(&*this, NSObject::class()), dealloc];
}
