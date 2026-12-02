#![expect(deprecated, reason = "Allow use of NSFilenamesPboardType for now")]

use super::keyboard::{make_modifiers, KeyboardState};
use super::popup::{self, PopupState};
use super::window::WindowSharedState;
use crate::dpi::{LogicalPosition, LogicalSize, Size};
use crate::host::Host;
use crate::platform::macos::cursor::CursorManager;
use crate::platform::*;
use crate::tracing::warn;
use crate::utils::SizingStrategy;
use crate::window::WindowInitializer;
use crate::wrappers::appkit::*;
use crate::MouseEvent::{ButtonPressed, ButtonReleased};
use crate::{
    DropData, DropEffect, Event, EventStatus, MouseButton, MouseEvent, ScrollDelta, WindowEvent,
    WindowHandler, WindowSize,
};
use objc2::__framework_prelude::Retained;
use objc2::rc::Weak;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{msg_send, AllocAnyThread, ClassType, MainThreadMarker};
use objc2_app_kit::{
    NSApplication, NSDragOperation, NSDraggingInfo, NSEvent, NSFilenamesPboardType, NSScreen,
    NSTrackingArea, NSTrackingAreaOptions, NSView, NSWindow,
};
use objc2_foundation::{NSArray, NSNotification, NSPoint, NSPointInRect, NSRect, NSSize, NSString};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

pub enum ViewParentingType {
    Parented { parent_view: Weak<NSView> },
    Windowed { owned_window: Weak<NSWindow> },
    Uninitialized,
}

impl ViewParentingType {
    fn setup(&self, child: &View<BaseviewView>) {
        match self {
            ViewParentingType::Parented { parent_view } => {
                if let Some(parent_view) = parent_view.load() {
                    parent_view.addSubview(child);
                }
            }
            ViewParentingType::Windowed { owned_window, .. } => {
                if let Some(owned_window) = owned_window.load() {
                    owned_window.setContentView(Some(child));
                    set_delegate(&owned_window, child);
                }
            }
            _ => {}
        }
    }

    fn teardown(self) {
        if let ViewParentingType::Windowed { owned_window: parent_window } = self {
            if let Some(parent_window) = parent_window.load() {
                parent_window.close();
            }
        }
    }
}

/// What drives `on_frame`: the view's display link (macOS 14 and later, every refresh of the
/// screen the view is on), or before that a timer at the screen's refresh rate. Upstream used a
/// fixed 15 ms timer (66 Hz on every screen) in the default run-loop mode only.
///
/// AppKit pauses a display link while its view is not visible (a hidden, minimised, occluded or
/// never-shown window). A handler's `on_frame` also does work that is not drawing (it applies state
/// changes and tells the host about them), so beside the link a slow keep-alive timer ticks
/// `on_frame` whenever the link has been quiet for [`KEEP_ALIVE_QUIET`].
enum FrameSource {
    Link {
        link: DisplayLinkHandle,
        #[expect(dead_code, reason = "held for its Drop, which stops the timer")]
        keep_alive: Option<TimerHandle>,
    },
    Timer(#[expect(dead_code, reason = "held for its Drop, which stops the timer")] TimerHandle),
}

/// How often the keep-alive looks whether the display link is quiet (10 frames a second while the
/// view is not visible).
const KEEP_ALIVE_INTERVAL_S: f64 = 0.1;
/// How long the display link must be quiet before the keep-alive ticks: longer than the slowest
/// link (a cap of 10 Hz ticks every 100 ms), so a visible view never gets a second tick.
const KEEP_ALIVE_QUIET: Duration = Duration::from_millis(250);

pub(crate) struct BaseviewView {
    pub(crate) state: Rc<WindowSharedState>,
    pub(crate) mtm: MainThreadMarker,
    window_handler: WindowHandlerContainer,

