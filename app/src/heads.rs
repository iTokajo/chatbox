//! Chat heads: round chat pictures floating above all apps, each opening a compact mini chat.
//! Every head stack / mini chat / dismiss target is its own small always-on-top window, so
//! clicks everywhere else go to other apps. All windows share the main window's state and core.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, ModelRc, SharedString, VecModel};

use crate::state::State;
use crate::{AppWindow, ChatHead, DismissWindow, HeadsWindow, MenuEntry, MiniChatWindow, PeekWindow, StagedItem, UndoWindow};

const HEAD_STEP: f32 = 70.0;
const NARROW: f32 = 76.0;
const WIDE: f32 = 340.0;
const MAX_SHOWN: usize = 4;
const MINI_W: f32 = 360.0;
const MINI_H: f32 = 500.0;

#[derive(Serialize, Deserialize, Clone)]
pub struct Prefs {
    /// 0 = off, 1 = new messages and pinned chats, 2 = pinned chats only.
    pub mode: u8,
    pub hide_in_front: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs { mode: 1, hide_in_front: true }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    heads: Vec<SavedHead>,
    /// Per display: (right side, y from the display's top, logical px).
    positions: HashMap<String, (bool, f32)>,
    prefs: Prefs,
}

#[derive(Serialize, Deserialize, Clone)]
struct SavedHead {
    tid: String,
    pinned: bool,
}

struct Head {
    tid: String,
    pinned: bool,
    last_count: usize,
    read_in_mini: bool,
}

#[derive(Default)]
struct Heads {
    list: Vec<Head>, // most recent first
    open: Option<String>,
    right: bool,
    y: f32,
    positions: HashMap<String, (bool, f32)>,
    prefs: Prefs,
    peek: Option<(String, Instant)>,
    hover: i32,
    fanned: bool,
    menu_tid: Option<String>,
    mini_menu: Option<(String, String)>,
    mini_last: Option<String>,
    mini_had_focus: bool,
    mini_focused: bool,
    reply: Option<(String, String)>,
    /// Current stack window width (set by us; the window's own size lags behind on macOS).
    width: f32,
    peek_win: Option<PeekWindow>,
    /// Head index whose peek shows because the pointer rests on it (after a short delay).
    hover_shown: i32,
    model: Option<Rc<VecModel<ChatHead>>>,
    staged: Vec<(PathBuf, Option<slint::Image>)>,
    last_drag: Option<Instant>,
    /// Heads closed recently (for Undo and "Show chat heads").
    closed: Vec<(String, bool)>,
    undo_win: Option<UndoWindow>,
    undo_until: Option<Instant>,
    folded_at: Option<Instant>,
    muted: HashMap<String, Instant>,
    dragging: bool,
    drag_pos: Option<(f32, f32)>,
    path: PathBuf,
    win: Option<HeadsWindow>,
    mini: Option<MiniChatWindow>,
    dismiss: Option<DismissWindow>,
    main: Option<slint::Weak<AppWindow>>,
    state: Option<Arc<Mutex<State>>>,
    main_focused: bool,
}

