use crate::dpi::{PhysicalPosition, PhysicalSize, Size};
use crate::platform::win::dpi::DpiScalingStrategy;
use crate::platform::win::keyboard::KeyboardState;
use crate::platform::PlatformHandle;
use crate::utils::SizingStrategy;
use crate::window::WindowInitializer;
use crate::wrappers::win32::cursor::SystemCursor;
use crate::wrappers::win32::h_instance::HInstance;
use crate::wrappers::win32::window::HWnd;
use crate::wrappers::win32::{Dpi, DpiAwarenessGuard, ExtendedUser32, LibraryModule};
use crate::WindowSettings;
use crate::{CursorImages, CustomCursor, MouseCursor, WindowSize};
use raw_window_handle::{DisplayHandle, Win32WindowHandle};
use std::cell::{Cell, Ref, RefCell};
use std::num::NonZeroIsize;
use std::rc::Rc;
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

/// What the cursor over the window's client area shows.
pub(crate) enum CursorState {
    System(MouseCursor),
    Custom(CustomCursor),
}

/// All data associated with the window.
pub(crate) struct WindowState {
    /// The HWND belonging to this window.
    pub hwnd: HWnd,
    pub keyboard_state: RefCell<KeyboardState>,
    pub mouse_button_counter: Cell<usize>,
    pub mouse_was_outside_window: Cell<bool>,
    pub cursor_state: RefCell<CursorState>,
    /// Whether a `BV_REQUEST_FRAME` is posted and not yet serviced.
    ///
    /// Purely a de-duplicator: `request_frame` is called from `on_frame` itself, so an animating
    /// handler would post one message per frame faster than the loop drains them. It is NOT a way
    /// to tell a requested frame from an operating-system repaint -- the two travel on different
    /// messages precisely so that nothing has to guess.
    pub frame_requested: Cell<bool>,

    pub user32: LibraryModule<ExtendedUser32>,
    pub shared: Rc<WindowSharedState>,

    #[cfg(feature = "opengl")]
    pub gl_context: std::cell::OnceCell<super::gl::GlContext>,
}

impl WindowState {
    pub fn new(
        hwnd: HWnd, user32: LibraryModule<ExtendedUser32>, shared: Rc<WindowSharedState>,
    ) -> Self {
        Self {
            hwnd,
            keyboard_state: RefCell::new(KeyboardState::new()),
            mouse_button_counter: Cell::new(0),
            mouse_was_outside_window: true.into(),
            cursor_state: RefCell::new(CursorState::System(MouseCursor::Default)),
            frame_requested: Cell::new(false),
            user32,
            shared,

            #[cfg(feature = "opengl")]
            gl_context: std::cell::OnceCell::new(),
        }
    }

    /// Returns the current size of this window.
    pub fn size(&self) -> WindowSize {
        self.shared.size()
    }

    /// Returns the current scale factor of this window.
    pub fn scale_factor(&self) -> f64 {
        self.shared.scale_factor()
    }

    pub(crate) fn keyboard_state(&self) -> Ref<'_, KeyboardState> {
        self.keyboard_state.borrow()
    }

    pub fn request_close(&self) {
        unsafe {
            PostMessageW(
                self.hwnd.as_raw(),
                crate::platform::win::window::BV_WINDOW_MUST_CLOSE,
                0,
                0,
            );
        }
    }

    pub fn has_focus(&self) -> bool {
        HWnd::get_focused_window() == self.hwnd.as_raw()
    }

    pub fn focus(&self) -> Result<(), super::PlatformError> {
        self.hwnd.set_focus()?;
        Ok(())
    }

    /// Asks for one more `on_frame` as soon as the message loop can deliver it.
    ///
    /// Posted on its own message rather than implemented with `InvalidateRect`, so that `WM_PAINT`
    /// keeps exactly one meaning: the window system invalidated us. When the two shared
    /// `InvalidateRect` they arrived coalesced on a single indistinguishable `WM_PAINT`, and the
    /// tie had to be broken by guessing -- which silently dropped real damage whenever a handler
    /// asked for a frame it then decided not to paint.
    pub fn request_frame(&self) {
        // One posted frame is as good as ten, and `on_frame` itself calls this.
        if self.frame_requested.replace(true) {
            return;
        }

        // SAFETY: posting to a window handle this state owns.
        let posted = unsafe {
            PostMessageW(self.hwnd.as_raw(), crate::platform::win::window::BV_REQUEST_FRAME, 0, 0)
        };
        if posted == 0 {
            // The post failed -- a full queue, or a window on its way out. Stand the flag back
            // down so a later request is not swallowed as a duplicate of a message that never
            // existed. A dropped frame request is not actionable by the caller beyond that.
            self.frame_requested.set(false);
        }
    }

    pub fn resize(&self, size: Size) -> Result<(), super::PlatformError> {
        // `self.window_info` will be modified in response to the `WM_SIZE` event that
        // follows the `SetWindowPos()` call
        let dpi = self.shared.current_dpi.get();
        let new_size = size.to_physical(self.shared.scale_factor());

        let ctx = DpiAwarenessGuard::new(&self.user32, self.shared.dpi_scaling_strategy.get())?;

        self.hwnd.resize_and_activate(new_size, dpi, &ctx)?;
        Ok(())
    }

    /// Like [`resize`](Self::resize), but the synchronous `WM_SIZE` that `SetWindowPos` sends does not ask the
    /// host: the same guard `Window::resize` holds (`originate_host_resize`).
    pub fn resize_without_request(&self, size: Size) -> Result<(), super::PlatformError> {
        let _guard = self.shared.originate_host_resize();
        self.resize(size)
    }

    pub fn set_mouse_cursor(&self, mouse_cursor: MouseCursor) -> Result<(), super::PlatformError> {
        *self.cursor_state.borrow_mut() = CursorState::System(mouse_cursor);
        self.apply_cursor();

        Ok(())
    }

    pub fn create_custom_cursor(
        &self, images: &CursorImages,
    ) -> Result<super::CustomCursor, super::PlatformError> {
        super::CustomCursor::create(images)
    }

    pub fn set_custom_cursor(&self, cursor: &CustomCursor) -> Result<(), super::PlatformError> {
        *self.cursor_state.borrow_mut() = CursorState::Custom(cursor.clone());
        self.apply_cursor();

        Ok(())
    }

    /// Makes Windows show the cursor this state holds, the custom one in the image for the current scale.
    pub fn apply_cursor(&self) {
        match &*self.cursor_state.borrow() {
            CursorState::System(mouse_cursor) => {
                if let Ok(cursor) = SystemCursor::load(*mouse_cursor) {
                    cursor.set()
                }
            }
            CursorState::Custom(cursor) => cursor.platform().set(self.scale_factor()),
        }
    }

    #[cfg(feature = "opengl")]
    pub fn gl_context(&self) -> Option<crate::gl::GlContext> {
        Some(crate::gl::GlContext::new(Rc::clone(self.gl_context.get()?)))
    }

    pub fn window_handle(&self) -> Option<raw_window_handle::WindowHandle<'_>> {
        let Some(hwnd) = NonZeroIsize::new(self.hwnd.as_raw() as _) else { unreachable!() };
        let mut handle = Win32WindowHandle::new(hwnd);
        handle.hinstance = Some(HInstance::get_from_dll().addr());

        Some(unsafe { raw_window_handle::WindowHandle::borrow_raw(handle.into()) })
    }

    pub fn display_handle(&self) -> DisplayHandle<'_> {
        DisplayHandle::windows()
    }

    pub fn platform_handle(&self) -> PlatformHandle {
        let Some(hwnd) = NonZeroIsize::new(self.hwnd.as_raw() as _) else { unreachable!() };
        PlatformHandle { hwnd }
    }
}