    frame_source: RefCell<Option<FrameSource>>,
    /// The handler's cap (`WindowContext::set_frame_rate_cap`), `None` for the screen's rate.
    frame_rate_cap: Cell<Option<f64>>,
    notification_center_observer: Cell<Option<NotificationCenterObserver>>,

    keyboard_state: KeyboardState,

    parenting: RefCell<ViewParentingType>,
    /// Set for popup, owned popup and tooltip panels only.
    pub(crate) popup: RefCell<Option<PopupState>>,
    pub(crate) lifetime_tied_to_app: Cell<Option<Weak<NSApplication>>>,

    host: Host,
    pub(crate) cursor_manager: CursorManager,

    #[cfg(feature = "opengl")]
    pub(crate) gl_context: std::cell::OnceCell<super::gl::GlContext>,
}

impl BaseviewView {
    pub fn new(
        init: WindowInitializer, parenting: ViewParentingType, final_size: LogicalSize<f64>,
        mtm: MainThreadMarker,
    ) -> Result<(Retained<View<Self>>, Rc<WindowSharedState>)> {
        let view_rect =
            NSRect::new(NSPoint::ZERO, NSSize::new(final_size.width, final_size.height));

        let state = Rc::new(WindowSharedState::new(
            final_size,
            1.0,
            SizingStrategy::from_settings(&init.settings),
        ));

        let inner = BaseviewView {
            mtm,
            state: Rc::clone(&state),

            keyboard_state: KeyboardState::new(),
            frame_source: RefCell::new(None),
            frame_rate_cap: Cell::new(None),
            window_handler: WindowHandlerContainer::new(),
            notification_center_observer: None.into(),
            parenting: ViewParentingType::Uninitialized.into(),
            popup: RefCell::new(None),
            host: init.host,
            lifetime_tied_to_app: None.into(),
            cursor_manager: CursorManager::new(),

            #[cfg(feature = "opengl")]
            gl_context: std::cell::OnceCell::new(),
        };

        let view = View::new(view_rect, inner, |view| {
            // Set up parenting before handler setup
            parenting.setup(view.view);
            view.parenting.replace(parenting);

            view.state.scale_factor.set(view.view.backing_scale_factor());
            view.state.size.set(view.view.size());

            Self::apply_size_constraints(view);

            #[cfg(feature = "opengl")]
            if let Some(gl_config) = init.settings.gl_config {
                let gl_context = super::gl::GlContext::create(view.view, gl_config, view.mtm)?;
                let Ok(()) = view.gl_context.set(gl_context) else { unreachable!() };
            }

            let context = WindowContext::new(view);
            let handler = init.builder.build(crate::WindowContext::new(context))?;

            // Initialize handler
            view.window_handler.set(handler);

            // Set up anything that might trigger events to the handler

            // SAFETY: This static is a read-only constant
            let ns_filenames_pboard_type = unsafe { NSFilenamesPboardType };
            view.view.registerForDraggedTypes(&NSArray::from_slice(&[ns_filenames_pboard_type]));

            Self::start_frames(view);

            let notifier_view = Weak::new(view.view);
            let observer = NotificationCenterObserver::register_window_key_change(move |n| {
                if let Some(view) = notifier_view.load() {
                    if let Some(view) = view.inner_ref() {
                        BaseviewView::handle_notification(view, n);
                    }
                }
            });
            view.notification_center_observer.set(Some(observer));

            Ok(())
        })?;

        Ok((view, state))
    }

    pub fn show(this: ViewRef<Self>) {
        let Ok(parent) = this.parenting.try_borrow() else { return };

        if let ViewParentingType::Windowed { owned_window } = &*parent {
            if let Some(window) = owned_window.load() {
                // Only a root popup may take the keyboard; an owned popup or a tooltip shown
                // later through `Window::show` must not.
                let kind = this.popup.try_borrow().ok().and_then(|p| p.as_ref().map(|p| p.kind));
                match kind {
                    Some(kind) => popup::show(&window, kind),
                    None => window.makeKeyAndOrderFront(None),
                }
            }
        }
    }

