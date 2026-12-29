//! Desktop notifications with sound, and the unread badge.
use crate::state::Notice;

/// macOS: notifications go through UNUserNotificationCenter when Chatbox runs as an app bundle
/// (the first start asks for permission once). An unbundled dev build can't use it, so it falls
/// back to the notification library under Terminal's identity.
/// Demo mode never posts or asks for notification permission (it isn't your account).
fn demo() -> bool {
    std::env::args().any(|a| a == "--demo")
}

pub fn init() {
    if demo() {
        return;
    }
    #[cfg(target_os = "macos")]
    mac::init();
}

pub fn show(n: &Notice) {
    if demo() {
        return;
    }
    #[cfg(target_os = "macos")]
    if mac::show(n) {
        return;
    }
    init();
    let mut note = notify_rust::Notification::new();
    note.summary(&n.title).body(&truncate(&n.body, 200));
    #[cfg(target_os = "macos")]
    note.sound_name("default");
    #[cfg(all(unix, not(target_os = "macos")))]
    note.sound_name("message-new-instant").appname("Chatbox");
    #[cfg(target_os = "windows")]
    note.sound_name("Default").appname("Chatbox");
    if let Err(e) = note.show() {
        eprintln!("notification failed: {e}");
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect::<String>() + "…"
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::truncate;
    use crate::state::Notice;
    use objc2::rc::Retained;
    use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{define_class, msg_send, AllocAnyThread};
    use objc2_foundation::{NSBundle, NSError, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationPresentationOptions,
        UNNotificationRequest, UNNotificationSound, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;

    define_class!(
        // Lets banners show even while Chatbox is the active app (e.g. you're typing in a chat head).
        #[unsafe(super(NSObject))]
        #[name = "ChatboxNotificationDelegate"]
        struct Delegate;

        unsafe impl NSObjectProtocol for Delegate {}

        unsafe impl UNUserNotificationCenterDelegate for Delegate {
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                _center: &UNUserNotificationCenter,
                _notification: &UNNotification,
                completion: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                completion.call((UNNotificationPresentationOptions::Banner
                    | UNNotificationPresentationOptions::List
                    | UNNotificationPresentationOptions::Sound,));
            }
        }
    );

    struct Center(Retained<UNUserNotificationCenter>);
    // UNUserNotificationCenter is thread-safe; the delegate is kept alive here (the center holds it weakly).
    unsafe impl Send for Center {}
    unsafe impl Sync for Center {}
    struct Kept(#[allow(dead_code)] Retained<Delegate>);
    unsafe impl Send for Kept {}
    unsafe impl Sync for Kept {}

    static CENTER: OnceLock<Option<(Center, Kept)>> = OnceLock::new();
    static FALLBACK: OnceLock<()> = OnceLock::new();

    fn bundled() -> bool {
        let b = NSBundle::mainBundle();
        b.bundleIdentifier().map_or(false, |id| !id.to_string().is_empty()) && b.bundlePath().to_string().ends_with(".app")
    }

    fn center() -> Option<&'static UNUserNotificationCenter> {
        CENTER
            .get_or_init(|| {
                if !bundled() {
                    return None;
                }
                let c = UNUserNotificationCenter::currentNotificationCenter();
                let d: Retained<Delegate> = unsafe { msg_send![Delegate::alloc(), init] };
                c.setDelegate(Some(ProtocolObject::from_ref(&*d)));
                let opts = UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound | UNAuthorizationOptions::Badge;
                let done = block2::RcBlock::new(|granted: objc2::runtime::Bool, err: *mut NSError| {
                    if err.is_null() {
                        eprintln!("notifications: permission {}", if granted.as_bool() { "granted" } else { "not granted" });
                    } else {
                        let e = unsafe { &*err };
                        eprintln!("notifications: permission request failed: {} ({})", e.localizedDescription(), e.code());
                    }
                });
                c.requestAuthorizationWithOptions_completionHandler(opts, &done);
                Some((Center(c), Kept(d)))
            })
            .as_ref()
            .map(|(c, _)| &*c.0)
    }

    pub fn init() {
        if center().is_some() {
            return;
        }
        // Dev build: borrow Terminal's identity so the library doesn't ask "Where is use_default?".
        FALLBACK.get_or_init(|| {
            if let Err(e) = notify_rust::set_application("com.apple.Terminal") {
                eprintln!("notifications: couldn't set application: {e}");
            }
        });
    }

    /// True if handled (posted, or failing in a way the fallback can't fix either).
    pub fn show(n: &Notice) -> bool {
        let Some(c) = center() else { return false };
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(&n.title));
        content.setBody(&NSString::from_str(&truncate(&n.body, 200)));
        content.setSound(Some(&UNNotificationSound::defaultSound()));
        if !n.thread_id.is_empty() {
            content.setThreadIdentifier(&NSString::from_str(&n.thread_id));
        }
        let id = format!("chatbox-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
        let req = UNNotificationRequest::requestWithIdentifier_content_trigger(&NSString::from_str(&id), &content, None);
        let done = block2::RcBlock::new(|err: *mut NSError| {
            if !err.is_null() {
                let e = unsafe { &*err };
                eprintln!("notification failed: {} ({})", e.localizedDescription(), e.code());
            }
        });
        c.addNotificationRequest_withCompletionHandler(&req, Some(&done));
        true
    }
}

/// Shows the unread count on the Dock icon (macOS). Must run on the main thread.
#[cfg(target_os = "macos")]
pub fn set_badge(count: usize) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    use objc2_foundation::NSString;
    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    let label = (count > 0).then(|| NSString::from_str(&count.to_string()));
    app.dockTile().setBadgeLabel(label.as_deref());
}

#[cfg(not(target_os = "macos"))]
pub fn set_badge(_count: usize) {
    // Windows taskbar overlay and Linux launcher badges come with packaging (M5);
    // the window title carries the count meanwhile.
}
