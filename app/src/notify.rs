//! Desktop notifications with sound, and the unread badge.
use crate::state::Notice;

/// macOS: tell the notification library which app the notifications belong to, once, before the
/// first one. Without this it looks up an app literally named "use_default", and macOS shows a
/// "Where is use_default?" dialog. Inside an .app we use its bundle id; unbundled (a dev build)
/// we borrow Terminal's, which always exists.
pub fn init() {
    #[cfg(target_os = "macos")]
    {
        static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        ONCE.get_or_init(|| {
            let own = objc2_foundation::NSBundle::mainBundle().bundleIdentifier().map(|s| s.to_string());
            let id = own.filter(|s| !s.is_empty()).unwrap_or_else(|| "com.apple.Terminal".to_string());
            if let Err(e) = notify_rust::set_application(&id) {
                eprintln!("notifications: couldn't set application {id}: {e}");
            }
        });
    }
}

pub fn show(n: &Notice) {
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