    pub fn hide(this: ViewRef<Self>) {
        let Ok(parent) = this.parenting.try_borrow() else { return };

        if let ViewParentingType::Windowed { owned_window } = &*parent {
            if let Some(window) = owned_window.load() {
                window.orderOut(None)
            }
        }
    }

    pub fn close(this: ViewRef<Self>, from_host: bool) {
        // A close can come back around (a popup's window closing makes another window key, which
        // can dismiss a popup that is already closing), so only the first one runs.
        if this.state.closed.replace(true) {
            return;
        }

        // Popups first: AppKit does not close child windows with their parent. Children close
        // before this window leaves its parent, and this window closes last.
        if let Some(window) = this.view.window() {
            popup::close_children_of(&window);
        }
        let popup_state = this.popup.take();
        popup::detach(this.view, popup_state);

        this.view.removeFromSuperview();
        this.notification_center_observer.take();
        this.frame_source.take();
        this.window_handler.destroy();

        let parenting = this.parenting.replace(ViewParentingType::Uninitialized);
        parenting.teardown();

        if let Some(app) = this.lifetime_tied_to_app.take() {
            if let Some(app) = app.load() {
                app.stop(Some(&app));
            }
        }

        if !from_host {
            this.host.notify_destroyed();
        }
    }

    pub fn set_parent(this: ViewRef<Self>, new_parent: Retained<NSView>) {
        let previous_parenting = this.parenting.replace(ViewParentingType::Uninitialized);
        previous_parenting.teardown();

        let parenting = ViewParentingType::Parented { parent_view: Weak::from(new_parent) };
        parenting.setup(this.view);

        this.parenting.replace(parenting);
    }

    pub fn resize(this: ViewRef<Self>, size: Size, notify_host: bool, from_window: bool) {
        let size = size.to_logical::<f64>(this.view.backing_scale_factor());
        // NOTE: macOS gives you a personal rave if you pass in fractional pixels here. Even
        // though the size is in fractional pixels.
        let size = NSSize::new(size.width.round(), size.height.round());

        this.view.setFrameSize(size);
        this.view.setNeedsDisplay(true);

        // When using OpenGL the `NSOpenGLView` needs to be resized separately? Why? Because
        // macOS.
        #[cfg(feature = "opengl")]
        if let Some(gl_context) = this.gl_context.get() {
            gl_context.resize(size);
        }

        if !from_window {
            // If this is a standalone window then we'll also need to resize the window itself
            if let ViewParentingType::Windowed { owned_window } = &*this.parenting.borrow() {
                if let Some(owned_window) = owned_window.load() {
                    owned_window.setContentSize(size);
                }
            }
        }

        Self::view_did_change_backing_properties(this, notify_host);
    }

    /// Trigger the event immediately and return the event status.
    fn trigger_event(this: ViewRef<Self>, event: Event) -> EventStatus {
        this.window_handler.use_handler(|h| h.on_event(event)).unwrap_or(EventStatus::Ignored)
    }

    /// Starts the frame source: the display link when the OS has one, else the timer.
    fn start_frames(this: ViewRef<Self>) {
        let tick = || {
            let frame_view = Weak::new(this.view);
            move || {
                if let Some(view) = frame_view.load() {
                    if let Some(view) = view.inner_ref() {
                        Self::trigger_frame(view);
                    }
                }
            }
        };
        // When the link last ticked, shared by the link's closure and the keep-alive's.
        let last_link = Rc::new(Cell::new(Instant::now()));
        let link_tick = {
            let tick = tick();
            let last_link = Rc::clone(&last_link);
            move || {
                last_link.set(Instant::now());
                tick();
            }
        };
        let source = match DisplayLinkHandle::new(this.view, link_tick) {
            Some(link) => {
                link.set_frame_rate_cap(this.frame_rate_cap.get());
                let tick = tick();
                let keep_alive = TimerHandle::new(KEEP_ALIVE_INTERVAL_S, move || {
                    if last_link.get().elapsed() >= KEEP_ALIVE_QUIET {
                        tick();
                    }
                });
                Some(FrameSource::Link { link, keep_alive })
            }
            None => {
                let hz = Self::display_refresh_rate(this).unwrap_or(60.0).max(1.0);
                TimerHandle::new(1.0 / hz, tick()).map(FrameSource::Timer)
            }
        };
        this.frame_source.replace(source);
    }

