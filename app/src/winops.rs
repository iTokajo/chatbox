//! Window visibility changes done safely. On macOS, ordering a window in or out can make
//! AppKit send focus notifications immediately; if that happens while winit is still handling
//! another event, winit panics and the app aborts. So every show/hide/focus here runs as a
//! separate main-queue task, outside event handling. Floating panels (chat heads, peek, × target,
//! undo toast) are also never made key windows, so showing them can't take focus from anything.

use std::cell::RefCell;
use std::collections::HashMap;

use slint::ComponentHandle;

/// Runs `f` on the main thread after the current event has been fully handled.
pub fn defer(f: impl FnOnce() + 'static) {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::c_void;
        extern "C" {
            static _dispatch_main_q: c_void;
            fn dispatch_async_f(queue: *const c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
        }
        extern "C" fn run(ctx: *mut c_void) {
            let f: Box<Box<dyn FnOnce()>> = unsafe { Box::from_raw(ctx as *mut Box<dyn FnOnce()>) };
            // Never let a panic cross back into AppKit (that aborts); log it instead.
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || f())).is_err() {
                eprintln!("winops: a deferred window change failed (see crash.log)");
                crate::panic_survived();
            }
        }
        let b: Box<Box<dyn FnOnce()>> = Box::new(Box::new(f));
        unsafe { dispatch_async_f(&_dispatch_main_q as *const c_void, Box::into_raw(b) as *mut c_void, run) };
    }
    #[cfg(not(target_os = "macos"))]
    {
        slint::Timer::single_shot(std::time::Duration::from_millis(0), f);
    }
}

#[derive(Default, Clone, Copy)]
struct PanelState {
    realized: bool,
    shown: bool,
}

thread_local! {
    static PANELS: RefCell<HashMap<&'static str, PanelState>> = RefCell::new(HashMap::new());
}

/// Shows or hides a floating panel without ever giving it keyboard focus. Calls that don't
/// change anything do nothing (so a refresh never re-raises or re-activates anything).
pub fn panel<C: ComponentHandle + 'static>(id: &'static str, c: &C, show: bool) {
    let prev = PANELS.with(|p| p.borrow().get(id).copied().unwrap_or_default());
    if prev.shown == show && (prev.realized || !show) {
        return;
    }
    PANELS.with(|p| p.borrow_mut().insert(id, PanelState { realized: prev.realized || show, shown: show }));
    let weak = c.as_weak();
    defer(move || {
        let Some(c) = weak.upgrade() else { return };
        // The latest wish wins (several calls may have been queued).
        let want = PANELS.with(|p| p.borrow().get(id).map_or(false, |s| s.shown));
        if want != show {
            return;
        }
        if show && !prev.realized {
            crate::heads::MAKING_PANEL.with(|m| m.set(true));
            let _ = c.show();
            crate::heads::MAKING_PANEL.with(|m| m.set(false));
            crate::heads::make_floating(c.window());
            return;
        }
        order(c.window(), show, &c);
    });
}

/// Forget a panel (it was hidden through Slint and must be shown through Slint again).
#[allow(dead_code)]
pub fn forget(id: &'static str) {
    PANELS.with(|p| p.borrow_mut().remove(id));
}

#[cfg(target_os = "macos")]
fn order<C: ComponentHandle>(win: &slint::Window, show: bool, _c: &C) {
    with_ns_window(win, |w| unsafe {
        if show {
            let _: () = objc2::msg_send![w, orderFrontRegardless];
        } else {
            let _: () = objc2::msg_send![w, orderOut: std::ptr::null::<objc2::runtime::AnyObject>()];
        }
    });
}

#[cfg(not(target_os = "macos"))]
fn order<C: ComponentHandle>(_win: &slint::Window, show: bool, c: &C) {
    let _ = if show { c.show() } else { c.hide() };
}

#[cfg(target_os = "macos")]
pub fn with_ns_window(win: &slint::Window, f: impl FnOnce(*mut objc2::runtime::AnyObject)) {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::winit_030::WinitWindowAccessor;
    let mut f = Some(f);
    win.with_winit_window(|w| {
        if let Ok(handle) = w.window_handle() {
            if let RawWindowHandle::AppKit(h) = handle.as_raw() {
                let view = h.ns_view.as_ptr() as *mut objc2::runtime::AnyObject;
                let nswin: *mut objc2::runtime::AnyObject = unsafe { objc2::msg_send![view, window] };
                if !nswin.is_null() {
                    if let Some(f) = f.take() {
                        f(nswin);
                    }
                }
            }
        }
    });
}

/// Is Chatbox the active app? (Used to tell "clicked into another app" from "clicked a head".)
pub fn app_active() -> bool {
    #[cfg(target_os = "macos")]
    unsafe {
        let app: *mut objc2::runtime::AnyObject = objc2::msg_send![objc2::class!(NSApplication), sharedApplication];
        if app.is_null() {
            return true;
        }
        let active: bool = objc2::msg_send![app, isActive];
        active
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Move a window that isn't on any attached screen (a display was unplugged, or a saved
/// frame is off the charts) back to the middle of the main screen.
#[cfg(target_os = "macos")]
pub fn keep_on_screen(win: &slint::Window) {
    with_ns_window(win, |w| unsafe {
        let screen: *mut objc2::runtime::AnyObject = objc2::msg_send![w, screen];
        if screen.is_null() {
            eprintln!("window: main window was off every screen, centering it");
            let _: () = objc2::msg_send![w, center];
        }
    });
}

#[cfg(not(target_os = "macos"))]
pub fn keep_on_screen(_win: &slint::Window) {}
