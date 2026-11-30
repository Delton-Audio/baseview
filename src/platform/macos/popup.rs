//! Popup, owned popup and tooltip windows on macOS: borderless `NSPanel`s.
//!
//! The Windows side is the behaviour spec (`create_popup`, `create_owned_popup`,
//! `create_tooltip` in `platform/win/window.rs`).

use super::view::BaseviewView;
use crate::wrappers::appkit::{new_class_name, NotificationCenterObserver, View};
use block2::RcBlock;
use objc2::rc::{Allocated, Retained, Weak};
use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
use objc2::{msg_send, sel, ClassType, MainThreadMarker};
use objc2_app_kit::{
    NSApplicationDidResignActiveNotification, NSBackingStoreType, NSEvent, NSEventMask, NSPanel,
    NSPopUpMenuWindowLevel, NSScreen, NSWindow, NSWindowCollectionBehavior,
    NSWindowDidResignKeyNotification, NSWindowOrderingMode, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use std::cell::RefCell;
use std::ptr::NonNull;
use std::sync::OnceLock;

/// Which of the three popup windows a panel is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PopupKind {
    /// Takes the keyboard, and closes itself (and its chain) when the user goes elsewhere.
    Root,
    /// Never key, never dismisses itself, closes with its owner.
    Owned,
    /// Never key, click-through, never dismisses itself.
    Tooltip,
}

/// What a popup keeps for as long as it is open. Dropping it removes every monitor and
/// observer, so none of this binary's code is called after the popup closes (a host may unload
/// the binary).
pub(crate) struct PopupState {
    pub kind: PopupKind,
    /// The window this popup is a child window of, if any.
    parent: Option<Weak<NSWindow>>,
    _monitor: Option<LocalMonitor>,
    _observers: Vec<NotificationCenterObserver>,
}

impl PopupState {
    pub fn parent_window(&self) -> Option<Retained<NSWindow>> {
        self.parent.as_ref()?.load()
    }
}

/// A local `NSEvent` monitor, removed on drop.
struct LocalMonitor {
    token: Retained<AnyObject>,
}

impl Drop for LocalMonitor {
    fn drop(&mut self) {
        // SAFETY: `token` is the object `addLocalMonitor...` returned.
        unsafe { NSEvent::removeMonitor(&self.token) };
    }
}

thread_local! {
    /// Every open popup view of this thread, so closing a window can close the popups that are
    /// its child windows. A tooltip's parent is whatever window was key, which may be a popup of
    /// ours, so the links are looked up by window rather than kept on the owner's handle.
    static OPEN_POPUPS: RefCell<Vec<Weak<View<BaseviewView>>>> = const { RefCell::new(Vec::new()) };
}

// ---------------------------------------------------------------------------------------------
// Coordinates and scale
// ---------------------------------------------------------------------------------------------

/// The scale the framework used to turn points into the "physical pixels" it passes in: the
/// `fallback_scale_factor` setting when it is usable, else the main screen's backing scale.
pub(crate) fn resolve_scale(fallback: Option<f64>, main_screen_scale: f64) -> f64 {
    match fallback {
        Some(s) if s.is_finite() && s > 0.0 => s,
        _ => main_screen_scale,
    }
}

/// Where the panel's top-left corner goes, in AppKit screen space (global points, origin at the
/// BOTTOM-left of the primary screen, y up), for a framework position in physical pixels with y
/// down from the top of the primary screen. `primary_height` is the height in points of
/// `NSScreen.screens[0]` (never `mainScreen`, which follows the key window).
pub(crate) fn top_left_in_points(
    x_px: f64, y_px: f64, scale: f64, primary_height: f64,
) -> (f64, f64) {
    (x_px / scale, primary_height - y_px / scale)
}

/// The height in points of the primary screen, `NSScreen.screens[0]`.
pub(crate) fn primary_screen_height(mtm: MainThreadMarker) -> f64 {
    NSScreen::screens(mtm).firstObject().map(|s| s.frame().size.height).unwrap_or(0.0)
}

/// The backing scale of the main screen, 1.0 when there is none.
pub(crate) fn main_screen_scale(mtm: MainThreadMarker) -> f64 {
    NSScreen::mainScreen(mtm).map(|s| s.backingScaleFactor()).unwrap_or(1.0)
}

// ---------------------------------------------------------------------------------------------
// The panel
// ---------------------------------------------------------------------------------------------

/// The per-binary `NSPanel` subclass of root popups: a borderless window cannot become key, and
/// the root must (keys reach a menu, and losing key is what dismisses it). Registered once and
/// never disposed: a window may outlive its close through autorelease.
fn root_panel_class() -> &'static AnyClass {
    static CLASS: OnceLock<&'static AnyClass> = OnceLock::new();

    CLASS.get_or_init(|| {
        let class_name = new_class_name("BaseviewRootPopupPanel_");
        let Some(mut builder) = ClassBuilder::new(&class_name, NSPanel::class()) else {
            panic!(
                "Failed to construct new class '{}' using ClassBuilder",
                class_name.to_string_lossy()
            );
        };

        extern "C-unwind" fn can_become_key(_this: &NSWindow, _sel: Sel) -> Bool {
            Bool::YES
        }

        // SAFETY: the signature matches `-[NSWindow canBecomeKeyWindow]`.
        unsafe {
            builder.add_method(
                sel!(canBecomeKeyWindow),
                can_become_key as extern "C-unwind" fn(_, _) -> _,
            );
        }

        builder.register()
    })
}