    /// The refresh rate of the screen the view is on (the main screen while it is in no window).
    pub(crate) fn display_refresh_rate(this: ViewRef<Self>) -> Option<f64> {
        let screen = this
            .view
            .window()
            .and_then(|window| window.screen())
            .or_else(|| NSScreen::mainScreen(this.mtm))?;
        let hz = screen.maximumFramesPerSecond();
        (hz > 0).then_some(hz as f64)
    }

    /// Caps the frame rate (`None`: the screen's rate). The display link takes it as its preferred
    /// rate. The pre-macOS 14 timer keeps the screen's rate: replacing it from inside its own tick
    /// (where a handler sets the cap) is not safe, and a handler that caps skips ticks anyway.
    pub(crate) fn set_frame_rate_cap(this: ViewRef<Self>, cap: Option<f64>) {
        if this.frame_rate_cap.replace(cap) == cap {
            return;
        }
        if let Ok(source) = this.frame_source.try_borrow() {
            if let Some(FrameSource::Link { link, .. }) = &*source {
                link.set_frame_rate_cap(cap);
            }
        }
    }

    fn trigger_frame(this: ViewRef<Self>) {
        if let Some(Err(e)) = this.window_handler.use_handler(|h| h.on_frame()) {
            warn!("Error while rendering frame: {}", e);
            Self::close(this, false);
        }
    }

    fn apply_size_constraints(this: ViewRef<Self>) {
        let ViewParentingType::Windowed { owned_window } = &*this.parenting.borrow() else {
            return;
        };
        let Some(window) = owned_window.load() else { return };
        let scale_factor = window.backingScaleFactor();

        if let Some(min_size) = this.state.sizing_strategy.min_size() {
            let min_size = min_size.to_logical(scale_factor);
            window.setContentMinSize(NSSize::new(min_size.width, min_size.height));
        }

        if let Some(max_size) = this.state.sizing_strategy.max_size() {
            let max_size = max_size.to_logical(scale_factor);
            window.setContentMaxSize(NSSize::new(max_size.width, max_size.height));
        }
    }
}

impl Drop for BaseviewView {
    fn drop(&mut self) {
        self.state.closed.set(true);
    }
}

impl ViewImpl for BaseviewView {
    fn become_first_responder(this: ViewRef<Self>) -> bool {
        let Some(window) = this.view.window() else {
            return true;
        };

        if window.isKeyWindow() {
            Self::trigger_event(this, Event::Window(WindowEvent::Focused));
        }

        true
    }

    fn resign_first_responder(this: ViewRef<Self>) -> bool {
        Self::trigger_event(this, Event::Window(WindowEvent::Unfocused));
        true
    }

    fn window_should_close(this: ViewRef<Self>) -> bool {
        Self::trigger_event(this, Event::Window(WindowEvent::WillClose));
        Self::close(this, false);

        true
    }

    fn window_did_resize(this: ViewRef<Self>) {
        let Some(window) = this.view.window() else { return };

        let size = window.contentRectForFrameRect(window.frame()).size;
        let size = LogicalSize::new(size.width, size.height);

        BaseviewView::resize(this, size.into(), true, true);
    }