pub struct WindowSharedState {
    pub parented: Cell<bool>,
    /// `Some` for a borderless top-level popup (see `Window::create_popup`), holding its screen
    /// position in physical pixels. A popup that is not owned dismisses itself as soon as it loses focus.
    pub popup_position: Cell<Option<PhysicalPosition<i32>>>,
    /// `Some` for an owned popup (see `Window::create_owned_popup`): the window that owns it. An
    /// owned popup never takes activation or focus, so it never dismisses itself on focus loss.
    pub popup_owner: Cell<Option<HWnd>>,
    /// `true` for a tooltip (see `Window::create_tooltip`): an unowned popup that never takes
    /// activation or focus and that the pointer passes through.
    pub tooltip: Cell<bool>,
    pub is_alive: Cell<bool>,
    pub current_size: Cell<PhysicalSize<u32>>,
    pub current_dpi: Cell<Option<Dpi>>, // None if Win32 HiDPI isn't supported
    pub fallback_scale_factor: Cell<Option<f64>>,
    pub resize_host_originated: Cell<bool>,
    pub destroy_host_originated: Cell<bool>,
    pub dpi_scaling_strategy: Cell<DpiScalingStrategy>,

    pub user32: LibraryModule<ExtendedUser32>,
    pub sizing_strategy: SizingStrategy,
}

impl WindowSharedState {
    pub fn new(user32: LibraryModule<ExtendedUser32>, settings: &WindowSettings) -> Rc<Self> {
        Self {
            parented: (settings.parent.is_some() || settings.wait_for_parent).into(),
            popup_position: None.into(),
            popup_owner: None.into(),
            tooltip: false.into(),
            is_alive: true.into(),
            current_dpi: None.into(),
            current_size: settings.size.to_physical(1.0).into(),
            fallback_scale_factor: settings.fallback_scale_factor.into(),
            resize_host_originated: false.into(),
            destroy_host_originated: false.into(),
            sizing_strategy: SizingStrategy::from_settings(settings),
            user32,
            dpi_scaling_strategy: DpiScalingStrategy::default().into(),
        }
        .into()
    }

    pub fn init(&self, init: &WindowInitializer) {
        let parent = init.settings.parent.as_ref().map(|p| p.inner.handle);
        let strategy = DpiScalingStrategy::get(
            Some(&self.user32),
            parent,
            #[cfg(feature = "opengl")]
            &init.settings,
        );

        if strategy.assume_96_dpi {
            self.current_dpi.set(Some(Dpi::default()));
        }

        self.dpi_scaling_strategy.set(strategy);
    }

    pub fn size(&self) -> WindowSize {
        WindowSize::from_physical(self.current_size.get(), self.scale_factor())
    }

    pub fn scale_factor(&self) -> f64 {
        if let Some(dpi) = self.current_dpi.get() {
            dpi.scale_factor()
        } else {
            self.fallback_scale_factor.get().unwrap_or(1.0)
        }
    }

    pub fn originate_host_resize(&self) -> impl Drop + use<'_> {
        self.resize_host_originated.set(true);
        Guard(&self.resize_host_originated)
    }

    pub fn originate_host_destroy(&self) -> impl Drop + use<'_> {
        self.destroy_host_originated.set(true);
        Guard(&self.destroy_host_originated)
    }
}

struct Guard<'a>(&'a Cell<bool>);
impl<'a> Drop for Guard<'a> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}