thread_local! {
    static H: RefCell<Heads> = RefCell::new(Heads { right: true, y: 0.0, hover: -1, hover_shown: -1, ..Default::default() });
    /// Set while a heads window is being created, so the window hook makes it a floating panel.
    pub static MAKING_PANEL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn prefs() -> Prefs {
    H.with(|h| h.borrow().prefs.clone())
}

pub fn set_prefs(p: Prefs, st: &State) {
    H.with(|h| h.borrow_mut().prefs = p);
    save();
    sync(st);
}

/// Loads saved heads and position. Call once at start.
pub fn init(ui: &AppWindow, state: Arc<Mutex<State>>, data_dir: PathBuf) {
    let _ = std::fs::create_dir_all(&data_dir);
    let path = data_dir.join("heads.json");
    let mut saved: Saved = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    // Never trust saved geometry blindly: drop anything off the charts (it's re-clamped on show).
    saved.positions.retain(|_, (_, y)| y.is_finite() && *y >= 0.0 && *y < 20000.0);
    H.with(|h| {
        let mut h = h.borrow_mut();
        h.path = path;
        h.prefs = saved.prefs;
        h.positions = saved.positions;
        h.list = saved.heads.into_iter().map(|s| Head { tid: s.tid, pinned: s.pinned, last_count: 0, read_in_mini: false }).collect();
        h.main = Some(ui.as_weak());
        h.state = Some(state);
    });
    // Peek bubbles hide after 5 s.
    let t = slint::Timer::default();
    t.start(slint::TimerMode::Repeated, Duration::from_millis(500), || {
        // A drag whose release got lost ends by itself.
        let stuck = H.with(|h| {
            let h = h.borrow();
            h.dragging && h.last_drag.map_or(true, |t| t.elapsed() > Duration::from_millis(3000))
        });
        if stuck {
            drag_end("");
        }
        let undo_over = H.with(|h| h.borrow().undo_until.map_or(false, |t| Instant::now() > t));
        if undo_over {
            H.with(|h| {
                let mut h = h.borrow_mut();
                h.undo_until = None;
                if let Some(u) = &h.undo_win {
                    crate::winops::panel("undo", u, false);
                }
            });
        }
        let expired = H.with(|h| h.borrow().peek.as_ref().map_or(false, |(_, at)| at.elapsed() > Duration::from_secs(5)));
        if expired {
            H.with(|h| h.borrow_mut().peek = None);
            with_state(|st| sync(st));
        }
    });
    std::mem::forget(t);
}

fn with_state(f: impl FnOnce(&State)) {
    if let Some(s) = H.with(|h| h.borrow().state.clone()) {
        if let Ok(st) = s.try_lock() {
            f(&st);
        }
    }
}

fn save() {
    let (path, saved) = H.with(|h| {
        let h = h.borrow();
        (
            h.path.clone(),
            Saved { heads: h.list.iter().map(|x| SavedHead { tid: x.tid.clone(), pinned: x.pinned }).collect(), positions: h.positions.clone(), prefs: h.prefs.clone() },
        )
    });
    if !path.as_os_str().is_empty() {
        if let Ok(j) = serde_json::to_vec_pretty(&saved) {
            let _ = std::fs::write(path, j);
        }
    }
}

pub fn main_focus_changed(focused: bool, st: &State) {
    H.with(|h| h.borrow_mut().main_focused = focused);
    sync(st);
}

/// New unread messages (the ones that would notify). Pops a head with a peek when the main
/// window isn't the active app.
pub fn on_new_messages(tids: &[String], st: &State) {
    let (mode, focused) = H.with(|h| {
        let h = h.borrow();
        (h.prefs.mode, h.main_focused)
    });
    if mode != 1 || focused || tids.is_empty() {
        return;
    }
    H.with(|h| {
        let mut h = h.borrow_mut();
        for tid in tids {
            if h.muted.get(tid).map_or(false, |until| *until > Instant::now()) {
                continue;
            }
            // The chat you're typing in: just show the message there (no reorder, no peek).
            if h.open.as_deref() == Some(tid.as_str()) {
                continue;
            }
            let pos = h.list.iter().position(|x| x.tid == *tid);
            let head = match pos {
                Some(i) => h.list.remove(i),
                None => Head { tid: tid.clone(), pinned: false, last_count: 0, read_in_mini: false },
            };
            h.list.insert(0, head);
            h.peek = Some((tid.clone(), Instant::now()));
        }
    });
    save();
    sync(st);
}

/// "Pop out as head": shows a chat as a pinned head.
pub fn pin(tid: &str, st: &State) {
    H.with(|h| {
        let mut h = h.borrow_mut();
        if let Some(x) = h.list.iter_mut().find(|x| x.tid == tid) {
            x.pinned = true;
        } else {
            h.list.insert(0, Head { tid: tid.to_string(), pinned: true, last_count: 0, read_in_mini: false });
        }
    });
    save();
    sync(st);
}

pub fn has_head(tid: &str) -> bool {
    H.with(|h| h.borrow().list.iter().any(|x| x.tid == tid))
}

thread_local! {
    /// The previous run crashed: keep heads hidden for this session (Settings → Show chat heads
    /// brings them back).
    static SAFE_MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn set_safe_mode(on: bool) {
    SAFE_MODE.with(|s| s.set(on));
}

fn visible_now() -> bool {
    if SAFE_MODE.with(|s| s.get()) {
        return false;
    }
    H.with(|h| {
        let h = h.borrow();
        h.prefs.mode != 0 && !(h.prefs.hide_in_front && h.main_focused && !h.dragging) && !h.list.is_empty()
    })
}

/// Display rectangle (logical: x, y, w, h) and name for where the heads live.
fn monitor() -> (f32, f32, f32, f32, String) {
    use slint::winit_030::WinitWindowAccessor;
    let main = H.with(|h| h.borrow().main.clone()).and_then(|w| w.upgrade());
    let mut out = (0.0, 0.0, 1440.0, 900.0, "default".to_string());
    if let Some(ui) = main {
        ui.window().with_winit_window(|w| {
            if let Some(m) = w.current_monitor().or_else(|| w.primary_monitor()) {
                let s = m.scale_factor() as f32;
                let p = m.position();
                let z = m.size();
                out = (p.x as f32 / s, p.y as f32 / s, z.width as f32 / s, z.height as f32 / s, m.name().unwrap_or_else(|| "default".into()));
            }
        });
    }
    out
}

fn chat_head(st: &State, tid: &str, count: usize) -> Option<ChatHead> {
    let t = st.threads.get(tid)?;
    let chat = crate::chat_item(st, t);
    let last = st.messages(tid).iter().rev().find(|m| !m.from_me);
    let (peek_name, peek_text) = match last {
        Some(m) if count > 0 => {
            let who = st.contact_name(&m.sender);
            let name = if t.group { format!("{} · {}", who, st.title(t)) } else { who };
            (name, crate::media::truncate_chars(m.text.lines().next().unwrap_or(""), 60))
        }
        _ => (String::new(), String::new()),
    };
    Some(ChatHead { chat, count: count as i32, active: false, peek_name: peek_name.into(), peek_text: peek_text.into() })
}

/// Rebuilds the heads (and the open mini chat) from the state. Cheap; called on every refresh.
pub fn sync(st: &State) {
    // Auto-close: a head without a pin whose chat was read elsewhere.
    let mut changed = false;
    H.with(|h| {
        let mut h = h.borrow_mut();
        let open = h.open.clone();
        let before = h.list.len();
        h.list.retain_mut(|x| {
            if !st.threads.contains_key(&x.tid) && !st.threads.is_empty() {
                return false;
            }
            let n = st.unread_msgs(&x.tid);
            let read_elsewhere = x.last_count > 0 && n == 0 && !x.read_in_mini && open.as_deref() != Some(&x.tid);
            x.last_count = n;
            if n > 0 {
                x.read_in_mini = false;
            }
            x.pinned || !read_elsewhere
        });
        changed = h.list.len() != before;
    });
    if changed {
        save();
    }
    if !visible_now() {
        let (w, p) = H.with(|h| {
            let h = h.borrow();
            (h.win.as_ref().map(|w| w.clone_strong()), h.peek_win.as_ref().map(|p| p.clone_strong()))
        });
        if let Some(w) = w {
            crate::winops::panel("heads", &w, false);
        }
        if let Some(p) = p {
            crate::winops::panel("peek", &p, false);
        }
        if H.with(|h| h.borrow().open.is_some()) && H.with(|h| h.borrow().main_focused) {
            if std::env::var_os("COURIER_HEADS_DEBUG").is_some() {
                eprintln!("heads: mini folded because the main window is in front");
            }
            fold();
        }
        ensure_way_back();
        return;
    }
    let (items, more, open, peek_idx, hover, fanned, right) = H.with(|h| {
        let h = h.borrow();
        let limit = if h.fanned { usize::MAX } else { MAX_SHOWN };
        let items: Vec<ChatHead> = h
            .list
            .iter()
            .take(limit)
            .filter_map(|x| {
                let mut c = chat_head(st, &x.tid, st.unread_msgs(&x.tid))?;
                c.active = h.open.as_deref() == Some(x.tid.as_str());
                Some(c)
            })
            .collect();
        let more = h.list.len().saturating_sub(items.len());
        let peek_idx = h.peek.as_ref().and_then(|(t, _)| h.list.iter().take(limit).position(|x| x.tid == *t)).map_or(-1, |i| i as i32);
        (items, more, h.open.clone(), peek_idx, h.hover, h.fanned, h.right)
    });
    let _ = fanned;
    ensure_window();
    let _ = hover;
    let n = items.len();
    let menu_open = H.with(|h| h.borrow().menu_tid.is_some());
    // Only the menu widens the stack; hovering never resizes it (that made the pointer leave and
    // re-enter, restarting animations).
    let wide = menu_open;
    let width = if wide { WIDE } else { NARROW };
    let mut height = 20.0 + n as f32 * HEAD_STEP + if more > 0 { 54.0 } else { 0.0 };
    if menu_open {
        height = height.max(240.0);
    }
    H.with(|h| {
        let h = h.borrow();
        if let (Some(w), Some(model)) = (&h.win, &h.model) {
            update_model(model, items);
            w.set_more(more as i32);
            w.set_right_side(right);
            w.set_peek_index(peek_idx);
            w.set_menu_open(menu_open);
            w.window().set_size(LogicalSize::new(width, height));
        }
    });
    H.with(|h| h.borrow_mut().width = width);
    place_heads(width, height);
    if let Some(w) = H.with(|h| h.borrow().win.as_ref().map(|w| w.clone_strong())) {
        crate::winops::panel("heads", &w, true);
    }
    update_peek();
    if let Some(tid) = open {
        update_mini(st, &tid);
    }
    ensure_way_back();
}

thread_local! {
    /// The main window was hidden by closing it while chat heads were around.
    static MAIN_HIDDEN: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

/// Close the main window while heads are around: hide it (it stays alive, so a head or the
/// Dock shows the same window again). With no heads to come back through, it isn't hidden.
pub fn hide_main_window() -> bool {
    if !any_heads() {
        return false;
    }
    MAIN_HIDDEN.with(|m| m.set(true));
    let main = H.with(|h| h.borrow().main.clone());
    crate::winops::defer(move || {
        use slint::winit_030::WinitWindowAccessor;
        if let Some(ui) = main.and_then(|w| w.upgrade()) {
            ui.window().with_winit_window(|w| w.set_visible(false));
        }
    });
    true
}

/// Is the main window hidden (closed while heads were around)?
pub fn main_hidden() -> bool {
    MAIN_HIDDEN.with(|m| m.get())
}

/// Never leave the app with no window at all: when the last head goes away (read elsewhere,
/// dismissed, heads turned off) while the main window is hidden, show the main window again.
fn ensure_way_back() {
    if main_hidden() && !any_heads() {
        eprintln!("window: no heads left while the main window was hidden, showing it");
        show_main_window();
    }
}

/// The app was activated (open -a, Spotlight, ⌘-Tab): if neither the main window nor any head
/// is on screen, show the main window.
pub fn show_if_nothing_visible() {
    let main = H.with(|h| h.borrow().main.clone());
    let main_shown = main.and_then(|w| w.upgrade()).map_or(false, |ui| {
        use slint::winit_030::WinitWindowAccessor;
        ui.window().with_winit_window(|w| w.is_visible().unwrap_or(true) && !w.is_minimized().unwrap_or(false)).unwrap_or(true)
    });
    if !main_shown && !visible_now() {
        eprintln!("window: app activated with nothing on screen, showing the main window");
        show_main_window();
    }
}

/// Shows the main window and brings it forward: un-hides, un-minimizes, and moves it back
/// onto a screen if it isn't on any. Used by the heads, the Dock, Window ▸ Chatbox and reopen.
pub fn show_main_window() {
    MAIN_HIDDEN.with(|m| m.set(false));
    let main = H.with(|h| h.borrow().main.clone());
    crate::winops::defer(move || {
        use slint::winit_030::WinitWindowAccessor;
        if let Some(ui) = main.and_then(|w| w.upgrade()) {
            ui.window().with_winit_window(|w| {
                w.set_visible(true);
                w.set_minimized(false);
                w.focus_window();
            });
            crate::winops::keep_on_screen(ui.window());
        }
    });
}

/// Where the stack goes: docked at the saved edge and height of this display.
fn place_heads(width: f32, height: f32) {
    if H.with(|h| h.borrow().dragging) {
        return;
    }
    let (mx, my, mw, mh, name) = monitor();
    let (right, y) = H.with(|h| {
        let h = h.borrow();
        h.positions.get(&name).copied().unwrap_or((h.right, if h.y > 0.0 { h.y } else { mh / 4.0 }))
    });
    let y = y.clamp(20.0, (mh - height - 20.0).max(20.0));
    let x = if right { mx + mw - width - 4.0 } else { mx + 4.0 };
    H.with(|h| {
        let mut h = h.borrow_mut();
        h.right = right;
        h.y = y;
        if let Some(w) = &h.win {
            w.window().set_position(LogicalPosition::new(x, my + y));
        }
    });
}

fn heads_origin() -> (f32, f32, f32) {
    // (x of the head column's left edge, y of the window top, window width)
    H.with(|h| {
        let h = h.borrow();
        let Some(w) = &h.win else { return (0.0, 0.0, NARROW) };
        let s = w.window().scale_factor();
        let p = w.window().position().to_logical(s);
        let width = h.width.max(NARROW);
        let hx = if h.right { width - NARROW + 8.0 } else { 8.0 };
        (p.x + hx, p.y, width)
    })
}

fn ensure_window() {
    if H.with(|h| h.borrow().win.is_some()) {
        return;
    }
    MAKING_PANEL.with(|m| m.set(true));
    let Ok(w) = HeadsWindow::new() else {
        MAKING_PANEL.with(|m| m.set(false));
        return;
    };
    let model = Rc::new(VecModel::<ChatHead>::default());
    w.set_heads(ModelRc::from(model.clone()));
    H.with(|h| h.borrow_mut().model = Some(model));
    w.on_head_clicked(|tid| head_clicked(tid.as_str()));
    w.on_head_context(|tid| {
        H.with(|h| h.borrow_mut().menu_tid = Some(tid.to_string()));
        let pinned = H.with(|h| h.borrow().list.iter().find(|x| x.tid == tid.as_str()).map_or(false, |x| x.pinned));
        let idx = H.with(|h| h.borrow().list.iter().position(|x| x.tid == tid.as_str()).unwrap_or(0));
        let e = |id: &str, label: &str, icon: &str| MenuEntry { id: id.into(), label: label.into(), icon: icon.into() };
        let items = vec![
            e("open", "Open in Chatbox", "external"),
            e("read", "Mark as read", "chat"),
            e("mute", "Mute for 1 hour", "muted"),
            if pinned { e("unpin", "Let it close when read", "head") } else { e("pin", "Keep on screen", "head") },
            e("close", "Close this head", "close"),
            e("close-all", "Close all heads", "close"),
        ];
        H.with(|h| {
            if let Some(w) = &h.borrow().win {
                w.set_menu_items(ModelRc::new(VecModel::from(items)));
                w.set_menu_head(idx.min(MAX_SHOWN) as i32);
            }
        });
        with_state(|st| sync(st));
    });
    w.on_menu_close(|| {
        H.with(|h| h.borrow_mut().menu_tid = None);
        with_state(|st| sync(st));
    });
    w.on_menu_pick(|id| {
        let tid = H.with(|h| h.borrow_mut().menu_tid.take());
        if let Some(tid) = tid {
            head_menu(&id, &tid);
        }
        with_state(|st| sync(st));
    });
    w.on_more_clicked(|| {
        H.with(|h| {
            let mut h = h.borrow_mut();
            h.fanned = !h.fanned;
        });
        with_state(|st| sync(st));
    });
    w.on_hover_changed(|i| {
        H.with(|h| h.borrow_mut().hover = i);
        // Show after ~120 ms of resting on a head, hide ~300 ms after leaving.
        let delay = if i >= 0 { 120 } else { 300 };
        slint::Timer::single_shot(Duration::from_millis(delay), move || {
            let settle = H.with(|h| {
                let mut h = h.borrow_mut();
                if h.hover == i && h.hover_shown != i {
                    h.hover_shown = i;
                    true
                } else {
                    false
                }
            });
            if settle {
                update_peek();
            }
        });
    });
    w.on_drag_by(|dx, dy| drag_by(dx, dy));
    w.on_drag_end(|tid| drag_end(tid.as_str()));
    H.with(|h| h.borrow_mut().win = Some(w));
    MAKING_PANEL.with(|m| m.set(false));
}

/// macOS: show on every Space and over full-screen apps.
pub fn make_floating(win: &slint::Window) {
    #[cfg(target_os = "macos")]
    {
        use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use slint::winit_030::WinitWindowAccessor;
        win.with_winit_window(|w| {
            if let Ok(handle) = w.window_handle() {
                if let RawWindowHandle::AppKit(h) = handle.as_raw() {
                    unsafe {
                        let view = h.ns_view.as_ptr() as *mut objc2::runtime::AnyObject;
                        let nswin: *mut objc2::runtime::AnyObject = objc2::msg_send![view, window];
                        if !nswin.is_null() {
                            // canJoinAllSpaces (1) | fullScreenAuxiliary (256)
                            let _: () = objc2::msg_send![nswin, setCollectionBehavior: 1u64 | 256u64];
                            let _: () = objc2::msg_send![nswin, setHidesOnDeactivate: false];
                            let _: () = objc2::msg_send![nswin, setHasShadow: false];
                        }
                    }
                }
            }
        });
    }
    let _ = win;
}

fn head_clicked(tid: &str) {
    let (open, recently_folded) = H.with(|h| {
        let h = h.borrow();
        (h.open.clone(), h.folded_at.map_or(false, |t| t.elapsed() < Duration::from_millis(350)))
    });
    if open.as_deref() == Some(tid) {
        fold();
    } else if !(recently_folded && open.is_none() && H.with(|h| h.borrow().list.first().map_or(false, |x| x.tid == tid) && false)) {
        open_mini(tid);
    }
    with_state(|st| sync(st));
}

fn head_menu(id: &str, tid: &str) {
    match id {
        "open" => open_in_courier(tid),
        "read" => mark_read(tid),
        "mute" => {
            H.with(|h| {
                let mut h = h.borrow_mut();
                h.muted.insert(tid.to_string(), Instant::now() + Duration::from_secs(3600));
                h.list.retain(|x| x.tid != tid || x.pinned);
            });
            save();
        }
        "pin" | "unpin" => {
            H.with(|h| {
                if let Some(x) = h.borrow_mut().list.iter_mut().find(|x| x.tid == tid) {
                    x.pinned = id == "pin";
                }
            });
            save();
        }
        "close" => close_head(tid),
        "close-all" => close_all(),
        _ => {}
    }
}

fn close_head(tid: &str) {
    if H.with(|h| h.borrow().open.as_deref() == Some(tid)) {
        fold();
    }
    H.with(|h| {
        let mut h = h.borrow_mut();
        if let Some(x) = h.list.iter().find(|x| x.tid == tid) {
            let e = (x.tid.clone(), x.pinned);
            h.closed.retain(|c| c.0 != tid);
            h.closed.push(e);
        }
        h.list.retain(|x| x.tid != tid);
    });
    save();
    with_state(|st| sync(st));
}

fn close_all() {
    fold();
    H.with(|h| {
        let mut h = h.borrow_mut();
        let gone: Vec<(String, bool)> = h.list.iter().map(|x| (x.tid.clone(), x.pinned)).collect();
        for g in gone {
            h.closed.retain(|c| c.0 != g.0);
            h.closed.push(g);
        }
        h.list.clear();
        h.fanned = false;
    });
    save();
    H.with(|h| {
        if let Some(w) = &h.borrow().win {
            let _ = w.hide();
        }
    });
}

fn mark_read(tid: &str) {
    if let Some(s) = H.with(|h| h.borrow().state.clone()) {
        s.lock().unwrap().mark_chat_read(tid);
    }
    H.with(|h| {
        if let Some(x) = h.borrow_mut().list.iter_mut().find(|x| x.tid == tid) {
            x.read_in_mini = true;
            x.last_count = 0;
        }
    });
    refresh_main();
}

fn refresh_main() {
    let (main, state) = H.with(|h| {
        let h = h.borrow();
        (h.main.clone(), h.state.clone())
    });
    if let (Some(ui), Some(state)) = (main.and_then(|w| w.upgrade()), state) {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(1), move || {
            if let Some(ui) = weak.upgrade() {
                crate::refresh(&ui, &state.lock().unwrap(), false);
            }
        });
    }
}

/// Opens the chat in the main window and brings it forward.
pub fn open_in_courier(tid: &str) {
    fold();
    let (main, state) = H.with(|h| {
        let h = h.borrow();
        (h.main.clone(), h.state.clone())
    });
    if let (Some(ui), Some(state)) = (main.and_then(|w| w.upgrade()), state) {
        {
            let mut st = state.lock().unwrap();
            st.select(tid);
            crate::refresh(&ui, &st, true);
        }
        // Show the same window again (never re-create it).
        show_main_window();
    }
}

// ── Drag, snap, dismiss ──

fn drag_by(dx: f32, dy: f32) {
    let first = H.with(|h| !h.borrow().dragging);
    if first {
        let (_, wy, _) = heads_origin();
        let pos = H.with(|h| {
            let h = h.borrow();
            h.win.as_ref().map(|w| {
                let s = w.window().scale_factor();
                let p = w.window().position().to_logical(s);
                (p.x, p.y)
            })
        });
        let _ = wy;
        // Narrow the stack (no peek) before it follows the pointer.
        H.with(|h| {
            let mut h = h.borrow_mut();
            h.peek = None;
            h.hover = -1;
        });
        with_state(|st| sync(st));
        let pos = H.with(|h| {
            let h = h.borrow();
            h.win.as_ref().map(|w| {
                let s = w.window().scale_factor();
                let p = w.window().position().to_logical(s);
                (p.x, p.y)
            })
        }).or(pos);
        H.with(|h| {
            let mut h = h.borrow_mut();
            h.dragging = true;
            h.drag_pos = pos;
        });
        fold();
        show_dismiss(true);
    }
    H.with(|h| h.borrow_mut().last_drag = Some(Instant::now()));
    let pos = H.with(|h| {
        let mut h = h.borrow_mut();
        if let Some(p) = h.drag_pos.as_mut() {
            p.0 += dx;
            p.1 += dy;
        }
        h.drag_pos
    });
    if let Some((x, y)) = pos {
        H.with(|h| {
            if let Some(w) = &h.borrow().win {
                w.window().set_position(LogicalPosition::new(x, y));
            }
        });
        let hot = over_dismiss(x, y);
        H.with(|h| {
            if let Some(d) = &h.borrow().dismiss {
                d.set_hot(hot);
            }
        });
    }
}

fn dismiss_rect() -> (f32, f32) {
    let (mx, my, mw, mh, _) = monitor();
    (mx + mw / 2.0 - 42.0, my + mh - 130.0)
}

fn over_dismiss(x: f32, y: f32) -> bool {
    let (dx, dy) = dismiss_rect();
    let right = H.with(|h| h.borrow().right);
    let width = H.with(|h| h.borrow().width.max(NARROW));
    let hx = if right { x + width - NARROW + 8.0 + 30.0 } else { x + 8.0 + 30.0 };
    let hy = y + 10.0 + 30.0;
    let (cx, cy) = (dx + 42.0, dy + 42.0);
    // Strict: the head's centre within the circle (32 px) plus ~24 px.
    ((hx - cx).powi(2) + (hy - cy).powi(2)).sqrt() < 56.0
}

fn show_dismiss(on: bool) {
    if on {
        if H.with(|h| h.borrow().dismiss.is_none()) {
            MAKING_PANEL.with(|m| m.set(true));
            if let Ok(d) = DismissWindow::new() {
                H.with(|h| h.borrow_mut().dismiss = Some(d));
            }
        }
        let (x, y) = dismiss_rect();
        H.with(|h| {
            if let Some(d) = &h.borrow().dismiss {
                d.set_hot(false);
                d.window().set_position(LogicalPosition::new(x, y));
                crate::winops::panel("dismiss", d, true);
            }
        });
        MAKING_PANEL.with(|m| m.set(false));
    } else {
        H.with(|h| {
            if let Some(d) = &h.borrow().dismiss {
                crate::winops::panel("dismiss", d, false);
            }
        });
    }
}

fn drag_end(tid: &str) {
    let pos = H.with(|h| h.borrow().drag_pos);
    show_dismiss(false);
    H.with(|h| {
        let mut h = h.borrow_mut();
        h.dragging = false;
        h.drag_pos = None;
    });
    let Some((x, y)) = pos else { return };
    if std::env::var_os("COURIER_HEADS_DEBUG").is_some() {
        let width = H.with(|h| h.borrow().width.max(NARROW));
        eprintln!("heads: drop at {x:.0},{y:.0} width {width:.0} dismiss {:?} over {}", dismiss_rect(), over_dismiss(x, y));
    }
    if over_dismiss(x, y) {
        // The whole stack was dragged: close all heads, with Undo for a few seconds.
        let _ = tid;
        close_all_with_undo();
        return;
    }
    // Snap to the nearest left/right edge, keep the height.
    let (mx, my, mw, mh, name) = monitor();
    let width = H.with(|h| h.borrow().width.max(NARROW));
    let right = H.with(|h| h.borrow().right);
    // Never keep an off-screen height.
    let y = y.clamp(my + 20.0, my + (mh - 120.0).max(40.0));
    let head_cx = if right { x + width - NARROW + 38.0 } else { x + 38.0 };
    let to_right = head_cx > mx + mw / 2.0;
    H.with(|h| {
        let mut h = h.borrow_mut();
        h.right = to_right;
        h.y = y - my;
        let v = (to_right, y - my);
        h.positions.insert(name, v);
    });
    save();
    with_state(|st| sync(st));
}

// ── Mini chat ──

fn ensure_mini() {
    if H.with(|h| h.borrow().mini.is_some()) {
        return;
    }
    MAKING_PANEL.with(|m| m.set(true));
    let Ok(m) = MiniChatWindow::new() else {
        MAKING_PANEL.with(|m| m.set(false));
        return;
    };
    m.on_fold(|| {
        fold();
        with_state(|st| sync(st));
    });
    m.on_open_in_courier(|| {
        if let Some(tid) = H.with(|h| h.borrow().open.clone()) {
            open_in_courier(&tid);
        }
    });
    {
        let weak = m.as_weak();
        m.on_send(move |text| {
            let Some(tid) = H.with(|h| h.borrow().open.clone()) else { return };
            let text = text.trim().to_string();
            let files: Vec<PathBuf> = H.with(|h| std::mem::take(&mut h.borrow_mut().staged)).into_iter().map(|(p, _)| p).collect();
            if text.is_empty() && files.is_empty() {
                return;
            }
            update_mini_staged();
            if let Some(m) = weak.upgrade() {
                m.set_draft(SharedString::new());
            }
            let num: i64 = tid.parse().unwrap_or(0);
            let reply = H.with(|h| h.borrow_mut().reply.take());
            if let Some(m) = weak.upgrade() {
                m.set_replying(false);
            }
            std::thread::spawn(move || {
                if files.is_empty() {
                    let _ = match reply {
                        Some((rid, rsender)) => crate::core::send_text_reply(num, &text, &rid, &rsender),
                        None => crate::core::send_text(num, &text),
                    };
                } else {
                    // The text goes along as the first file's caption, as in the main window.
                    for (i, f) in files.iter().enumerate() {
                        let _ = crate::core::send_file(num, &f.to_string_lossy(), if i == 0 { &text } else { "" });
                    }
                }
            });
        });
    }
    m.on_react(|msg_id, sender, emoji| {
        let Some(tid) = H.with(|h| h.borrow().open.clone()) else { return };
        let Some(state) = H.with(|h| h.borrow().state.clone()) else { return };
        let mine = {
            let st = state.lock().unwrap();
            st.reactions.get(msg_id.as_str()).and_then(|m| m.get(&st.self_id)).cloned()
        };
        let emoji = if mine.as_deref() == Some(emoji.as_str()) { String::new() } else { emoji.to_string() };
        let (msg_id, sender) = (msg_id.to_string(), sender.to_string());
        let num: i64 = tid.parse().unwrap_or(0);
        std::thread::spawn(move || {
            let _ = crate::core::send_reaction(num, &msg_id, &sender, &crate::media::emoji_wire(&emoji));
        });
    });
    // Reply right here: a quote strip above the composer (× cancels).
    {
        let weak = m.as_weak();
        m.on_reply_to(move |msg_id, sender| {
            let Some(state) = H.with(|h| h.borrow().state.clone()) else { return };
            let Some(tid) = H.with(|h| h.borrow().open.clone()) else { return };
            let (who, text) = {
                let st = state.lock().unwrap();
                let who = st.contact_name(&sender);
                let text = st.snippet_of(&tid, &msg_id).unwrap_or_default();
                (who, text)
            };
            H.with(|h| h.borrow_mut().reply = Some((msg_id.to_string(), sender.to_string())));
            if let Some(m) = weak.upgrade() {
                m.set_reply_name(format!("Replying to {who}").into());
                m.set_reply_text(crate::media::truncate_chars(&text, 80).into());
                m.set_replying(true);
                m.invoke_focus_input();
            }
        });
    }
    {
        let weak = m.as_weak();
        m.on_cancel_reply(move || {
            H.with(|h| h.borrow_mut().reply = None);
            if let Some(m) = weak.upgrade() {
                m.set_replying(false);
            }
        });
    }
    m.on_media_activated(|kind, key, url| {
        if kind == "link" {
            crate::media::open_link(&url);
            return;
        }
        if let Some(tid) = H.with(|h| h.borrow().open.clone()) {
            open_in_courier(&tid);
            if let Some(ui) = H.with(|h| h.borrow().main.clone()).and_then(|w| w.upgrade()) {
                ui.invoke_media_activated(kind, key, url);
            }
        }
    });
    m.on_emoji(|| {});
    m.set_emojis(ModelRc::new(VecModel::from(MINI_EMOJI.iter().map(|e| SharedString::from(*e)).collect::<Vec<_>>())));
    m.on_attach(|| {
        if let Some(files) = rfd::FileDialog::new().set_title("Attach files").pick_files() {
            stage_mini(files);
        }
    });
    m.on_remove_staged(|i| {
        H.with(|h| {
            let mut h = h.borrow_mut();
            if (i as usize) < h.staged.len() {
                h.staged.remove(i as usize);
            }
        });
        update_mini_staged();
    });
    m.on_open_menu(|msg_id, key, x, y| {
        let Some(tid) = H.with(|h| h.borrow().open.clone()) else { return };
        let Some(state) = H.with(|h| h.borrow().state.clone()) else { return };
        let items = crate::bubble_menu_items(&state, &tid, &msg_id, &key);
        if items.is_empty() {
            return;
        }
        H.with(|h| {
            let mut h = h.borrow_mut();
            h.mini_menu = Some((msg_id.to_string(), key.to_string()));
            if let Some(m) = &h.mini {
                m.set_menu_items(ModelRc::new(VecModel::from(items)));
                m.set_menu_x(x);
                m.set_menu_y(y);
                m.set_menu_open(true);
            }
        });
    });
    m.on_menu_close(|| {
        H.with(|h| {
            if let Some(m) = &h.borrow().mini {
                m.set_menu_open(false);
            }
        });
    });
    m.on_menu_pick(|id| {
        let (tid, ctx, main, state) = H.with(|h| {
            let mut h = h.borrow_mut();
            if let Some(m) = &h.mini {
                m.set_menu_open(false);
            }
            (h.open.clone(), h.mini_menu.take(), h.main.clone(), h.state.clone())
        });
        if let (Some(tid), Some((msg_id, key)), Some(ui), Some(state)) = (tid, ctx, main.and_then(|w| w.upgrade()), state) {
            if id == "forward" {
                open_in_courier(&tid);
            }
            crate::message_action_in(&ui, &state, &tid, &id, &msg_id, &key);
        }
    });
    // Clicking outside the mini chat folds it back.
    {
        use slint::winit_030::{winit::event::WindowEvent, EventResult, WinitWindowAccessor};
        let mods = std::cell::Cell::new(slint::winit_030::winit::keyboard::ModifiersState::empty());
        m.window().on_winit_window_event(move |_, ev| {
            if let WindowEvent::ModifiersChanged(md) = ev {
                mods.set(md.state());
            }
            if let WindowEvent::DroppedFile(path) = ev {
                stage_mini(vec![path.clone()]);
                return EventResult::PreventDefault;
            }
            if let WindowEvent::KeyboardInput { event, .. } = ev {
                use slint::winit_030::winit::{event::ElementState, keyboard::Key};
                let m = mods.get();
                if event.state == ElementState::Pressed && (m.super_key() || m.control_key()) && matches!(&event.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("v")) {
                    let paths = crate::clipboard_paths();
                    if !paths.is_empty() {
                        stage_mini(paths);
                        return EventResult::PreventDefault;
                    }
                }
            }
            if let WindowEvent::Focused(true) = ev {
                H.with(|h| h.borrow_mut().mini_had_focus = true);
            }
            if let WindowEvent::Focused(f) = ev {
                H.with(|h| h.borrow_mut().mini_focused = *f);
            }
            if let WindowEvent::Focused(false) = ev {
                // Fold only after a real click elsewhere: into another app, or into Chatbox's main
                // window. Never because a head, a peek or a new message appeared.
                let open = H.with(|h| {
                    let mut h = h.borrow_mut();
                    let fold = h.open.is_some() && h.mini_had_focus;
                    h.mini_had_focus = false;
                    fold
                });
                if open {
                    slint::Timer::single_shot(Duration::from_millis(150), || {
                        let (refocused, main) = H.with(|h| {
                            let h = h.borrow();
                            (h.mini_focused, h.main_focused)
                        });
                        let active = crate::winops::app_active();
                        if refocused || !(main || !active) {
                            return;
                        }
                        if std::env::var_os("COURIER_HEADS_DEBUG").is_some() {
                            eprintln!("heads: mini folded after losing focus (main focused {main}, app active {active})");
                        }
                        fold();
                        H.with(|h| h.borrow_mut().folded_at = Some(Instant::now()));
                        with_state(|st| sync(st));
                    });
                }
            }
            EventResult::Propagate
        });
    }
    H.with(|h| h.borrow_mut().mini = Some(m));
    MAKING_PANEL.with(|m| m.set(false));
}

fn open_mini(tid: &str) {
    let recently = H.with(|h| h.borrow().folded_at.map_or(false, |t| t.elapsed() < Duration::from_millis(300)));
    let last_open = H.with(|h| h.borrow().open.clone());
    if recently && last_open.is_none() && H.with(|h| h.borrow().mini_last.as_deref() == Some(tid)) {
        // The click that folded it (outside click on its own head) shouldn't reopen it.
        return;
    }
    ensure_mini();
    H.with(|h| {
        let mut h = h.borrow_mut();
        h.open = Some(tid.to_string());
        h.mini_last = Some(tid.to_string());
        h.fanned = false;
        h.peek = None;
        if let Some(x) = h.list.iter_mut().find(|x| x.tid == tid) {
            x.read_in_mini = true;
        }
    });
    let idx = H.with(|h| h.borrow().list.iter().position(|x| x.tid == tid).unwrap_or(0));
    let (hx, wy, _) = heads_origin();
    let (mx, my, mw, mh, _) = monitor();
    let right = H.with(|h| h.borrow().right);
    let x = if right { hx - MINI_W - 12.0 } else { hx + 72.0 };
    let y = (wy + idx as f32 * HEAD_STEP).clamp(my + 10.0, my + mh - MINI_H - 10.0);
    let x = x.clamp(mx + 4.0, mx + mw - MINI_W - 4.0);
    with_state(|st| update_mini(st, tid));
    H.with(|h| {
        if let Some(m) = &h.borrow().mini {
            m.window().set_position(LogicalPosition::new(x, y));
            // Shown (and given the keyboard: you clicked a head) after the click is handled.
            let weak = m.as_weak();
            crate::winops::defer(move || {
                let Some(m) = weak.upgrade() else { return };
                if H.with(|h| h.borrow().open.is_none()) {
                    return;
                }
                MAKING_PANEL.with(|p| p.set(true));
                let _ = m.show();
                MAKING_PANEL.with(|p| p.set(false));
                make_floating(m.window());
                use slint::winit_030::WinitWindowAccessor;
                m.window().with_winit_window(|w| w.focus_window());
                m.invoke_focus_input();
            });
            let weak = m.as_weak();
            slint::Timer::single_shot(Duration::from_millis(40), move || {
                if let Some(m) = weak.upgrade() {
                    m.invoke_scroll_to_bottom();
                }
            });
        }
    });
    // Reading it here counts as reading the chat.
    let tid = tid.to_string();
    slint::Timer::single_shot(Duration::from_millis(1), move || mark_read(&tid));
}

fn update_mini(st: &State, tid: &str) {
    let Some(t) = st.threads.get(tid) else { return };
    let all = st.messages(tid);
    let start = all.len().saturating_sub(80);
    let rows = crate::build_rows(st, t, &all[start..], 1.0);
    let chat = crate::chat_item(st, t);
    let unread = st.unread_msgs(tid);
    H.with(|h| {
        if let Some(m) = &h.borrow().mini {
            let n_before = slint::Model::row_count(&m.get_messages());
            let n_after = rows.len();
            m.set_chat(chat);
            m.set_messages(ModelRc::new(VecModel::from(rows)));
            if n_after != n_before {
                let weak = m.as_weak();
                slint::Timer::single_shot(Duration::from_millis(30), move || {
                    if let Some(m) = weak.upgrade() {
                        m.invoke_scroll_to_bottom();
                    }
                });
            }
        }
    });
    if unread > 0 {
        let tid = tid.to_string();
        slint::Timer::single_shot(Duration::from_millis(1), move || mark_read(&tid));
    }
}

pub fn fold() {
    H.with(|h| {
        let mut h = h.borrow_mut();
        h.open = None;
        h.mini_had_focus = false;
        h.reply = None;
        if let Some(m) = &h.mini {
            m.set_replying(false);
        }
        if let Some(m) = &h.mini {
            m.set_menu_open(false);
            // Hidden after the current event is handled (never inside it).
            let weak = m.as_weak();
            crate::winops::defer(move || {
                if H.with(|h| h.borrow().open.is_some()) {
                    return; // reopened meanwhile
                }
                if let Some(m) = weak.upgrade() {
                    let _ = m.hide();
                }
            });
        }
    });
}

#[allow(dead_code)]
pub fn is_supported() -> bool {
    // Wayland can't place windows or keep them on top; heads stay off there.
    std::env::var_os("WAYLAND_DISPLAY").is_none() || cfg!(not(target_os = "linux"))
}

pub fn _keep(_: Rc<()>) {}

/// Test helpers (driven by COURIER_TEST_HEADS_DO in demo runs).
pub fn test_step(step: &str) {
    match step {
        "open" => {
            if let Some(t) = H.with(|h| h.borrow().list.first().map(|x| x.tid.clone())) {
                open_mini(&t);
            }
        }
        "hover-jitter" => {
            // Pointer wobbling on/off head 1 every 40 ms for 1.2 s, then resting on it, then leaving.
            let w = H.with(|h| h.borrow().win.as_ref().map(|w| w.clone_strong()));
            if let Some(w) = w {
                for k in 0..30u64 {
                    let w = w.clone_strong();
                    slint::Timer::single_shot(Duration::from_millis(40 * k), move || w.invoke_hover_changed(if k % 2 == 0 { 1 } else { -1 }));
                }
                let w2 = w.clone_strong();
                slint::Timer::single_shot(Duration::from_millis(1300), move || w2.invoke_hover_changed(1));
                slint::Timer::single_shot(Duration::from_millis(2600), move || w.invoke_hover_changed(-1));
            }
            return;
        }
        "hide-main" => {
            if let Some(ui) = H.with(|h| h.borrow().main.clone()).and_then(|w| w.upgrade()) {
                ui.invoke_close_window();
            }
            return;
        }
        "clear-heads" => {
            // Every head goes away at once (like chats read on the phone auto-closing them).
            H.with(|h| h.borrow_mut().list.clear());
        }
        "stress" => {
            // Rapid open/fold/peek/hide/focus cycles from timers (inside the event loop).
            for k in 0..60u64 {
                slint::Timer::single_shot(Duration::from_millis(120 * k), move || {
                    let first = H.with(|h| h.borrow().list.first().map(|x| x.tid.clone()));
                    match k % 6 {
                        0 => { if let Some(t) = first { open_mini(&t); } }
                        1 => { H.with(|h| h.borrow_mut().peek = first.map(|t| (t, Instant::now()))); with_state(|st| sync(st)); }
                        2 => { fold(); with_state(|st| sync(st)); }
                        3 => { if let Some(s) = H.with(|h| h.borrow().state.clone()) { if let Ok(st) = s.try_lock() { main_focus_changed(true, &st); } } }
                        4 => { if let Some(s) = H.with(|h| h.borrow().state.clone()) { if let Ok(st) = s.try_lock() { main_focus_changed(false, &st); } } }
                        _ => { H.with(|h| h.borrow_mut().hover_shown = 0); update_peek(); }
                    }
                });
            }
            return;
        }
        "draft" => {
            if let Some(m) = H.with(|h| h.borrow().mini.as_ref().map(|m| m.clone_strong())) {
                m.set_draft("half-typed reply".into());
            }
            return;
        }
        "main-focus" => {
            // As if the main window was clicked while a mini chat is open.
            if let Some(s) = H.with(|h| h.borrow().state.clone()) {
                if let Ok(st) = s.try_lock() {
                    main_focus_changed(true, &st);
                }
            }
            return;
        }
        "open-courier" => {
            if let Some(t) = H.with(|h| h.borrow().list.first().map(|x| x.tid.clone())) {
                open_in_courier(&t);
            }
            return;
        }
        "reply" => {
            let w = H.with(|h| h.borrow().mini.as_ref().map(|m| m.clone_strong()));
            if let (Some(m), Some(state), Some(t)) = (w, H.with(|h| h.borrow().state.clone()), H.with(|h| h.borrow().open.clone())) {
                let last = state.lock().unwrap().messages(&t).iter().rev().find(|x| !x.from_me).map(|x| (x.id.clone(), x.sender.clone()));
                if let Some((id, sender)) = last {
                    m.invoke_reply_to(id.into(), sender.into());
                }
            }
            return;
        }
        "menu" => {
            let t = H.with(|h| h.borrow().list.first().map(|x| x.tid.clone())).unwrap_or_default();
            let w = H.with(|h| h.borrow().win.as_ref().map(|w| w.clone_strong()));
            if let Some(w) = w {
                w.invoke_head_context(t.into());
            }
            return;
        }
        "fan" => {
            H.with(|h| h.borrow_mut().fanned = true);
        }
        "drag-left" => {
            for _ in 0..12 {
                drag_by(-120.0, 15.0);
            }
        }
        "drag-dismiss" => {
            drag_by(0.0, 0.0);
            let (dx, dy) = dismiss_rect();
            let right = H.with(|h| h.borrow().right);
            let width = H.with(|h| h.borrow().width.max(NARROW));
            let off = if right { width - NARROW + 38.0 } else { 38.0 };
            H.with(|h| h.borrow_mut().drag_pos = Some((dx + 42.0 - off, dy + 42.0 - 40.0)));
            drag_by(0.0, 0.0);
        }
        "drop" => {
            let t = H.with(|h| h.borrow().list.first().map(|x| x.tid.clone())).unwrap_or_default();
            drag_end(&t);
        }
        "pin-first" => {
            if let Some(t) = H.with(|h| h.borrow().list.first().map(|x| x.tid.clone())) {
                H.with(|h| {
                    if let Some(x) = h.borrow_mut().list.iter_mut().find(|x| x.tid == t) {
                        x.pinned = true;
                    }
                });
                save();
            }
        }
        _ => {}
    }
    with_state(|st| sync(st));
}

pub fn close_head_pub(tid: &str) {
    close_head(tid);
}

/// Updates the heads model in place, so heads that stay keep their elements (and don't replay
/// the pop-in bounce); only new or moved-to-top heads bounce.
fn update_model(model: &Rc<VecModel<ChatHead>>, items: Vec<ChatHead>) {
    use slint::Model;
    let debug = std::env::var_os("COURIER_HEADS_DEBUG").is_some();
    let (mut ins, mut rem) = (0, 0);
    // Drop heads that are gone.
    let keep: Vec<SharedString> = items.iter().map(|x| x.chat.id.clone()).collect();
    let mut i = 0;
    while i < model.row_count() {
        if model.row_data(i).map_or(false, |r| keep.contains(&r.chat.id)) {
            i += 1;
        } else {
            model.remove(i);
            rem += 1;
        }
    }
    for (pos, item) in items.into_iter().enumerate() {
        let cur = model.row_data(pos).map(|r| r.chat.id.clone());
        if cur.as_ref() == Some(&item.chat.id) {
            model.set_row_data(pos, item);
            continue;
        }
        // Moved (e.g. a new message bumped it to the top) or new: (re)insert here.
        if let Some(old) = (0..model.row_count()).find(|&k| model.row_data(k).map_or(false, |r| r.chat.id == item.chat.id)) {
            model.remove(old);
        }
        model.insert(pos, item);
        ins += 1;
    }
    while model.row_count() > keep.len() {
        model.remove(model.row_count() - 1);
    }
    if debug && (ins > 0 || rem > 0) {
        eprintln!("heads: model {ins} inserted (bounce), {rem} removed");
    }
}

/// Shows the peek beside the hovered head, or beside a head with a new message (5 s).
fn update_peek() {
    let (idx, right) = H.with(|h| {
        let h = h.borrow();
        let new_msg = h.peek.as_ref().and_then(|(t, _)| h.list.iter().position(|x| x.tid == *t)).map_or(-1, |i| i as i32);
        let idx = if h.hover_shown >= 0 { h.hover_shown } else { new_msg };
        let idx = if h.menu_tid.is_some() || h.open.is_some() && h.hover_shown < 0 || h.dragging { -1 } else { idx };
        (idx, h.right)
    });
    let item = if idx >= 0 { H.with(|h| h.borrow().model.as_ref().and_then(|m| slint::Model::row_data(m.as_ref(), idx as usize))) } else { None };
    let debug = std::env::var_os("COURIER_HEADS_DEBUG").is_some();
    let Some(item) = item.filter(|it| !it.peek_text.is_empty() || !it.peek_name.is_empty()) else {
        H.with(|h| {
            if let Some(p) = &h.borrow().peek_win {
                if debug && p.window().is_visible() {
                    eprintln!("heads: peek hidden");
                }
                crate::winops::panel("peek", p, false);
            }
        });
        return;
    };
    if debug && !H.with(|h| h.borrow().peek_win.as_ref().map_or(false, |p| p.window().is_visible())) {
        eprintln!("heads: peek shown for head {idx}");
    }
    if H.with(|h| h.borrow().peek_win.is_none()) {
        MAKING_PANEL.with(|m| m.set(true));
        if let Ok(p) = PeekWindow::new() {
            H.with(|h| h.borrow_mut().peek_win = Some(p));
        }
        MAKING_PANEL.with(|m| m.set(false));
    }
    let (hx, wy, _) = heads_origin();
    let x = if right { hx - 252.0 - 8.0 } else { hx + 68.0 };
    let y = wy + 10.0 + idx as f32 * HEAD_STEP + 2.0;
    H.with(|h| {
        if let Some(p) = &h.borrow().peek_win {
            p.set_name(item.peek_name.clone());
            p.set_text(item.peek_text.clone());
            p.set_right_side(right);
            p.window().set_position(LogicalPosition::new(x, y));
            crate::winops::panel("peek", p, true);
        }
    });
}

pub fn is_pinned(tid: &str) -> bool {
    H.with(|h| h.borrow().list.iter().any(|x| x.tid == tid && x.pinned))
}

pub fn unpin(tid: &str, st: &State) {
    H.with(|h| {
        if let Some(x) = h.borrow_mut().list.iter_mut().find(|x| x.tid == tid) {
            x.pinned = false;
        }
    });
    save();
    sync(st);
}

// ── Mini chat attachments (paste, drop, attach button) ──

fn stage_mini(paths: Vec<PathBuf>) {
    for path in paths {
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if !meta.is_file() || meta.len() > 100 * 1024 * 1024 {
            continue;
        }
        let is_image = matches!(path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(), Some("jpg" | "jpeg" | "png" | "gif" | "webp"));
        let img = if is_image {
            image::open(&path).ok().map(|i| {
                let rgba = i.thumbnail(160, 160).to_rgba8();
                slint::Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height()))
            })
        } else {
            None
        };
        H.with(|h| h.borrow_mut().staged.push((path, img)));
    }
    update_mini_staged();
}