    fn view_did_change_backing_properties(this: ViewRef<Self>, notify_host: bool) {
        let current_size = this.view.size();
        let current_scale_factor = this.view.backing_scale_factor();

        if this.state.scale_factor.get() != current_scale_factor {
            Self::apply_size_constraints(this);
        }

        // Only send the event when the window's size has actually changed to be in line with the
        // other platform implementations
        if this.state.scale_factor.get() != current_scale_factor
            || this.state.size.get() != current_size
        {
            let previous = this.state.size.replace(current_size);
            this.state.scale_factor.set(current_scale_factor);
            let new_size = WindowSize::from_logical(current_size, current_scale_factor);

            let result = this.window_handler.use_handler(|h| h.resized(new_size));

            if let Some(Err(e)) = result {
                warn!("Window Handler failed to resize: {}", e);
                this.state.size.set(previous);

                Self::resize(this, previous.into(), false, false);
                return;
            }

            if notify_host {
                if let Err(e) = this.host.request_resize(new_size) {
                    warn!("Host failed to resize parent view: {}", e);

                    Self::resize(this, previous.into(), false, false);
                }
            }
        }
    }

    /// `hitTest:` override that collapses hits on baseview's internal
    /// OpenGL render subview to this NSView.
    ///
    /// `src/gl/gl` attaches an `NSOpenGLView` as a subview of this
    /// view so the GL context is isolated from event handling. The side
    /// effect is that `[NSView hitTest:]` returns the GL subview for
    /// every click inside our frame — `NSOpenGLView` inherits the
    /// default `acceptsFirstMouse:` which returns `NO`, so AppKit treats
    /// the first click in a non-key window as an activation click and
    /// never dispatches `mouseDown:`. That's the "first click dead zone"
    /// symptom reported in baseview#129 / #202 / #169.
    ///
    /// Fix: if the hit lands on our own GL render subview (pointer
    /// equality against the `NSOpenGLView` stored in `GlContext`),
    /// collapse the result to `self`. AppKit then asks US about
    /// `acceptsFirstMouse:` (we return `YES`), and `mouseDown:` is
    /// dispatched on the first click. Hits on any other subview pass
    /// through unchanged — we only redirect our own render child, not
    /// anything the consumer may add.
    ///
    /// No-op without the `opengl` feature: there's no GL subview to
    /// collapse, so the override pass-through is equivalent to the
    /// default implementation.
    fn hit_test(this: ViewRef<'_, Self>, point: NSPoint) -> Option<&NSView> {
        let superclass = NSView::class();

        // SAFETY: Our superclass is NSView
        let super_result: Option<&NSView> =
            unsafe { msg_send![super(this.view, superclass), hitTest: point] };
        let super_result = super_result?;

        #[cfg(feature = "opengl")]
        {
            if let Some(gl_context) = this.gl_context.get() {
                if *super_result == **gl_context.view {
                    return Some(this.view);
                }
            }
        }

        Some(super_result)
    }

    fn view_will_move_to_window(this: ViewRef<Self>, new_window: Option<&NSWindow>) {
        let tracking_areas = this.view.trackingAreas();

        match new_window {
            None => {
                if tracking_areas.count() > 0 {
                    let tracking_area = tracking_areas.objectAtIndex(0);
                    this.view.removeTrackingArea(&tracking_area);
                }
            }
            Some(new_window) => {
                if tracking_areas.is_empty() {
                    let tracking_area = new_tracking_area(this.view);
                    this.view.addTrackingArea(&tracking_area);
                }

                new_window.setAcceptsMouseMovedEvents(true);
                new_window.makeFirstResponder(Some(this.view));
            }
        }

        unsafe {
            let () = msg_send![super(this.view, NSView::class()), viewWillMoveToWindow: new_window];
        }
    }

    fn update_tracking_areas(this: ViewRef<Self>) {
        let tracking_areas = this.view.trackingAreas();
        if tracking_areas.count() > 0 {
            let tracking_area = tracking_areas.objectAtIndex(0);
            this.view.removeTrackingArea(&tracking_area);
        }

        let tracking_area = new_tracking_area(this.view);

        this.view.addTrackingArea(&tracking_area);
    }