/// Makes the panel for `kind`, `content_size` points, not yet shown.
pub(crate) fn create_panel(
    kind: PopupKind, content_size: NSSize, mtm: MainThreadMarker,
) -> Retained<NSPanel> {
    let class: &AnyClass = match kind {
        PopupKind::Root => root_panel_class(),
        PopupKind::Owned | PopupKind::Tooltip => NSPanel::class(),
    };

    // The non-activating style is set here, at init, and never toggled: AppKit reads it when it
    // creates the window server window.
    let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
    let rect = NSRect::new(NSPoint::ZERO, content_size);

    // SAFETY: `class` is NSPanel or a subclass of it, and `mtm` proves the main thread.
    let allocated: Allocated<NSPanel> = unsafe { msg_send![class, alloc] };
    // SAFETY: the standard NSWindow designated initializer, with its documented argument types.
    let panel: Retained<NSPanel> = unsafe {
        msg_send![
            allocated,
            initWithContentRect: rect,
            styleMask: style,
            backing: NSBackingStoreType::Buffered,
            defer: false
        ]
    };
    let _ = mtm;

    // SAFETY: setReleasedWhenClosed(false) is always safe (worst case a leak), and the handle
    // owns the panel.
    unsafe { panel.setReleasedWhenClosed(false) };
    // The NSPanel default (YES) would hide the panel when the app deactivates, without closing it.
    panel.setHidesOnDeactivate(false);
    // The framework draws the shadow itself (CSS).
    panel.setHasShadow(false);
    panel.setExcludedFromWindowsMenu(true);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::Transient
            | NSWindowCollectionBehavior::IgnoresCycle
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    // A floating host window must never cover a popup.
    panel.setLevel(NSPopUpMenuWindowLevel);

    if kind == PopupKind::Tooltip {
        panel.setIgnoresMouseEvents(true);
    }

    panel
}

// ---------------------------------------------------------------------------------------------
// Install, show, close
// ---------------------------------------------------------------------------------------------

/// True when `target` is `root` or one of its descendants (child windows, recursively).
fn in_chain(root: &NSWindow, target: Option<&NSWindow>) -> bool {
    let Some(target) = target else { return false };
    if root == target {
        return true;
    }
    let Some(children) = root.childWindows() else { return false };
    children.iter().any(|child| in_chain(&child, Some(target)))
}

fn close_view(view: &Weak<View<BaseviewView>>) {
    let Some(view) = view.load() else { return };
    let Some(view) = view.inner_ref() else { return };
    BaseviewView::close(view, false);
}

/// Wires a freshly built popup view: child-window link, light dismiss (root only), the registry,
/// and the first show. `parent` is the owner for an owned popup and, for the other kinds, the
/// window that was key when the popup was created.
pub(crate) fn install(
    view: &Retained<View<BaseviewView>>, panel: &Retained<NSWindow>, kind: PopupKind,
    parent: Option<Retained<NSWindow>>, mtm: MainThreadMarker,
) {
    let Some(inner) = view.inner_ref() else { return };

    let parent = parent.filter(|p| p != panel);
    if let Some(parent) = &parent {
        // A root becomes a child window of the host window the user just clicked, so it moves and
        // minimises with it; an owned popup of its owner; a tooltip of the key window.
        // SAFETY: both windows are valid, and `panel` is not already a child of another window.
        unsafe { parent.addChildWindow_ordered(panel, NSWindowOrderingMode::Above) };
    }
    // Set after the child link so nothing in AppKit's parenting can lower it.
    panel.setLevel(NSPopUpMenuWindowLevel);

    let mut observers = Vec::new();
    let mut monitor = None;

    if kind == PopupKind::Root {
        let weak = Weak::from_retained(view);

        // The analogue of Windows' WM_KILLFOCUS: this panel stopped being the key window.
        let on_resign = weak.clone();
        observers.push(NotificationCenterObserver::register(
            // SAFETY: a read-only constant.
            unsafe { NSWindowDidResignKeyNotification },
            Some(panel),
            move |_| close_view(&on_resign),
        ));

        // The user clicked another application.
        let on_deactivate = weak.clone();
        observers.push(NotificationCenterObserver::register(
            // SAFETY: a read-only constant.
            unsafe { NSApplicationDidResignActiveNotification },
            None,
            move |_| close_view(&on_deactivate),
        ));

        // A click on a window of this app that is not part of the chain (the host's non-activating
        // palettes take clicks without taking key, so resign-key alone would miss them). The
        // event is returned unchanged so the click still lands.
        let on_click = weak;
        let root = Weak::from_retained(panel);
        let block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
            // SAFETY: the monitor passes a valid event for the call.
            let target = unsafe { event.as_ref() }.window(mtm);
            let inside = match root.load() {
                Some(root) => in_chain(&root, target.as_deref()),
                None => true,
            };
            if !inside {
                close_view(&on_click);
            }
            event.as_ptr()
        });
        let mask =
            NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown | NSEventMask::OtherMouseDown;
        // SAFETY: the block returns the event it was given, a valid pointer.
        let token = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &block) };
        monitor = token.map(|token| LocalMonitor { token });
    }

    inner.popup.replace(Some(PopupState {
        kind,
        parent: parent.as_ref().map(Weak::from_retained),
        _monitor: monitor,
        _observers: observers,
    }));

    OPEN_POPUPS.with(|list| {
        let mut list = list.borrow_mut();
        list.retain(|w| w.load().is_some());
        list.push(Weak::from_retained(view));
    });

    show(panel, kind);
}

