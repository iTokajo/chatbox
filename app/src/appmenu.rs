//! macOS ways back to the main window: clicking the Dock icon (reopen), the Dock menu's
//! "Show Chatbox", Window ▸ Chatbox (⌘0), and activating the app while nothing is on screen.
//!
//! winit's app delegate doesn't answer reopen, so a hidden main window used to stay hidden
//! for good. The missing delegate methods are added to winit's delegate class at start.

#[cfg(target_os = "macos")]
mod imp {
    use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};
    use objc2::{class, msg_send, sel};
    use objc2_foundation::NSString;

    #[cfg(target_arch = "aarch64")]
    const BOOL_ENC: &str = "B";
    #[cfg(not(target_arch = "aarch64"))]
    const BOOL_ENC: &str = "c";

    extern "C-unwind" fn reopen(_this: *mut AnyObject, _cmd: Sel, _app: *mut AnyObject, _visible: Bool) -> Bool {
        eprintln!("window: Dock icon clicked, showing the main window");
        crate::heads::show_main_window();
        Bool::NO // handled: AppKit has nothing left to do
    }

    extern "C-unwind" fn show_main(_this: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) {
        crate::heads::show_main_window();
    }

    extern "C-unwind" fn dock_menu(_this: *mut AnyObject, _cmd: Sel, _app: *mut AnyObject) -> *mut AnyObject {
        DOCK_MENU.with(|m| m.get())
    }

    thread_local! {
        static MENU_TIMER: slint::Timer = slint::Timer::default();
        static DOCK_MENU: std::cell::Cell<*mut AnyObject> = const { std::cell::Cell::new(std::ptr::null_mut()) };
    }

    unsafe fn add(cls: *const AnyClass, sel: Sel, f: objc2::runtime::Imp, types: &str) {
        let types = std::ffi::CString::new(types).unwrap();
        objc2::ffi::class_addMethod(cls as *mut AnyClass, sel, f, types.as_ptr());
    }

    unsafe fn item(title: &str, action: Sel, key: &str, target: *mut AnyObject) -> *mut AnyObject {
        let it: *mut AnyObject = msg_send![class!(NSMenuItem), alloc];
        let it: *mut AnyObject = msg_send![it, initWithTitle: &*NSString::from_str(title), action: action, keyEquivalent: &*NSString::from_str(key)];
        if !target.is_null() {
            let _: () = msg_send![it, setTarget: target];
        }
        it
    }

    unsafe fn menu(title: &str) -> *mut AnyObject {
        let m: *mut AnyObject = msg_send![class!(NSMenu), alloc];
        msg_send![m, initWithTitle: &*NSString::from_str(title)]
    }

    pub fn install() {
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let delegate: *mut AnyObject = msg_send![app, delegate];
            if delegate.is_null() {
                eprintln!("window: no app delegate, Dock reopen not wired");
                return;
            }
            let cls = objc2::ffi::object_getClass(delegate);
            add(
                cls,
                sel!(applicationShouldHandleReopen:hasVisibleWindows:),
                std::mem::transmute::<extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, Bool) -> Bool, objc2::runtime::Imp>(reopen),
                &format!("{BOOL_ENC}@:@{BOOL_ENC}"),
            );
            add(
                cls,
                sel!(chatboxShowMain:),
                std::mem::transmute::<extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject), objc2::runtime::Imp>(show_main),
                "v@:@",
            );
            add(
                cls,
                sel!(applicationDockMenu:),
                std::mem::transmute::<extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> *mut AnyObject, objc2::runtime::Imp>(dock_menu),
                "@@:@",
            );
            // AppKit caches which delegate methods exist when the delegate is set: set it again.
            let _: () = msg_send![app, setDelegate: delegate];

            // Dock menu: Show Chatbox.
            let dock = menu("");
            let _: () = msg_send![dock, addItem: item("Show Chatbox", sel!(chatboxShowMain:), "", delegate)];
            DOCK_MENU.with(|m| m.set(dock));

            ensure_window_menu();
        }
        // Activating the app (open -a, Spotlight, ⌘-Tab) while nothing of it is on screen.
        {
            use objc2_foundation::{NSNotification, NSNotificationCenter};
            let block = block2::RcBlock::new(|_n: std::ptr::NonNull<NSNotification>| {
                ensure_window_menu();
                crate::heads::show_if_nothing_visible();
            });
            let center = NSNotificationCenter::defaultCenter();
            let name = NSString::from_str("NSApplicationDidBecomeActiveNotification");
            let token = unsafe { center.addObserverForName_object_queue_usingBlock(Some(&name), None, None, &block) };
            std::mem::forget(token);
        }
        // Slint swaps in a fresh menu bar when its windows (heads, mini chat) are made, so keep
        // checking (one pointer lookup a second).
        MENU_TIMER.with(|t| t.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(1), ensure_window_menu));
        eprintln!("window: Dock reopen and Dock menu wired");
    }

    /// Window menu (Minimize ⌘M, Chatbox ⌘0), added again whenever the menu bar lacks it.
    pub fn ensure_window_menu() {
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let delegate: *mut AnyObject = msg_send![app, delegate];
            let main_menu: *mut AnyObject = msg_send![app, mainMenu];
            if main_menu.is_null() || delegate.is_null() {
                return;
            }
            let existing: *mut AnyObject = msg_send![main_menu, itemWithTitle: &*NSString::from_str("Window")];
            if !existing.is_null() {
                return;
            }
            let win = menu("Window");
            let _: () = msg_send![win, addItem: item("Minimize", sel!(performMiniaturize:), "m", std::ptr::null_mut())];
            let sep: *mut AnyObject = msg_send![class!(NSMenuItem), separatorItem];
            let _: () = msg_send![win, addItem: sep];
            let _: () = msg_send![win, addItem: item("Chatbox", sel!(chatboxShowMain:), "0", delegate)];
            let top = item("Window", sel!(submenuAction:), "", std::ptr::null_mut());
            let _: () = msg_send![top, setSubmenu: win];
            let _: () = msg_send![main_menu, addItem: top];
            if std::env::var_os("COURIER_MENU_DEBUG").is_some() {
                eprintln!("window: Window menu added");
            }
        }
    }
}

/// Wire the ways back to the main window. Call once the event loop is running.
#[cfg(target_os = "macos")]
pub fn install() {
    imp::install();
}

#[cfg(not(target_os = "macos"))]
pub fn install() {}