    fn mouse_moved(this: ViewRef<Self>, event: &NSEvent) {
        let point = this.view.convertPoint_fromView(event.locationInWindow(), None);

        let position = LogicalPosition { x: point.x, y: point.y };

        Self::trigger_event(
            this,
            Event::Mouse(MouseEvent::CursorMoved {
                position: position.to_physical(this.state.scale_factor.get()),
                modifiers: make_modifiers(event.modifierFlags()),
            }),
        );

        // SAFETY: Our superclass is NSView
        let _: () = unsafe { msg_send![super(this.view, NSView::class()), mouseMoved: event] };
    }

    fn scroll_wheel(this: ViewRef<Self>, event: &NSEvent) {
        let x = event.scrollingDeltaX() as f32;
        let y = event.scrollingDeltaY() as f32;

        let delta = if event.hasPreciseScrollingDeltas() {
            ScrollDelta::Pixels { x, y }
        } else {
            ScrollDelta::Lines { x, y }
        };

        Self::trigger_event(
            this,
            Event::Mouse(MouseEvent::WheelScrolled {
                delta,
                modifiers: make_modifiers(event.modifierFlags()),
            }),
        );
    }

    fn dragging_entered(
        this: ViewRef<Self>, sender: Option<&ProtocolObject<dyn NSDraggingInfo>>,
    ) -> NSDragOperation {
        let modifiers = this.keyboard_state.last_mods();
        let drop_data = get_drop_data(sender);

        let event = MouseEvent::DragEntered {
            position: get_drag_position(sender).to_physical(this.view.backing_scale_factor()),
            modifiers: make_modifiers(modifiers),
            data: drop_data,
        };

        on_event(this, event)
    }

    fn dragging_updated(
        this: ViewRef<Self>, sender: Option<&ProtocolObject<dyn NSDraggingInfo>>,
    ) -> NSDragOperation {
        let modifiers = this.keyboard_state.last_mods();
        let drop_data = get_drop_data(sender);

        let event = MouseEvent::DragMoved {
            position: get_drag_position(sender).to_physical(this.view.backing_scale_factor()),
            modifiers: make_modifiers(modifiers),
            data: drop_data,
        };

        on_event(this, event)
    }

    fn prepare_for_drag_operation(
        _this: ViewRef<Self>, _sender: Option<&ProtocolObject<dyn NSDraggingInfo>>,
    ) -> bool {
        // Always accept drag operation if we get this far
        // This function won't be called unless dragging_entered/updated
        // has returned an acceptable operation
        true
    }

    fn perform_drag_operation(
        this: ViewRef<Self>, sender: Option<&ProtocolObject<dyn NSDraggingInfo>>,
    ) -> bool {
        let modifiers = this.keyboard_state.last_mods();
        let drop_data = get_drop_data(sender);

        let event = MouseEvent::DragDropped {
            position: get_drag_position(sender).to_physical(this.view.backing_scale_factor()),
            modifiers: make_modifiers(modifiers),
            data: drop_data,
        };

        let event_status = Self::trigger_event(this, Event::Mouse(event));

        matches!(event_status, EventStatus::AcceptDrop(_))
    }

    fn dragging_exited(this: ViewRef<Self>, _sender: Option<&ProtocolObject<dyn NSDraggingInfo>>) {
        on_event(this, MouseEvent::DragLeft);
    }

    fn handle_notification(this: ViewRef<Self>, notification: &NSNotification) {
        let Some(window) = this.view.window() else { return };
        // The subject of the notification, in this case an NSWindow object.
        let Some(notification_object) = notification.object().and_then(|o| o.downcast().ok())
        else {
            return;
        };

        // Only trigger focus events if the NSWindow that's being notified about is our window,
        // and if the window's first responder is our NSView.
        if window != notification_object {
            return;
        }

        let Some(first_responder) = window.firstResponder() else { return };

        // If the first responder isn't our NSView, the focus events will instead be triggered
        // by the becomeFirstResponder and resignFirstResponder methods on the NSView itself.
        if !this.view.isEqual(Some(&first_responder)) {
            return;
        }

        Self::trigger_event(
            this,
            Event::Window(if window.isKeyWindow() {
                WindowEvent::Focused
            } else {
                WindowEvent::Unfocused
            }),
        );
    }

