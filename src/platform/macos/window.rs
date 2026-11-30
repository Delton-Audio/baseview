use crate::dpi::{LogicalSize, PhysicalPosition, Size};
use crate::platform::macos::popup::{self, PopupKind};
use objc2::rc::{autoreleasepool, Retained, Weak};
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSPasteboard, NSPasteboardTypeString, NSView,
    NSWindow,
};
use objc2_foundation::{NSPoint, NSSize, NSString};
use std::cell::Cell;
use std::rc::Rc;

use crate::platform::macos::view::{BaseviewView, ViewParentingType};
use crate::platform::ParentWindowHandle;
use crate::platform::PlatformError;
use crate::platform::Result;
use crate::utils::SizingStrategy;
use crate::wrappers::appkit::{create_window, View};
use crate::*;

pub struct WindowHandle {
    mtm: MainThreadMarker,
    view: Weak<View<BaseviewView>>,
    _window: Option<Retained<NSWindow>>,
    state: Rc<WindowSharedState>,
}

impl Drop for WindowHandle {
    fn drop(&mut self) {
        let Some(view) = self.view.load() else { return };
        let Some(view) = view.inner_ref() else { return };

        BaseviewView::close(view, true);
    }
}

impl WindowHandle {
    pub fn create_window(mut init: WindowInitializer) -> Result<Self> {
        autoreleasepool(|_| {
            let Some(mtm) = MainThreadMarker::new() else {
                panic!("macOS: Windows can only be created on the main thread!")
            };

            // Creates the global NSApplication instance, if it doesn't exist yet
            let _ = NSApplication::sharedApplication(mtm);

            if let Some(parent) = init.settings.parent.take() {
                return Self::create_window_parented(init, parent.inner.view.into_inner(mtm), mtm);
            }

            Self::create_window_standalone(init, mtm)
        })
    }

    pub fn create_window_parented(
        init: WindowInitializer, parent_view: Retained<NSView>, mtm: MainThreadMarker,
    ) -> Result<Self> {
        let parenting =
            ViewParentingType::Parented { parent_view: Weak::from_retained(&parent_view) };

        let backing_scale_factor =
            parent_view.window().map(|w| w.backingScaleFactor()).unwrap_or(1.0);
        let final_size = init.settings.size.to_logical(backing_scale_factor);

        let (ns_view, state) = BaseviewView::new(init, parenting, final_size, mtm)?;

        Ok(Self { mtm, state, _window: None, view: Weak::from_retained(&ns_view) })
    }

    pub fn create_window_standalone(
        init: WindowInitializer, mtm: MainThreadMarker,
    ) -> Result<Self> {
        let window = create_window_with_options(&init.settings, mtm);
        window.setAcceptsMouseMovedEvents(true);

        let final_size = window.contentRectForFrameRect(window.frame()).size;
        let final_size = LogicalSize::new(final_size.width, final_size.height);

        let parenting = ViewParentingType::Windowed { owned_window: Weak::from_retained(&window) };

        let (view, state) = BaseviewView::new(init, parenting, final_size, mtm)?;

        Ok(Self { mtm, state, view: Weak::from_retained(&view), _window: Some(window) })
    }

    /// A root popup: takes the keyboard, and closes itself when the user goes elsewhere.
    pub fn create_popup(init: WindowInitializer, position: PhysicalPosition<i32>) -> Result<Self> {
        Self::create_popup_window(init, position, PopupKind::Root, None)
    }

    /// A popup owned by `owner`: never key, closes with its owner.
    pub fn create_owned_popup(
        init: WindowInitializer, position: PhysicalPosition<i32>, owner: &WindowHandle,
    ) -> Result<Self> {
        if !owner.is_open() {
            return Err(PlatformError::OwnerClosed);
        }
        let owner_window = owner.view.load().and_then(|v| v.window());
        let Some(owner_window) = owner_window else { return Err(PlatformError::OwnerClosed) };

        Self::create_popup_window(init, position, PopupKind::Owned, Some(owner_window))
    }

    /// A click-through tooltip: never key.
    pub fn create_tooltip(
        init: WindowInitializer, position: PhysicalPosition<i32>,
    ) -> Result<Self> {
        Self::create_popup_window(init, position, PopupKind::Tooltip, None)
    }

