//! The notifications macOS's programs tell each other and themselves of, for `systemPreferences`:
//! listening to one and posting one, in any of the three centers.

use objc2::rc::Retained;
use objc2::{AnyThread, DefinedClass, define_class, msg_send, sel};
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{
    NSDistributedNotificationCenter, NSNotification, NSNotificationCenter,
    NSNotificationSuspensionBehavior, NSObject, NSString,
};
use serde_json::{Map, Value};

use super::plist;

/// Where a notification is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Center {
    /// To every program of the user's.
    Distributed,
    /// Within this process.
    Local,
    /// By the system about programs, volumes and sleep.
    Workspace,
}

impl Center {
    fn center(self) -> Retained<NSNotificationCenter> {
        match self {
            Self::Distributed => {
                Retained::into_super(NSDistributedNotificationCenter::defaultCenter())
            }
            Self::Local => NSNotificationCenter::defaultCenter(),
            Self::Workspace => NSWorkspace::sharedWorkspace().notificationCenter(),
        }
    }
}

/// A notification as a listener is told of it.
pub(crate) struct Heard {
    pub name: String,
    /// What it carries, a JSON object.
    pub info: Value,
    /// The object it is about, when that is a text.
    pub object: String,
}

type Listener = Box<dyn Fn(Heard) + Send + Sync>;

define_class!(
    /// Calls its closure for each notification it is told of, on the thread that tells it.
    // SAFETY: `NSObject` has no requirements of a subclass, and this one has no `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = Listener]
    struct Observer;

    impl Observer {
        // SAFETY: a notification's method takes the `NSNotification` and answers nothing.
        #[unsafe(method(heard:))]
        fn heard(&self, notification: &NSNotification) {
            let info = notification.userInfo();
            let object = notification.object();
            (self.ivars())(Heard {
                name: notification.name().to_string(),
                info: info.map_or_else(
                    || Value::Object(Map::new()),
                    |info| plist::to_json(&info),
                ),
                object: object
                    .and_then(|object| object.downcast::<NSString>().ok())
                    .map_or_else(String::new, |text| text.to_string()),
            });
        }
    }
);

/// A listener, for as long as this is kept.
pub(crate) struct Subscription {
    observer: Retained<Observer>,
    center: Center,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // SAFETY: the observer is one this value added, and nothing else of it is touched.
        unsafe { self.center.center().removeObserver(&self.observer) };
    }
}

/// Calls `listener` for each notification called `name` in `center`; every one without a name.
pub(crate) fn subscribe(
    center: Center,
    name: Option<&str>,
    listener: impl Fn(Heard) + Send + Sync + 'static,
) -> Subscription {
    let observer = Observer::alloc().set_ivars(Box::new(listener));
    // SAFETY: `NSObject`'s `init` takes nothing and may be called on this new object.
    let observer: Retained<Observer> = unsafe { msg_send![super(observer), init] };
    let name = name.map(NSString::from_str);
    // SAFETY: `heard:` is the observer's own method and takes the notification.
    unsafe {
        if center == Center::Distributed {
            // An app in the background hears it at once, not when it comes to the front.
            NSDistributedNotificationCenter::defaultCenter()
                .addObserver_selector_name_object_suspensionBehavior(
                    &observer,
                    sel!(heard:),
                    name.as_deref(),
                    None,
                    NSNotificationSuspensionBehavior::DeliverImmediately,
                );
        } else {
            center.center().addObserver_selector_name_object(
                &observer,
                sel!(heard:),
                name.as_deref(),
                None,
            );
        }
    }
    Subscription { observer, center }
}

/// Tells `center` of `name` with `info`; `immediately` is for programs that are
/// suspended too.
pub(crate) fn post(center: Center, name: &str, info: &Map<String, Value>, immediately: bool) {
    let (name, info) = (NSString::from_str(name), plist::dictionary(info));
    let info = plist::untyped(&info);
    // SAFETY: the dictionary holds only what a property list may.
    unsafe {
        if center == Center::Distributed {
            NSDistributedNotificationCenter::defaultCenter()
                .postNotificationName_object_userInfo_deliverImmediately(
                    &name,
                    None,
                    Some(&info),
                    immediately,
                );
        } else {
            center
                .center()
                .postNotificationName_object_userInfo(&name, None, Some(&info));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn a_local_notification_is_heard_until_its_listener_goes() {
        const NAME: &str = "VerveTestNotification";
        let heard = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&heard);
        let subscription = subscribe(Center::Local, Some(NAME), move |told| {
            into.lock().expect("no panic").push((told.name, told.info));
        });
        let info = serde_json::json!({ "count": 2, "deep": { "on": true } });
        let table = info.as_object().expect("a table");
        post(Center::Local, NAME, table, false);
        post(Center::Local, "VerveOtherNotification", table, false);
        drop(subscription);
        post(Center::Local, NAME, table, false);
        assert_eq!(*heard.lock().expect("no panic"), [(NAME.to_owned(), info)]);
    }
}