    fn mouse_down(this: ViewRef<Self>, event: &NSEvent) {
        Self::trigger_event(
            this,
            Event::Mouse(ButtonPressed {
                button: MouseButton::Left,
                modifiers: make_modifiers(event.modifierFlags()),
            }),
        );
    }

    fn mouse_up(this: ViewRef<Self>, event: &NSEvent) {
        Self::trigger_event(
            this,
            Event::Mouse(ButtonReleased {
                button: MouseButton::Left,
                modifiers: make_modifiers(event.modifierFlags()),
            }),
        );
    }

    fn right_mouse_down(this: ViewRef<Self>, event: &NSEvent) {
        Self::trigger_event(
            this,
            Event::Mouse(ButtonPressed {
                button: MouseButton::Right,
                modifiers: make_modifiers(event.modifierFlags()),
            }),
        );
    }

    fn right_mouse_up(this: ViewRef<Self>, event: &NSEvent) {
        Self::trigger_event(
            this,
            Event::Mouse(ButtonReleased {
                button: MouseButton::Right,
                modifiers: make_modifiers(event.modifierFlags()),
            }),
        );
    }

    fn other_mouse_down(this: ViewRef<Self>, event: &NSEvent) {
        Self::trigger_event(
            this,
            Event::Mouse(ButtonPressed {
                button: MouseButton::Middle,
                modifiers: make_modifiers(event.modifierFlags()),
            }),
        );
    }

    fn other_mouse_up(this: ViewRef<Self>, event: &NSEvent) {
        Self::trigger_event(
            this,
            Event::Mouse(ButtonReleased {
                button: MouseButton::Middle,
                modifiers: make_modifiers(event.modifierFlags()),
            }),
        );
    }

    fn mouse_entered(this: ViewRef<Self>) {
        this.cursor_manager.set_is_inside(true);
        Self::trigger_event(this, Event::Mouse(MouseEvent::CursorEntered));
    }

    fn mouse_exited(this: ViewRef<Self>) {
        this.cursor_manager.set_is_inside(false);
        Self::trigger_event(this, Event::Mouse(MouseEvent::CursorLeft));
    }

    fn cursor_update(this: ViewRef<Self>, event: Option<&NSEvent>) -> bool {
        let Some(event) = event else { return false };
        let point = this.view.convertPoint_fromView(event.locationInWindow(), None);
        if NSPointInRect(point, this.view.frame()) {
            this.cursor_manager.update_to_current_cursor();
            true
        } else {
            false
        }
    }

    fn key_down(this: ViewRef<Self>, event: &NSEvent) {
        if let Some(key_event) = this.keyboard_state.process_native_event(event) {
            let status = Self::trigger_event(this, Event::Keyboard(key_event));

            if let EventStatus::Ignored = status {
                unsafe {
                    let superclass = msg_send![this.view, superclass];

                    let () = msg_send![super(this.view, superclass), keyDown:event];
                }
            }
        }
    }

    fn key_up(this: ViewRef<Self>, event: &NSEvent) {
        if let Some(key_event) = this.keyboard_state.process_native_event(event) {
            let status = Self::trigger_event(this, Event::Keyboard(key_event));

            if let EventStatus::Ignored = status {
                unsafe {
                    let superclass = msg_send![this.view, superclass];

                    let () = msg_send![super(this.view, superclass), keyUp:event];
                }
            }
        }
    }