fn update_mini_staged() {
    let items: Vec<StagedItem> = H.with(|h| {
        h.borrow()
            .staged
            .iter()
            .map(|(p, img)| StagedItem {
                name: p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default().into(),
                has_img: img.is_some(),
                img: img.clone().unwrap_or_default(),
                status: SharedString::new(),
            })
            .collect()
    });
    H.with(|h| {
        if let Some(m) = &h.borrow().mini {
            m.set_staged(ModelRc::new(VecModel::from(items)));
        }
    });
}

const MINI_EMOJI: [&str; 40] = [
    "😀", "😂", "🤣", "😊", "😍", "😘", "😎", "🤔", "😅", "😭", "😡", "😮", "😴", "🙄", "🥲", "😇", "🤯", "🥳", "😬", "🤗",
    "👍", "👎", "👏", "🙏", "💪", "👌", "✌️", "🤞", "👀", "🔥", "❤️", "💔", "💯", "🎉", "✨", "😆", "😢", "😠", "🤷", "🤦",
];

fn close_all_with_undo() {
    let snapshot: Vec<(String, bool)> = H.with(|h| h.borrow().list.iter().map(|x| (x.tid.clone(), x.pinned)).collect());
    close_all();
    if H.with(|h| h.borrow().undo_win.is_none()) {
        MAKING_PANEL.with(|m| m.set(true));
        if let Ok(u) = UndoWindow::new() {
            u.on_undo(|| {
                let snap = H.with(|h| h.borrow().closed.clone());
                undo_restore(snap);
            });
            H.with(|h| h.borrow_mut().undo_win = Some(u));
        }
        MAKING_PANEL.with(|m| m.set(false));
    }
    let n = snapshot.len();
    H.with(|h| {
        let mut h = h.borrow_mut();
        h.closed = snapshot;
        h.undo_until = Some(Instant::now() + Duration::from_secs(6));
    });
    let (mx, my, mw, mh, _) = monitor();
    H.with(|h| {
        if let Some(u) = &h.borrow().undo_win {
            u.set_text(if n == 1 { "Chat head closed".into() } else { format!("{n} chat heads closed").into() });
            u.window().set_position(LogicalPosition::new(mx + mw / 2.0 - 150.0, my + mh - 110.0));
            crate::winops::panel("undo", u, true);
        }
    });
}

