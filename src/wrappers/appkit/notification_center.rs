use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2_app_kit::{NSWindowDidBecomeKeyNotification, NSWindowDidResignKeyNotification};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSNotificationName};
use std::ptr::NonNull;

pub struct NotificationCenterObserver {
    notification_center: Weak<NSNotificationCenter>,
    handlers: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
}

impl NotificationCenterObserver {
    pub fn register_window_key_change(handler: impl Fn(&NSNotification) + 'static) -> Self {
        let notification_center = NSNotificationCenter::defaultCenter();

        let block = RcBlock::new(move |n: NonNull<NSNotification>| {
            let n = unsafe { n.as_ref() };
            handler(n);
        });

        // SAFETY: block does not need to be sendable, as a `None` queue specifies the block
        // will run on the calling thread, which for Window operations is the main thread.
        let handlers = unsafe {
            vec![
                notification_center.addObserverForName_object_queue_usingBlock(
                    Some(NSWindowDidBecomeKeyNotification),
                    None,
                    None,
                    &block,
                ),
                notification_center.addObserverForName_object_queue_usingBlock(
                    Some(NSWindowDidResignKeyNotification),
                    None,
                    None,
                    &block,
                ),
            ]
        };

        Self { notification_center: Weak::from_retained(&notification_center), handlers }
    }
}

impl NotificationCenterObserver {
    /// Observes one notification name, optionally only for posts by `object`.
    ///
    /// The observer is removed when the returned value is dropped, so the handler's code never
    /// runs after the window that registered it is closed.
    pub fn register(
        name: &NSNotificationName, object: Option<&AnyObject>,
        handler: impl Fn(&NSNotification) + 'static,
    ) -> Self {
        let notification_center = NSNotificationCenter::defaultCenter();

        let block = RcBlock::new(move |n: NonNull<NSNotification>| {
            // SAFETY: the notification center passes a valid notification for the call.
            let n = unsafe { n.as_ref() };
            handler(n);
        });

        // SAFETY: a `None` queue runs the block on the posting thread, which for window
        // notifications is the main thread, where the handler was registered.
        let observer = unsafe {
            notification_center.addObserverForName_object_queue_usingBlock(
                Some(name),
                object,
                None,
                &block,
            )
        };

        Self {
            notification_center: Weak::from_retained(&notification_center),
            handlers: vec![observer],
        }
    }
}

impl Drop for NotificationCenterObserver {
    fn drop(&mut self) {
        // If the notification center is already gone, then no need to unregister, the handler is already released
        let Some(notification_center) = self.notification_center.load() else { return };

        for h in &self.handlers {
            unsafe { notification_center.removeObserver(h.as_ref()) };
        }
    }
}