    fn create_popup_window(
        mut init: WindowInitializer, position: PhysicalPosition<i32>, kind: PopupKind,
        owner_window: Option<Retained<NSWindow>>,
    ) -> Result<Self> {
        autoreleasepool(|_| {
            let Some(mtm) = MainThreadMarker::new() else {
                panic!("macOS: Windows can only be created on the main thread!")
            };

            let app = NSApplication::sharedApplication(mtm);

            init.settings.parent = None;
            init.settings.wait_for_parent = false;

            // The window the user just clicked: a root popup and a tooltip become child windows
            // of it, so they move and minimise with it. An owned popup's parent is its owner.
            let parent = owner_window.or_else(|| app.keyWindow());

            let scale = popup::resolve_scale(
                init.settings.fallback_scale_factor,
                popup::main_screen_scale(mtm),
            );
            // The framework passes physical pixels at its own scale; AppKit works in points.
            let size = init.settings.size.to_logical::<f64>(scale);
            let (x, y) = popup::top_left_in_points(
                f64::from(position.x),
                f64::from(position.y),
                scale,
                popup::primary_screen_height(mtm),
            );

            let panel = popup::create_panel(kind, NSSize::new(size.width, size.height), mtm);
            panel.setFrameTopLeftPoint(NSPoint::new(x, y));
            let window: Retained<NSWindow> = Retained::into_super(panel);

            let parenting =
                ViewParentingType::Windowed { owned_window: Weak::from_retained(&window) };
            let (view, state) = BaseviewView::new(init, parenting, size, mtm)?;

            popup::install(&view, &window, kind, parent, mtm);

            Ok(Self { mtm, state, view: Weak::from_retained(&view), _window: Some(window) })
        })
    }

    pub fn run_until_closed(self) -> Result<()> {
        let Some(view) = self.view.load() else { return Ok(()) };
        let Some(view) = view.inner_ref() else { return Ok(()) };

        BaseviewView::show(view);

        let app = NSApplication::sharedApplication(self.mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

        view.lifetime_tied_to_app.set(Some(Weak::from_retained(&app)));
        app.run();
        view.lifetime_tied_to_app.set(None);

        Ok(())
    }

    pub fn is_open(&self) -> bool {
        // `closed` is set by every way a window ends (close, request_close, drop), so the
        // window is open exactly while it is unset.
        !self.state.closed.get()
    }

    pub fn is_resizable(&self) -> bool {
        self.state.sizing_strategy.is_resizable()
    }

    pub fn min_size(&self) -> Option<Size> {
        self.state.sizing_strategy.min_size()
    }

    pub fn max_size(&self) -> Option<Size> {
        self.state.sizing_strategy.max_size()
    }

    #[inline]
    pub fn handle_main_thread_callback(&self) {
        // No-op
    }

    pub fn size(&self) -> WindowSize {
        WindowSize::from_logical(self.state.size.get(), self.state.scale_factor.get())
    }

    pub fn resize(&self, size: Size) -> Result<()> {
        let Some(view) = self.view.load() else { return Ok(()) };
        let Some(view) = view.inner_ref() else { return Ok(()) };

        BaseviewView::resize(view, size, false, false);

        Ok(())
    }

    pub fn suggest_scale_factor(&self, _scale_factor: f64) -> Result<()> {
        // This does not do anything on macOS: all coordinates are already logical
        Ok(())
    }

    pub fn set_parent(&self, new_parent: ParentWindowHandle) -> Result<()> {
        let Some(view) = self.view.load() else { return Ok(()) };
        let Some(view) = view.inner_ref() else { return Ok(()) };

        BaseviewView::set_parent(view, new_parent.view.into_inner(view.mtm));

        Ok(())
    }

    pub fn show(&self) -> Result<()> {
        let Some(view) = self.view.load() else { return Ok(()) };
        let Some(view) = view.inner_ref() else { return Ok(()) };

        BaseviewView::show(view);
        Ok(())
    }

    pub fn hide(&self) -> Result<()> {
        let Some(view) = self.view.load() else { return Ok(()) };
        let Some(view) = view.inner_ref() else { return Ok(()) };

        BaseviewView::hide(view);
        Ok(())
    }
}

fn create_window_with_options(
    settings: &WindowSettings, mtm: MainThreadMarker,
) -> Retained<NSWindow> {
    let initial_size = settings.size.to_logical(1.0);
    let window = create_window(initial_size, settings, mtm);
    window.center();

    let final_size = settings.size.to_logical(window.backingScaleFactor());
    if final_size != initial_size {
        window.setContentSize(NSSize::new(final_size.width, final_size.height));
    }

    let title = NSString::from_str(&settings.title);
    window.setTitle(&title);

    window
}

pub(crate) struct WindowSharedState {
    pub closed: Cell<bool>,
    pub size: Cell<LogicalSize<f64>>,
    pub scale_factor: Cell<f64>,
    pub sizing_strategy: SizingStrategy,
}

impl WindowSharedState {
    pub fn new(size: LogicalSize<f64>, scale_factor: f64, sizing_strategy: SizingStrategy) -> Self {
        Self {
            closed: false.into(),
            size: size.into(),
            scale_factor: scale_factor.into(),
            sizing_strategy,
        }
    }
}

pub fn copy_to_clipboard(string: &str) {
    let pb = NSPasteboard::generalPasteboard();
    let ns_str = NSString::from_str(string);

    pb.clearContents();
    pb.setString_forType(&ns_str, unsafe { NSPasteboardTypeString });
}