    fn flags_changed(this: ViewRef<Self>, event: &NSEvent) {
        if let Some(key_event) = this.keyboard_state.process_native_event(event) {
            let status = Self::trigger_event(this, Event::Keyboard(key_event));

            if let EventStatus::Ignored = status {
                unsafe {
                    let superclass = msg_send![this.view, superclass];

                    let () = msg_send![super(this.view, superclass), flagsChanged:event];
                }
            }
        }
    }
}

/// Info:
/// https://developer.apple.com/documentation/appkit/nstrackingarea
/// https://developer.apple.com/documentation/appkit/nstrackingarea/options
/// https://developer.apple.com/documentation/appkit/nstrackingareaoptions.
fn new_tracking_area(this: &NSView) -> Retained<NSTrackingArea> {
    let options = NSTrackingAreaOptions::MouseEnteredAndExited
        | NSTrackingAreaOptions::MouseMoved
        | NSTrackingAreaOptions::CursorUpdate
        // Not ActiveInKeyWindow: an owned popup is never key, and the editor is not key while a
        // root popup is, and both still need hover and cursor updates.
        | NSTrackingAreaOptions::ActiveInActiveApp
        | NSTrackingAreaOptions::InVisibleRect
        | NSTrackingAreaOptions::EnabledDuringMouseDrag;

    // SAFETY: `this` is of the correct type (NSView)
    unsafe {
        NSTrackingArea::initWithRect_options_owner_userInfo(
            NSTrackingArea::alloc(),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0)),
            options,
            Some(this),
            None,
        )
    }
}

fn get_drag_position(sender: Option<&ProtocolObject<dyn NSDraggingInfo>>) -> LogicalPosition<f64> {
    let point = match sender {
        Some(sender) => sender.draggingLocation(),
        None => NSPoint::ZERO,
    };

    LogicalPosition::new(point.x, point.y)
}

fn get_drop_data(sender: Option<&ProtocolObject<dyn NSDraggingInfo>>) -> DropData {
    let Some(sender) = sender else {
        return DropData::None;
    };

    let pasteboard = sender.draggingPasteboard();
    let Some(file_list) = pasteboard.propertyListForType(unsafe { NSFilenamesPboardType }) else {
        return DropData::None;
    };

    let Ok(file_list) = file_list.downcast::<NSArray>() else {
        return DropData::None;
    };

    let files = file_list
        .into_iter()
        .filter_map(|s| s.downcast::<NSString>().ok())
        .map(|s| s.to_string().into())
        .collect();

    DropData::Files(files)
}

fn on_event(this: ViewRef<BaseviewView>, event: MouseEvent) -> NSDragOperation {
    let event_status = BaseviewView::trigger_event(this, Event::Mouse(event));
    match event_status {
        EventStatus::AcceptDrop(DropEffect::Copy) => NSDragOperation::Copy,
        EventStatus::AcceptDrop(DropEffect::Move) => NSDragOperation::Move,
        EventStatus::AcceptDrop(DropEffect::Link) => NSDragOperation::Link,
        EventStatus::AcceptDrop(DropEffect::Scroll) => NSDragOperation::Generic,
        _ => NSDragOperation::None,
    }
}

pub struct WindowHandlerContainer {
    inner: RefCell<Option<Box<dyn WindowHandler>>>,
    must_be_destroyed: Cell<bool>,
}

impl WindowHandlerContainer {
    pub fn new() -> WindowHandlerContainer {
        Self { inner: RefCell::new(None), must_be_destroyed: false.into() }
    }

    pub fn use_handler<T>(&self, user: impl FnOnce(&dyn WindowHandler) -> T) -> Option<T> {
        let returned = {
            let inner = self.inner.try_borrow().ok()?;
            user(inner.as_ref()?.as_ref())
        };

        if self.must_be_destroyed.get() {
            if let Ok(mut inner) = self.inner.try_borrow_mut() {
                *inner = None;
            }
        }

        Some(returned)
    }

    pub fn set(&self, handler: Box<dyn WindowHandler>) {
        self.inner.replace(Some(handler));
        self.must_be_destroyed.set(false);
    }

    pub fn destroy(&self) {
        match self.inner.try_borrow_mut() {
            Ok(mut inner) => *inner = None,
            Err(_) => self.must_be_destroyed.set(true),
        }
    }
}