/// Shows a popup the way its kind allows: only a root may take the keyboard.
pub(crate) fn show(panel: &NSWindow, kind: PopupKind) {
    match kind {
        PopupKind::Root => panel.makeKeyAndOrderFront(None),
        PopupKind::Owned | PopupKind::Tooltip => panel.orderFront(None),
    }
}

/// Closes every open popup that is a child window of `window`, each with its own children first.
/// AppKit does not close child windows with their parent.
pub(crate) fn close_children_of(window: &NSWindow) {
    // Collected first: closing a popup edits the list.
    let candidates: Vec<Retained<View<BaseviewView>>> =
        OPEN_POPUPS.with(|list| list.borrow().iter().filter_map(|w| w.load()).collect());

    for view in candidates {
        let Some(inner) = view.inner_ref() else { continue };
        let is_child = match inner.popup.try_borrow() {
            Ok(popup) => popup
                .as_ref()
                .and_then(PopupState::parent_window)
                .is_some_and(|parent| &*parent == window),
            Err(_) => false,
        };
        if is_child {
            BaseviewView::close(inner, false);
        }
    }
}

/// The last step of a popup's close, after its children are gone: leaves the registry and the
/// parent's child list, and drops the monitor and observers.
pub(crate) fn detach(view: &View<BaseviewView>, state: Option<PopupState>) {
    let me: *const View<BaseviewView> = view;
    OPEN_POPUPS.with(|list| {
        list.borrow_mut()
            .retain(|w| w.load().is_some_and(|v| !std::ptr::eq(Retained::as_ptr(&v), me)));
    });

    let Some(state) = state else { return };
    if let (Some(parent), Some(window)) = (state.parent_window(), view.window()) {
        parent.removeChildWindow(&window);
    }
    drop(state);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flip_puts_the_top_left_below_the_screen_top() {
        // A 1440x900 point primary screen at scale 2: physical (400, 300) is point (200, 150)
        // from the top-left, so AppKit's y is 900 - 150.
        assert_eq!(top_left_in_points(400.0, 300.0, 2.0, 900.0), (200.0, 750.0));
    }

    #[test]
    fn flip_at_the_origin_is_the_top_of_the_primary_screen() {
        assert_eq!(top_left_in_points(0.0, 0.0, 1.0, 1080.0), (0.0, 1080.0));
        assert_eq!(top_left_in_points(0.0, 0.0, 2.0, 900.0), (0.0, 900.0));
    }

    #[test]
    fn flip_at_the_bottom_edge_is_zero() {
        // 1920x1080 points at scale 1: the bottom edge is y = 1080 px.
        assert_eq!(top_left_in_points(100.0, 1080.0, 1.0, 1080.0), (100.0, 0.0));
        // 2560x1600 physical on a scale-2 1280x800 point screen.
        assert_eq!(top_left_in_points(2560.0, 1600.0, 2.0, 800.0), (1280.0, 0.0));
    }

    #[test]
    fn a_screen_below_the_primary_has_negative_y() {
        // A second screen stacked below a 900 pt primary one: pixel y 1900 at scale 2 is point 950,
        // which is 50 pt below the primary's bottom edge.
        assert_eq!(top_left_in_points(0.0, 1900.0, 2.0, 900.0), (0.0, -50.0));
    }

    #[test]
    fn a_screen_left_of_the_primary_has_negative_x() {
        assert_eq!(
            top_left_in_points(-1500.0, 200.0, 1.5, 1000.0),
            (-1000.0, 1000.0 - 200.0 / 1.5)
        );
    }

    #[test]
    fn fractional_scale_divides_both_axes() {
        let (x, y) = top_left_in_points(300.0, 450.0, 1.5, 720.0);
        assert_eq!((x, y), (200.0, 420.0));
    }

    #[test]
    fn scale_comes_from_the_setting_when_usable() {
        assert_eq!(resolve_scale(Some(1.5), 2.0), 1.5);
        assert_eq!(resolve_scale(None, 2.0), 2.0);
        assert_eq!(resolve_scale(Some(0.0), 2.0), 2.0);
        assert_eq!(resolve_scale(Some(-1.0), 2.0), 2.0);
        assert_eq!(resolve_scale(Some(f64::NAN), 2.0), 2.0);
        assert_eq!(resolve_scale(Some(f64::INFINITY), 1.0), 1.0);
    }
}