fn undo_restore(items: Vec<(String, bool)>) {
    H.with(|h| {
        let mut h = h.borrow_mut();
        for (tid, pinned) in items {
            if !h.list.iter().any(|x| x.tid == tid) {
                h.list.push(Head { tid, pinned, last_count: 0, read_in_mini: false });
            }
        }
        h.undo_until = None;
        if let Some(u) = &h.undo_win {
            crate::winops::panel("undo", u, false);
        }
    });
    save();
    with_state(|st| sync(st));
}

/// Settings: show closed heads again (pinned or with unread), or reset the stack's position.
pub fn recover(reset_position: bool, st: &State) {
    set_safe_mode(false);
    if reset_position {
        H.with(|h| {
            let mut h = h.borrow_mut();
            h.positions.clear();
            h.right = true;
            h.y = 0.0;
            h.dragging = false;
            h.drag_pos = None;
        });
        show_dismiss(false);
    } else {
        let back: Vec<(String, bool)> = H.with(|h| h.borrow().closed.clone()).into_iter().filter(|(t, p)| *p || st.unread_msgs(t) > 0).collect();
        undo_restore(back);
    }
    save();
    sync(st);
}

pub fn any_heads() -> bool {
    H.with(|h| !h.borrow().list.is_empty()) && prefs().mode != 0
}

/// Tests: is the mini chat open, and its draft text.
pub fn test_mini_state() -> (Option<String>, String) {
    let open = H.with(|h| h.borrow().open.clone());
    let draft = H.with(|h| h.borrow().mini.as_ref().map(|m| m.get_draft().to_string())).unwrap_or_default();
    (open, draft)
}
