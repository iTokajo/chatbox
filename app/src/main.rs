//! Courier Native: a Messenger client with a native Slint UI and no webview.
mod appmenu;
mod avatar;
mod vidprep;
mod heads;
mod winops;
mod cache;
mod core;
mod media;
mod notify;
mod player;
mod state;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use state::State;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

slint::include_modules!();

/// Where Chatbox keeps its data: ~/.chatbox (macOS), $XDG_DATA_HOME/chatbox or
/// ~/.local/share/chatbox (Linux), %APPDATA%\Chatbox (Windows). An existing ~/.courier-native
/// (the app's earlier name) is moved there once, so login, encrypted-chat keys and cache carry over.
fn data_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| ".".into());
    let dir = if cfg!(target_os = "windows") {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home.clone()).join("Chatbox")
    } else if cfg!(target_os = "macos") {
        home.join(".chatbox")
    } else {
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share")).join("chatbox")
    };
    let old = home.join(".courier-native");
    if !dir.exists() && old.is_dir() && !old.is_symlink() {
        if let Some(parent) = dir.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::rename(&old, &dir).is_ok() {
            eprintln!("data: moved the old data folder to the new Chatbox location");
            // Leave a link at the old place, in case an older build runs again.
            #[cfg(unix)]
            let _ = std::os::unix::fs::symlink(&dir, &old);
        }
    }
    dir
}

/// CHATBOX_* settings; the older COURIER_* names keep working.
fn env_compat() {
    let vars: Vec<(String, String)> = std::env::vars().filter(|(k, _)| k.starts_with("CHATBOX_")).collect();
    for (k, v) in vars {
        let old = format!("COURIER_{}", &k["CHATBOX_".len()..]);
        if std::env::var_os(&old).is_none() {
            std::env::set_var(old, v);
        }
    }
}

static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Written by the panic hook; its presence at startup means the last run crashed.
static CRASH_MARKER: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// A panic that was caught and survived isn't a crash: forget the marker the hook wrote.
pub fn panic_survived() {
    if let Some(p) = CRASH_MARKER.get() {
        let _ = std::fs::remove_file(p);
    }
}

fn main() -> Result<(), slint::PlatformError> {
    START.get_or_init(std::time::Instant::now);
    env_compat();
    // Check tool: `chatbox --prep-video IN OUT_DIR` makes IN phone-safe as a send would, keeps
    // the result in OUT_DIR, and prints what it did (nothing is sent).
    {
        let a: Vec<String> = std::env::args().collect();
        if a.len() == 4 && a[1] == "--prep-video" {
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let mut last = -1i32;
            match vidprep::prepare(std::path::Path::new(&a[2]), &mut |f| {
                let p = (f * 10.0) as i32;
                if p != last {
                    last = p;
                    eprintln!("progress {:.0}%", f * 100.0);
                }
            }, &cancel) {
                Ok(v) => {
                    let dir = std::path::Path::new(&a[3]);
                    let _ = std::fs::create_dir_all(dir);
                    let out = dir.join(v.path.file_name().unwrap());
                    let _ = std::fs::copy(&v.path, &out);
                    if let Some(t) = &v.thumb {
                        let _ = std::fs::copy(t, dir.join("thumb.jpg"));
                    }
                    println!("{} {} {}x{} {:.2}s thumb={}", v.how, out.display(), v.width, v.height, v.seconds, v.thumb.is_some());
                    v.cleanup();
                    std::process::exit(0);
                }
                Err(e) => {
                    println!("error: {e}");
                    std::process::exit(1);
                }
            }
        }
    }
    notify::init();
    let mut use_cache = true;
    let mut play_file: Option<String> = None;
    let mut test_scroll = false;
    let mut cookies = data_dir().join("cookies.json");
    let mut data = data_dir();
    let mut e2ee = true;
    let mut demo = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--cookies" => cookies = args.next().map(PathBuf::from).unwrap_or(cookies),
            "--data-dir" => data = args.next().map(PathBuf::from).unwrap_or(data),
            "--e2ee" => e2ee = true,
            "--no-e2ee" => e2ee = false, // skip encrypted chats (no linked device)
            "--demo" => demo = true, // sample data, no network: for UI work and screenshots
            "--no-cache" => use_cache = false, // don't read or write the cache (cache.db in the data folder)
            "--play" => play_file = args.next(), // open a local video in the player (testing)
            "--test-scroll" => test_scroll = true, // scroll up a bit after start (layout testing)
            _ => {
                eprintln!("usage: chatbox [--cookies <file>] [--data-dir <dir>] [--no-e2ee] [--no-cache] [--demo]");
                std::process::exit(2);
            }
        }
    }

    // Title bar integrated into the UI: transparent with content underneath on macOS (traffic
    // lights stay), frameless with our own window buttons elsewhere.
    let _ = slint::BackendSelector::new()
        .with_winit_window_attributes_hook(|a| {
            if heads::MAKING_PANEL.with(|m| m.get()) {
                // Chat heads / mini chat / dismiss target: borderless, see-through, floating,
                // not focused when shown, no taskbar entry.
                use slint::winit_030::winit::window::WindowLevel;
                let a = a.with_decorations(false).with_transparent(true).with_window_level(WindowLevel::AlwaysOnTop).with_active(false).with_resizable(false);
                #[cfg(target_os = "windows")]
                let a = {
                    use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
                    a.with_skip_taskbar(true)
                };
                #[cfg(all(unix, not(target_os = "macos")))]
                let a = {
                    use slint::winit_030::winit::platform::x11::{WindowAttributesExtX11, WindowType};
                    a.with_x11_window_type(vec![WindowType::Utility])
                };
                return a;
            }
            #[cfg(target_os = "macos")]
            {
                use slint::winit_030::winit::platform::macos::WindowAttributesExtMacOS;
                a.with_titlebar_transparent(true).with_fullsize_content_view(true).with_title_hidden(true)
            }
            #[cfg(not(target_os = "macos"))]
            {
                a.with_decorations(false)
            }
        })
        .select();
    let ui = AppWindow::new()?;
    ui.set_is_mac(cfg!(target_os = "macos"));
    let state = Arc::new(Mutex::new(State::new()));
    track_focus(&ui, state.clone());

    let cfg = serde_json::json!({ "cookies_file": cookies, "data_dir": data, "e2ee": e2ee });
    heads::init(&ui, state.clone(), if demo { std::env::temp_dir().join("courier-demo") } else { data.clone() });
    // Crash safety: panics are written to crash.log (message and source line, no message
    // content), and if the previous run didn't end normally, start with chat heads hidden.
    let run_dir = if demo { std::env::temp_dir().join("courier-demo") } else { data.clone() };
    {
        let log = run_dir.join("crash.log");
        let marker = run_dir.join("crashed");
        let _ = CRASH_MARKER.set(marker.clone());
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let msg = info.payload().downcast_ref::<&str>().map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_default();
            let at = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
            let line = format!("{} panic in {}: {} at {}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                std::thread::current().name().unwrap_or("?"), msg, at);
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
                let _ = f.write_all(line.as_bytes());
            }
            let _ = std::fs::write(&marker, b"");
            default_hook(info);
        }));
    }
    // Only a recorded crash counts. (A "still running" marker can't work: quitting from the
    // menu, the Dock, logout or restart ends the process without returning from ui.run().)
    let _ = std::fs::remove_file(run_dir.join("running"));
    let crashed_before = std::fs::remove_file(run_dir.join("crashed")).is_ok();
    if crashed_before {
        heads::set_safe_mode(true);
        let mut st = state.lock().unwrap();
        st.status = "Chatbox crashed last time, so chat heads are hidden for now (Settings → Show chat heads).".into();
        eprintln!("startup: previous run crashed; chat heads hidden this session");
    }
    // Pinned chats ("Pin chat"): local, survive restarts and --no-cache.
    {
        let dir = if demo { std::env::temp_dir().join("courier-demo") } else { data.clone() };
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("pins.json");
        PINS_PATH.with(|p| *p.borrow_mut() = path.clone());
        if let Some(list) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok()) {
            state.lock().unwrap().pinned = list;
        }
    }
    if !demo {
        avatar::init(data.join("avatars"));
    }
    if demo {
        let mut st = state.lock().unwrap();
        st.load_demo();
        refresh(&ui, &st, true);
    } else {
        let cache_path = data.join("cache.db");
        let writer = if use_cache {
            let mut st = state.lock().unwrap();
            match cache::load(&cache_path, &mut st) {
                Ok(n) if n > 0 => {
                    avatar::migrate(&st, &data.join("media"));
                    st.status = "Connecting…".into();
                    refresh(&ui, &st, false);
                    eprintln!("cache: {n} chats loaded in {} ms", START.get().unwrap().elapsed().as_millis());
                }
                Ok(_) => {}
                Err(e) => eprintln!("cache: not loaded: {e}"),
            }
            Some(cache::start_writer(cache_path))
        } else {
            None
        };
        if let Err(e) = core::start(&cfg.to_string()) {
            ui.set_status(format!("Could not start: {e}").into());
        } else {
            ui.set_status("Connecting…".into());
            spawn_event_pump(ui.as_weak(), state.clone(), writer.clone());
        }
        *CACHE_WRITER.lock().unwrap() = writer;
    }

    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_chat_selected(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = state.lock().unwrap();
            st.select(id.as_str());
            refresh(&ui, &st, true);
        });
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_send(move |text| {
            let text = text.trim().to_string();
            let Some(ui) = weak.upgrade() else { return };
            let Some(tid) = state.lock().unwrap().current_thread_num() else { return };
            // Check read positions shortly after sending (~5 s and ~30 s).
            READS.with(|r| {
                let now = std::time::Instant::now();
                r.borrow_mut().extra.extend([now + Duration::from_secs(5), now + Duration::from_secs(30)]);
            });
            if send_staged(&ui, tid, &text) {
                ui.set_draft(SharedString::new());
                return;
            }
            if text.is_empty() {
                return;
            }
            ui.set_draft(SharedString::new());
            let reply = REPLY.with(|r| r.borrow_mut().take());
            ui.set_replying(false);
            let (weak, state) = (weak.clone(), state.clone());
            std::thread::spawn(move || {
                let result = match &reply {
                    Some((id, sender)) => core::send_text_reply(tid, &text, id, sender),
                    None => core::send_text(tid, &text),
                };
                if let Err(e) = result {
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        // Keep it in the state too, so the next refresh doesn't hide it.
                        let mut st = state.lock().unwrap();
                        st.status = format!("Not sent: {e}");
                        ui.set_draft(text.into());
                        refresh(&ui, &st, false);
                    });
                }
            });
        });
    }
    {
        let state = state.clone();
        ui.on_load_older(move || state.lock().unwrap().request_older());
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_restore_pin(move |pin| {
            let pin = pin.to_string();
            if pin.len() != 6 || !pin.bytes().all(|b| b.is_ascii_digit()) {
                return;
            }
            {
                let mut st = state.lock().unwrap();
                st.history_state = "restoring".into();
                if let Some(ui) = weak.upgrade() {
                    refresh(&ui, &st, false);
                }
            }
            core::restore_history(pin);
        });
    }

    {
        let (weak, state) = (ui.as_weak(), state.clone());
        let refresher: std::rc::Rc<dyn Fn()> = std::rc::Rc::new(move || {
            if let Some(ui) = weak.upgrade() {
                if let Ok(st) = state.try_lock() {
                    refresh(&ui, &st, false);
                }
            }
        });
        media::set_refresher(refresher);
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_media_activated(move |kind, key, url| {
            let Some(ui) = weak.upgrade() else { return };
            match kind.as_str() {
                "image" if !key.is_empty() => show_viewer(&ui, &state.lock().unwrap(), &key),
                "link" => media::open_link(&url),
                "vlink" => show_vlink(&ui, &url),
                "vid" if !key.is_empty() => play_video_attachment(&ui, &key),
                "tile" if !key.is_empty() => {
                    let kind = media::item(&key).map(|i| i.kind).unwrap_or_default();
                    match kind.as_str() {
                        "audio" => toggle_voice(&key),
                        "video" | "gif" => show_video(&ui, &key),
                        _ => media::open_external(&key),
                    }
                }
                _ => {}
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_viewer_step(move |d| {
            if let Some(ui) = weak.upgrade() {
                step_viewer(&ui, d);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_viewer_save(move || {
            if let Err(e) = media::save_as(&viewer_key()) {
                if let Some(ui) = weak.upgrade() {
                    ui.set_viewer_caption(format!("Not saved: {e}").into());
                }
            }
        });
    }
    ui.on_viewer_external(|| {
        stop_playback();
        if let Some(url) = VLINK.with(|v| v.borrow().clone()).filter(|_| viewer_key().starts_with("vlink:")) {
            media::open_link(&url);
        } else {
            media::open_external(&viewer_key())
        }
    });
    UI.with(|u| *u.borrow_mut() = Some(ui.as_weak()));
    media::set_play_hook(std::rc::Rc::new(|key, path, video| start_playback(key, path, video)));
    ui.on_viewer_toggle_play(|| {
        PLAY.with(|p| {
            if let Some(p) = p.borrow().as_ref() {
                p.handle.send(player::Cmd::TogglePause);
            }
        })
    });
    ui.on_viewer_seek(|f| {
        PLAY.with(|p| {
            if let Some(p) = p.borrow().as_ref() {
                p.handle.send(player::Cmd::Seek(f as f64));
            }
        })
    });
    {
        let weak = ui.as_weak();
        let apply = move || {
            let v = effective_volume();
            PLAY.with(|p| {
                if let Some(p) = p.borrow().as_ref() {
                    p.handle.send(player::Cmd::Volume(v));
                }
            });
            if let Some(ui) = weak.upgrade() {
                ui.set_viewer_muted(VOLUME.with(|x| x.get().1));
            }
        };
        let apply2 = apply.clone();
        ui.on_viewer_set_volume(move |v| {
            VOLUME.with(|x| x.set((v, false)));
            apply();
        });
        ui.on_viewer_toggle_mute(move || {
            VOLUME.with(|x| {
                let (v, m) = x.get();
                x.set((v, !m))
            });
            apply2();
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_viewer_closed(move || {
            let was_video = PLAY.with(|p| p.borrow().as_ref().map_or(false, |p| p.video));
            if was_video {
                stop_playback();
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_viewer_video(false);
                ui.invoke_focus_input();
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_attach_clicked(move || {
            if let Some(files) = rfd::FileDialog::new().set_title("Attach files").pick_files() {
                if let Some(ui) = weak.upgrade() {
                    stage_paths(&ui, files);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_remove_staged(move |i| {
            STAGED.with(|s| {
                let mut s = s.borrow_mut();
                if (i as usize) < s.len() {
                    if let Some(c) = &s[i as usize].cancel {
                        // A video still converting: stop it (removing it cancels the send).
                        c.store(true, std::sync::atomic::Ordering::Relaxed);
                        s.remove(i as usize);
                    } else if s[i as usize].status != "Sending…" {
                        s.remove(i as usize);
                    }
                }
            });
            if let Some(ui) = weak.upgrade() {
                update_staged(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_draft_edited(move |t| {
            // The box measures its own wrapped text now; nothing to compute here.
            let _ = (&weak, t);
        });
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_react(move |msg_id, sender, emoji| {
            let (tid, current) = {
                let st = state.lock().unwrap();
                let tid = st.current_thread_num();
                let mine = st.reactions.get(msg_id.as_str()).and_then(|m| m.get(&st.self_id)).cloned();
                (tid, mine)
            };
            let Some(tid) = tid else { return };
            // Choosing your current reaction again removes it.
            let emoji = if current.as_deref() == Some(emoji.as_str()) { String::new() } else { emoji.to_string() };
            let (weak, state) = (weak.clone(), state.clone());
            let (msg_id, sender) = (msg_id.to_string(), sender.to_string());
            std::thread::spawn(move || {
                if let Err(e) = core::send_reaction(tid, &msg_id, &sender, &media::emoji_wire(&emoji)) {
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        let mut st = state.lock().unwrap();
                        st.status = format!("Reaction not sent: {e}");
                        refresh(&ui, &st, false);
                    });
                }
            });
        });
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_reply_to(move |msg_id, sender| {
            let Some(ui) = weak.upgrade() else { return };
            let st = state.lock().unwrap();
            let who = st.contact_name(&sender);
            let snip = st.current.as_ref().and_then(|c| st.snippet_of(c, &msg_id)).unwrap_or_default();
            REPLY.with(|r| *r.borrow_mut() = Some((msg_id.to_string(), sender.to_string())));
            ui.set_reply_banner(format!("Replying to {who}: {}", media::truncate_chars(&snip, 80)).into());
            ui.set_replying(true);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_cancel_reply(move || {
            REPLY.with(|r| *r.borrow_mut() = None);
            if let Some(ui) = weak.upgrade() {
                ui.set_replying(false);
            }
        });
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_jump_to(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            find_and_jump(&ui, &state, id.to_string(), 0);
        });
    }
    // Window chrome
    {
        use slint::winit_030::WinitWindowAccessor;
        let w1 = ui.as_weak();
        ui.on_start_drag(move || {
            if let Some(ui) = w1.upgrade() {
                ui.window().with_winit_window(|w| {
                    let _ = w.drag_window();
                });
            }
        });
        let w2 = ui.as_weak();
        ui.on_toggle_maximize(move || {
            if let Some(ui) = w2.upgrade() {
                ui.window().with_winit_window(|w| w.set_maximized(!w.is_maximized()));
            }
        });
        let w3 = ui.as_weak();
        ui.on_minimize(move || {
            let w3 = w3.clone();
            winops::defer(move || {
                if let Some(ui) = w3.upgrade() {
                    ui.window().with_winit_window(|w| w.set_minimized(true));
                }
            });
        });
        ui.on_close_window(move || {
            if !heads::hide_main_window() {
                let _ = slint::quit_event_loop();
            }
        });
    }
    // In-chat search
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_search_changed(move |q| {
            let Some(ui) = weak.upgrade() else { return };
            let q = fold(q.trim());
            let ids: Vec<String> = if q.is_empty() {
                vec![]
            } else {
                let st = state.lock().unwrap();
                st.current
                    .as_ref()
                    .map(|c| st.messages(c).iter().rev().filter(|m| fold(&m.text).contains(&q)).map(|m| m.id.clone()).collect())
                    .unwrap_or_default()
            };
            SEARCH.with(|s| *s.borrow_mut() = (ids, 0));
            if q.is_empty() {
                ui.set_search_status(SharedString::new());
            } else {
                search_show(&ui, &state);
            }
        });
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_search_step(move |d| {
            let Some(ui) = weak.upgrade() else { return };
            SEARCH.with(|s| {
                let mut s = s.borrow_mut();
                let n = s.0.len();
                if n > 0 {
                    // ↓/Enter goes to older matches, ↑ to newer.
                    s.1 = ((s.1 as i64 + d as i64).rem_euclid(n as i64)) as usize;
                }
            });
            search_show(&ui, &state);
        });
    }
    // Quick switcher
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_quick_changed(move |q| {
            let Some(ui) = weak.upgrade() else { return };
            let st = state.lock().unwrap();
            let q = fold(q.trim());
            let items: Vec<ChatItem> = st
                .sorted_threads()
                .into_iter()
                .filter(|t| q.is_empty() || fold(&st.title(t)).contains(&q))
                .take(40)
                .map(|t| chat_item(&st, t))
                .collect();
            ui.set_quick_items(ModelRc::new(VecModel::from(items)));
        });
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_quick_pick(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_quick_open(false);
            let mut st = state.lock().unwrap();
            st.select(id.as_str());
            refresh(&ui, &st, true);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_emoji_for_message(move |id, sender| {
            if let Some(ui) = weak.upgrade() {
                open_emoji(&ui, EmojiTarget::Reaction(id.to_string(), sender.to_string()));
            }
        });
        let weak = ui.as_weak();
        ui.on_emoji_for_input(move || {
            if let Some(ui) = weak.upgrade() {
                open_emoji(&ui, EmojiTarget::Input);
            }
        });
        let weak = ui.as_weak();
        ui.on_emoji_search(move |q| {
            EMOJI.with(|e| e.borrow_mut().1 = q.to_string());
            if let Some(ui) = weak.upgrade() {
                update_emoji(&ui);
            }
        });
        let weak = ui.as_weak();
        ui.on_emoji_tab_changed(move |_| {
            EMOJI.with(|e| e.borrow_mut().1.clear());
            if let Some(ui) = weak.upgrade() {
                update_emoji(&ui);
            }
        });
        let weak = ui.as_weak();
        ui.on_emoji_tone_changed(move |_| {
            if let Some(ui) = weak.upgrade() {
                update_emoji(&ui);
            }
        });
        let weak = ui.as_weak();
        ui.on_emoji_picked(move |e| {
            let Some(ui) = weak.upgrade() else { return };
            remember_emoji(&e);
            ui.set_emoji_open(false);
            ui.invoke_focus_input();
            match EMOJI.with(|x| x.borrow().0.clone()) {
                Some(EmojiTarget::Reaction(id, sender)) => ui.invoke_react(id.into(), sender.into(), e),
                Some(EmojiTarget::Input) => {
                    // Slint doesn't expose the caret position, so the emoji goes at the end.
                    let d = format!("{}{}", ui.get_draft(), e);
                    ui.set_draft(d.into());
                }
                None => {}
            }
        });
    }
    ui.on_copy_text(|t| copy_text(&t));
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_browser_changed(move || {
            if let Some(ui) = weak.upgrade() {
                update_browser(&ui, &state.lock().unwrap());
            }
        });
    }
    {
        let state = state.clone();
        ui.on_browser_more(move || state.lock().unwrap().request_older());
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_grid_clicked(move |key| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(url) = key.strip_prefix("vlink:") {
                show_vlink(&ui, url);
                return;
            }
            let is_video = media::item(&key).map_or(false, |i| i.kind == "video");
            if is_video {
                show_video(&ui, &key);
            } else {
                show_viewer(&ui, &state.lock().unwrap(), &key);
            }
        });
    }
    ui.on_row_clicked(|key, url| {
        if !url.is_empty() {
            media::open_link(&url);
        } else if !key.is_empty() {
            media::open_external(&key);
        }
    });

    // Test: a new unread incoming message with a video arrives in another chat 2 s after start.
    if let Ok(video) = std::env::var("COURIER_TEST_INCOMING") {
        let (weak, state) = (ui.as_weak(), state.clone());
        slint::Timer::single_shot(Duration::from_millis(2000), move || {
            let prefetch = {
                let mut st = state.lock().unwrap();
                st.window_focused = false;
                let ev = core::Event {
                    kind: "message".into(), thread_id: "900".into(), sender_id: "4".into(), msg_id: "incoming-video".into(),
                    ts_ms: chrono::Utc::now().timestamp_millis(), text: "look at this https://www.youtube.com/shorts/k5Z7sFwFF7Q".into(),
                    attachments: vec![core::Attachment { kind: "video".into(), r#ref: format!("file:{video}"), mime: "video/mp4".into(), w: 640, h: 360, duration_ms: 6000, ..Default::default() }],
                    ..Default::default()
                };
                st.apply(ev);
                st.select("900");
                std::mem::take(&mut st.prefetch)
            };
            handle_prefetch(prefetch);
            if let Some(ui) = weak.upgrade() {
                refresh(&ui, &state.lock().unwrap(), true);
            }
        });
    }
    // Test: three quick sends in the demo group: pending bubbles at once, then Facebook's copies
    // arriving out of order and late (demo has no network, so the events are made up here).
    if std::env::var("COURIER_TEST_SENDS").is_ok() {
        let now = chrono::Utc::now().timestamp_millis();
        let ev = |id: &str, otid: &str, text: &str, ts: i64| core::Event {
            kind: "message".into(), thread_id: "900".into(), sender_id: "1".into(), text: text.into(), ts_ms: ts,
            from_me: true, msg_id: id.into(), otid: otid.into(), group: true, ..Default::default()
        };
        let steps: Vec<(u64, Vec<core::Event>)> = vec![
            (1500, vec![ev("otid:1", "1", "first", now)]),
            (1700, vec![ev("otid:2", "2", "second", now + 200)]),
            (1900, vec![ev("otid:3", "3", "third", now + 400)]),
            (4000, vec![ev("mid.3", "3", "third", now + 450), ev("mid.1", "1", "first", now + 60)]),
            (7000, vec![ev("mid.2", "2", "second", now + 260)]),
        ];
        for (at, evs) in steps {
            let (weak, state) = (ui.as_weak(), state.clone());
            slint::Timer::single_shot(Duration::from_millis(at), move || {
                let mut st = state.lock().unwrap();
                st.select("900");
                for e in evs {
                    st.apply(e);
                }
                let tail: Vec<String> = st.messages("900").iter().rev().take(3).rev().map(|m| format!("{}={}", m.id, m.raw)).collect();
                eprintln!("test sends: {}", tail.join(" "));
                if let Some(ui) = weak.upgrade() {
                    refresh(&ui, &st, true);
                }
            });
        }
    }
    // Test: jump to a message as if its reply quote was clicked.
    if let Ok(id) = std::env::var("COURIER_TEST_JUMP") {
        let (weak, state) = (ui.as_weak(), state.clone());
        slint::Timer::single_shot(Duration::from_millis(2500), move || {
            if let Some(ui) = weak.upgrade() {
                find_and_jump(&ui, &state, id, 0);
            }
        });
    }
    // Test: open the forward picker for a message (demo has no network, so nothing is sent).
    if let Ok(id) = std::env::var("COURIER_TEST_FORWARD") {
        let (weak, state) = (ui.as_weak(), state.clone());
        slint::Timer::single_shot(Duration::from_millis(1500), move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_message_action("forward".into(), id.into(), SharedString::new());
                ui.invoke_forward_toggle("3".into());
                let _ = &state;
            }
        });
    }
    // Test: messages keep arriving (same chat and others) while a mini chat is open with a draft.
    if std::env::var_os("COURIER_TEST_MSGLOOP").is_some() {
        for k in 0..40u64 {
            let (weak, state) = (ui.as_weak(), state.clone());
            slint::Timer::single_shot(Duration::from_millis(5000 + k * 250), move || {
                let Some(ui) = weak.upgrade() else { return };
                let mut st = state.lock().unwrap();
                let open = heads::test_mini_state().0;
                let tid = if k % 2 == 0 { open.clone().unwrap_or("3".into()) } else { ["3", "900", "901"][(k as usize / 2) % 3].to_string() };
                st.apply(core::Event { kind: "message".into(), thread_id: tid, sender_id: "4".into(), msg_id: format!("loop{k}"), ts_ms: chrono::Utc::now().timestamp_millis(), text: format!("incoming {k}"), ..Default::default() });
                let tids: Vec<String> = std::mem::take(&mut st.notices).into_iter().map(|n| n.thread_id).collect();
                heads::on_new_messages(&tids, &st);
                refresh(&ui, &st, false);
                if k % 10 == 9 {
                    let (open, draft) = heads::test_mini_state();
                    eprintln!("test: after {} messages: mini open={} draft={:?}", k + 1, open.is_some(), draft);
                }
            });
        }
    }
    // Test: chat heads. Main window loses focus, then new messages arrive in several chats.
    if let Ok(n) = std::env::var("COURIER_TEST_HEADS") {
        let n: usize = n.parse().unwrap_or(3);
        let (weak, state) = (ui.as_weak(), state.clone());
        slint::Timer::single_shot(Duration::from_millis(1500), move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = state.lock().unwrap();
            st.window_focused = false;
            heads::main_focus_changed(false, &st);
            st.started_ms = chrono::Utc::now().timestamp_millis();
            let chats = ["3", "900", "2", "901", "905", "906", "907"];
            for (i, tid) in chats.iter().take(n).enumerate() {
                if *tid >= "905" {
                    st.apply(core::Event { kind: "thread".into(), thread_id: tid.to_string(), name: format!("Test chat {i}"), ts_ms: chrono::Utc::now().timestamp_millis(), ..Default::default() });
                }
                let ev = core::Event {
                    kind: "message".into(), thread_id: tid.to_string(), sender_id: if *tid == "3" { "3".into() } else { "4".into() },
                    msg_id: format!("head-test-{i}"), ts_ms: chrono::Utc::now().timestamp_millis() + i as i64,
                    text: ["are you coming tonight?", "I can take 3 people", "look at this", "thanks!", "ok", "see you", "lol"][i].into(),
                    ..Default::default()
                };
                st.apply(ev);
            }
            let tids: Vec<String> = std::mem::take(&mut st.notices).into_iter().map(|n| n.thread_id).collect();
            heads::on_new_messages(&tids, &st);
            refresh(&ui, &st, false);
            drop(st);
            // Optional scripted steps: "open,fan,..." one every 1.5 s.
            if let Ok(steps) = std::env::var("COURIER_TEST_HEADS_DO") {
                for (k, step) in steps.split(',').map(|s| s.to_string()).enumerate() {
                    slint::Timer::single_shot(Duration::from_millis(1500 * (k as u64 + 1)), move || heads::test_step(&step));
                }
            }
        });
    }
    // Test: a click on a chat row whose press and release straddle a list refresh
    // (COURIER_TEST_CLICKREFRESH=refresh|plain). Prints which chat is open afterwards.
    if let Ok(mode) = std::env::var("COURIER_TEST_CLICKREFRESH") {
        let (weak, state) = (ui.as_weak(), state.clone());
        slint::Timer::single_shot(Duration::from_millis(2500), move || {
            let Some(ui) = weak.upgrade() else { return };
            use slint::platform::{PointerEventButton, WindowEvent};
            let pos = slint::LogicalPosition::new(180.0, 300.0);
            let before = ui.get_current_id();
            ui.window().dispatch_event(WindowEvent::PointerMoved { position: pos });
            ui.window().dispatch_event(WindowEvent::PointerPressed { position: pos, button: PointerEventButton::Left });
            if mode == "refresh" {
                refresh(&ui, &state.lock().unwrap(), false);
            }
            if mode == "reorder" {
                // A new message moves another chat to the top while the button is down.
                let mut st = state.lock().unwrap();
                st.apply(core::Event { kind: "message".into(), thread_id: "907".into(), sender_id: "4".into(), msg_id: "click-test".into(), ts_ms: chrono::Utc::now().timestamp_millis(), text: "hi".into(), ..Default::default() });
                refresh(&ui, &st, false);
            }
            ui.window().dispatch_event(WindowEvent::PointerReleased { position: pos, button: PointerEventButton::Left });
            eprintln!("test: click ({mode}) before={before} after={}", ui.get_current_id());
        });
    }
    // Test: open the shared menu for a message (and optionally pick an item).
    if let Ok(id) = std::env::var("COURIER_TEST_MENU") {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(2500), move || {
            use slint::Model;
            if let Some(ui) = weak.upgrade() {
                let m = ui.get_messages();
                let key = (0..m.row_count()).filter_map(|i| m.row_data(i)).find(|r| r.msg_id == id.as_str()).map(|r| r.key).unwrap_or_default();
                ui.invoke_open_menu("bubble".into(), id.into(), key, 420.0, 200.0);
                if let Ok(pick) = std::env::var("COURIER_TEST_MENU_PICK") {
                    let weak = ui.as_weak();
                    slint::Timer::single_shot(Duration::from_millis(800), move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_menu_open(false);
                            ui.invoke_menu_pick(pick.into());
                        }
                    });
                }
            }
        });
    }
    // Test: open the viewer on the newest photo.
    if std::env::var_os("COURIER_TEST_VIEW").is_some() {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(4000), move || {
            use slint::Model;
            if let Some(ui) = weak.upgrade() {
                let m = ui.get_messages();
                if let Some(r) = (0..m.row_count()).rev().filter_map(|i| m.row_data(i)).find(|r| r.kind == "image") {
                    ui.invoke_media_activated(r.kind, r.key, r.url);
                }
            }
        });
    }
    // Test: simulated pinned-chat drag of row 2: fast jumps, past the top, a new message arriving
    // mid-drag, then a drop (or Esc-style cancel with COURIER_TEST_PINDRAG=cancel).
    if let Ok(mode) = std::env::var("COURIER_TEST_PINDRAG") {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(1500), move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_chat_drag_begin(2);
            }
        });
        let steps: [(u64, f32); 6] = [(1650, -30.0), (1700, -400.0), (1900, 120.0), (2100, -90.0), (2300, -150.0), (2500, -140.0)];
        for (at, dy) in steps {
            let weak = ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(at), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_chat_drag_dy(dy);
                }
            });
        }
        {
            let (weak, state) = (ui.as_weak(), state.clone());
            slint::Timer::single_shot(Duration::from_millis(2200), move || {
                if let Some(ui) = weak.upgrade() {
                    let mut st = state.lock().unwrap();
                    st.apply(core::Event { kind: "message".into(), thread_id: "2".into(), sender_id: "2".into(), msg_id: "mid-drag".into(), ts_ms: chrono::Utc::now().timestamp_millis(), text: "new message mid-drag".into(), ..Default::default() });
                    refresh(&ui, &st, false);
                    eprintln!("test: list update injected mid-drag");
                }
            });
        }
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(3000), move || {
            if let Some(ui) = weak.upgrade() {
                finish_chat_drag(&ui, mode == "cancel");
                eprintln!("test: drag finished, drag_from now {}", ui.get_chat_drag_from());
            }
        });
    }
    // Test: pinned chats — reorder after 2 s, unpin after 4 s.
    if std::env::var_os("COURIER_TEST_PINS").is_some() {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(2000), move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_chat_reorder("901".into(), -70.0);
            }
        });
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(4000), move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_open_menu("chat".into(), "3".into(), SharedString::new(), 100.0, 100.0);
                ui.set_menu_open(false);
                ui.invoke_menu_pick("unpin-chat".into());
            }
        });
    }
    // Test: link shares in a group with an empty body (plain-chat style) and one with no URL at all.
    if std::env::var_os("COURIER_TEST_LINKMSG").is_some() {
        let (weak, state) = (ui.as_weak(), state.clone());
        slint::Timer::single_shot(Duration::from_millis(800), move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = state.lock().unwrap();
            let now = chrono::Utc::now().timestamp_millis();
            let link = core::Attachment { kind: "link".into(), url: "https://l.facebook.com/l.php?u=https%3A%2F%2Fgithub.com%2Fslint-ui%2Fslint&h=x".into(), title: "GitHub - slint-ui/slint".into(), filename: "Slint is a declarative GUI toolkit".into(), ..Default::default() };
            let bare = core::Attachment { kind: "link".into(), title: "Shared post".into(), ..Default::default() };
            let empty = core::Attachment { kind: "unknown".into(), ..Default::default() };
            for (i, a) in [link, bare, empty].into_iter().enumerate() {
                st.apply(core::Event { kind: "message".into(), thread_id: "900".into(), sender_id: "1".into(), from_me: true, msg_id: format!("lk{i}"), ts_ms: now + i as i64, attachments: vec![a], ..Default::default() });
            }
            st.select("900");
            refresh(&ui, &st, true);
        });
    }
    if std::env::var_os("COURIER_TEST_SETTINGS").is_some() {
        ui.set_settings_open(true);
    }
    if let Ok(id) = std::env::var("COURIER_TEST_HOVER") {
        ui.set_test_hover(id.into());
    }
    if let Ok(d) = std::env::var("COURIER_TEST_DRAFT") {
        ui.set_draft(d.replace("\\n", "\n").into());
    }
    if std::env::var_os("COURIER_TEST_NOTIFY").is_some() {
        notify::show(&state::Notice { thread_id: String::new(), title: "Chatbox".into(), body: "Test notification (no message was sent)".into() });
    }
    if std::env::var_os("COURIER_TEST_EMOJI").is_some() {
        open_emoji(&ui, EmojiTarget::Input);
    }
    if let Some(f) = std::env::var("COURIER_TEST_SEEK").ok().and_then(|v| v.parse::<f64>().ok()) {
        slint::Timer::single_shot(Duration::from_millis(6000), move || {
            PLAY.with(|p| {
                if let Some(p) = p.borrow().as_ref() {
                    p.handle.send(player::Cmd::Seek(f));
                }
            });
        });
    }
    if test_scroll {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(1500), move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_scroll_up_by(900.0);
            }
        });
    }
    // Layout/memory test: keep scrolling up through the whole chat (COURIER_TEST_SWEEP=steps).
    let sweep_timer = slint::Timer::default();
    if let Some(steps) = std::env::var("COURIER_TEST_SWEEP").ok().and_then(|v| v.parse::<u32>().ok()) {
        let weak = ui.as_weak();
        let n = std::cell::Cell::new(0u32);
        let last = std::cell::Cell::new(std::time::Instant::now());
        sweep_timer.start(slint::TimerMode::Repeated, Duration::from_millis(250), move || {
            if n.get() >= steps {
                return;
            }
            n.set(n.get() + 1);
            let gap = last.get().elapsed().as_millis();
            last.set(std::time::Instant::now());
            if gap > 400 {
                eprintln!("sweep: event loop stalled ({gap} ms between 250 ms ticks)");
            }
            if let Some(ui) = weak.upgrade() {
                ui.invoke_scroll_up_by(1500.0);
            }
        });
    }
    if let Some(f) = play_file {
        ui.set_viewer_video(true);
        ui.set_viewer_caption("Loading video…".into());
        ui.set_viewer_open(true);
        // Testing: COURIER_TEST_AUDIO adds a separate audio stream (like YouTube's).
        match std::env::var("COURIER_TEST_AUDIO").ok() {
            Some(a) => start_stream_playback("local-test".into(), f, Some(a), None),
            None => start_playback("local-test".into(), f, true),
        }
    }

    {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(200), move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_focus_input();
            }
        });
    }
    wire_message_actions(&ui, state.clone());
    // Closing the main window while chat heads are around only hides it (the window stays alive,
    // so opening it again from a head shows the same window instead of building a new one).
    {
        ui.window().on_close_requested(move || {
            if heads::hide_main_window() {
                slint::CloseRequestResponse::KeepWindowShown
            } else {
                slint::CloseRequestResponse::HideWindow
            }
        });
    }
    // Read positions of the open chat: every 30 s (60 s after errors) while the window is focused,
    // once right away on refocus, and shortly after you send.
    let reads_timer = slint::Timer::default();
    {
        let state = state.clone();
        reads_timer.start(slint::TimerMode::Repeated, Duration::from_secs(2), move || {
            let (focused, tid, ok) = {
                let mut st = state.lock().unwrap();
                (st.window_focused, st.current_thread_num(), st.reads_ok.take())
            };
            READS.with(|r| {
                let mut r = r.borrow_mut();
                if let Some(ok) = ok {
                    r.interval = Duration::from_secs(if ok { 30 } else { 60 });
                }
                let now = std::time::Instant::now();
                if !focused || tid.is_none() {
                    r.was_focused = false;
                    return;
                }
                let tid = tid.unwrap();
                let refocus = !r.was_focused;
                r.was_focused = true;
                let changed_chat = r.chat != Some(tid);
                let due = refocus || changed_chat || r.last.map_or(true, |t| now.duration_since(t) >= r.interval) || r.extra.iter().any(|t| *t <= now);
                if due && core::refresh_reads(tid) {
                    r.last = Some(now);
                    r.chat = Some(tid);
                    r.extra.retain(|t| *t > now);
                }
            });
        });
    }
    // Quitting from the menu or the Dock (macOS) ends the process inside AppKit without
    // returning from ui.run(), so the same clean shutdown also runs just before that.
    {
        let state = state.clone();
        let _ = SHUTDOWN.set(Box::new(move || shutdown(&state)));
        on_app_terminate(|| run_shutdown());
    }
    // Ways back to the main window (Dock click, Dock menu, Window ▸ Chatbox): needs the
    // running event loop, since winit makes the app delegate and menu at launch.
    slint::Timer::single_shot(Duration::from_millis(0), appmenu::install);
    let result = ui.run();
    run_shutdown();
    result
}

static SHUTDOWN: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

/// Runs the clean shutdown once, whichever way the app is quitting.
fn run_shutdown() {
    static DONE: std::sync::Once = std::sync::Once::new();
    DONE.call_once(|| {
        if let Some(f) = SHUTDOWN.get() {
            f();
        }
    });
}

/// Last cache snapshot (waits until it's written, up to 3 s), then stops the core.
fn shutdown(state: &Arc<Mutex<State>>) {
    if let Some(w) = CACHE_WRITER.lock().unwrap().take() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut snap = {
            let st = state.lock().unwrap();
            cache::snapshot(&st)
        };
        snap.ack = Some(tx);
        let t0 = std::time::Instant::now();
        if w.send(snap).is_ok() {
            match rx.recv_timeout(Duration::from_secs(3)) {
                Ok(()) => eprintln!("cache: saved at quit in {} ms", t0.elapsed().as_millis()),
                Err(_) => eprintln!("cache: not saved at quit (timed out)"),
            }
        }
    }
    core::stop();
}

/// macOS: call `f` on the main thread when the app is about to terminate (Quit menu, Dock, logout).
#[cfg(target_os = "macos")]
fn on_app_terminate(f: fn()) {
    use objc2_foundation::{NSNotification, NSNotificationCenter, NSString};
    let block = block2::RcBlock::new(move |_n: std::ptr::NonNull<NSNotification>| f());
    let center = NSNotificationCenter::defaultCenter();
    let name = NSString::from_str("NSApplicationWillTerminateNotification");
    let token = unsafe { center.addObserverForName_object_queue_usingBlock(Some(&name), None, None, &block) };
    std::mem::forget(token); // observe for the app's whole life
}

#[cfg(not(target_os = "macos"))]
fn on_app_terminate(_f: fn()) {}

/// Moves events from the Go core into the shared state and refreshes the UI in batches.
static CACHE_WRITER: Mutex<Option<std::sync::mpsc::Sender<cache::Snapshot>>> = Mutex::new(None);

fn spawn_event_pump(weak: slint::Weak<AppWindow>, state: Arc<Mutex<State>>, writer: Option<std::sync::mpsc::Sender<cache::Snapshot>>) {
    std::thread::spawn(move || {
        let mut last_flush = std::time::Instant::now();
        loop {
            if let Some(first) = core::next_event(500) {
                let mut batch = vec![first];
                while batch.len() < 2000 {
                    match core::next_event(0) {
                        Some(ev) => batch.push(ev),
                        None => break,
                    }
                }
                let (media_done, batch): (Vec<_>, Vec<_>) = batch.into_iter().partition(|ev| ev.kind == "media");
                let (streams, batch): (Vec<_>, Vec<_>) = batch.into_iter().partition(|ev| ev.kind == "video_stream");
                let (cached, batch): (Vec<_>, Vec<_>) = batch.into_iter().partition(|ev| ev.kind == "video_cached");
                let (send_videos, batch): (Vec<_>, Vec<_>) = batch.into_iter().partition(|ev| ev.kind == "send_video");
                let (current_changed, notices, prefetch) = {
                    let mut st = state.lock().unwrap();
                    let changed = batch.into_iter().fold(false, |acc, ev| st.apply(ev) | acc);
                    (changed, std::mem::take(&mut st.notices), std::mem::take(&mut st.prefetch))
                };
                for n in notices.iter().take(3) {
                    notify::show(n);
                }
                let head_tids: Vec<String> = notices.iter().map(|n| n.thread_id.clone()).collect();
                let state = state.clone();
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    for ev in send_videos {
                        on_send_video(&ui, ev);
                    }
                    for ev in media_done.iter() {
                        on_media_for_forward(&ui, &ev.msg_id, &ev.text, &ev.error);
                    }
                    for ev in media_done {
                        if !avatar::on_downloaded(&ev.msg_id, &ev.text, &ev.error) {
                            media::on_downloaded(ev.msg_id, ev.text, ev.error);
                        }
                    }
                    for ev in streams {
                        on_video_stream(&ui, ev);
                    }
                    for ev in cached {
                        media::mark_video_cached(&ev.msg_id, &ev.text);
                    }
                    handle_prefetch(prefetch);
                    let st = state.lock().unwrap();
                    heads::on_new_messages(&head_tids, &st);
                    refresh(&ui, &st, current_changed);
                });
            }
            // Write a cache snapshot at most every 3 s while things change.
            if let Some(w) = &writer {
                if last_flush.elapsed() >= Duration::from_secs(3) {
                    let snap = {
                        let mut st = state.lock().unwrap();
                        if st.dirty && !st.threads.is_empty() {
                            st.dirty = false;
                            Some(cache::snapshot(&st))
                        } else {
                            None
                        }
                    };
                    if let Some(snap) = snap {
                        let _ = w.send(snap);
                        last_flush = std::time::Instant::now();
                    }
                }
            }
        }
    });
}

/// Keeps State::window_focused in sync, so open chats don't notify while you're reading them.
fn track_focus(ui: &AppWindow, state: Arc<Mutex<State>>) {
    use slint::winit_030::{winit::event::WindowEvent, EventResult, WinitWindowAccessor};
    let weak = ui.as_weak();
    let mods = std::cell::Cell::new(slint::winit_030::winit::keyboard::ModifiersState::empty());
    ui.window().on_winit_window_event(move |_, ev| {
        match ev {
            WindowEvent::DroppedFile(path) => {
                if let Some(ui) = weak.upgrade() {
                    stage_paths(&ui, vec![path.clone()]);
                }
                return EventResult::Propagate;
            }
            WindowEvent::ModifiersChanged(m) => mods.set(m.state()),
            WindowEvent::KeyboardInput { event, .. } => {
                use slint::winit_030::winit::{event::ElementState, keyboard::Key};
                let m = mods.get();
                let is_v = matches!(&event.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("v"));
                let cmd = m.super_key() || m.control_key();
                if event.state == ElementState::Pressed && cmd {
                    if let Key::Character(c) = &event.logical_key {
                        if let Some(ui) = weak.upgrade() {
                            if c.eq_ignore_ascii_case("f") && ui.get_current_id() != "" {
                                ui.set_search_open(true);
                                return EventResult::PreventDefault;
                            }
                            if c.eq_ignore_ascii_case("c") && ui.get_viewer_open() && !ui.get_viewer_video() {
                                copy_image(&ui, &viewer_key());
                                return EventResult::PreventDefault;
                            }
                            if c.eq_ignore_ascii_case("k") {
                                ui.set_quick_open(true);
                                ui.invoke_quick_changed(SharedString::new());
                                return EventResult::PreventDefault;
                            }
                        }
                    }
                }
                if event.state == ElementState::Pressed && matches!(&event.logical_key, Key::Named(slint::winit_030::winit::keyboard::NamedKey::Escape)) {
                    if let Some(ui) = weak.upgrade() {
                        // Escape while dragging a pinned chat: everything slides back.
                        if ui.get_chat_drag_from() >= 0 {
                            finish_chat_drag(&ui, true);
                            return EventResult::PreventDefault;
                        }
                        if ui.get_search_open() && !ui.get_viewer_open() && !ui.get_quick_open() {
                            ui.set_search_open(false);
                            ui.invoke_search_changed(SharedString::new());
                            ui.invoke_focus_input();
                            return EventResult::PreventDefault;
                        }
                    }
                }
                // Typing anywhere goes to the message box (unless another text field or popup is active).
                if event.state == ElementState::Pressed && !cmd {
                    let printable = event.text.as_ref().map_or(false, |t| t.chars().any(|c| !c.is_control()));
                    if printable {
                        if let Some(ui) = weak.upgrade() {
                            if !ui.get_input_focused() && ui.get_current_id() != "" && !ui.get_search_open() && !ui.get_quick_open()
                                && !ui.get_emoji_open() && !ui.get_pin_dialog_open() && !ui.get_viewer_open() && !ui.get_browser_open()
                            {
                                ui.invoke_focus_input();
                            }
                        }
                    }
                }
                // Enter sends; Shift+Enter falls through to the input as a new line.
                if event.state == ElementState::Pressed
                    && matches!(&event.logical_key, Key::Named(slint::winit_030::winit::keyboard::NamedKey::Enter))
                    && !m.shift_key()
                {
                    if let Some(ui) = weak.upgrade() {
                        if !ui.get_pin_dialog_open() && !ui.get_viewer_open() && !ui.get_browser_open() && !ui.get_search_open() && !ui.get_quick_open() && !ui.get_emoji_open() && ui.get_current_id() != "" {
                            ui.invoke_send(ui.get_draft());
                            ui.invoke_focus_input();
                            return EventResult::PreventDefault;
                        }
                    }
                }
                if event.state == ElementState::Pressed && is_v && (m.super_key() || m.control_key()) {
                    if let Some(ui) = weak.upgrade() {
                        if paste_files(&ui) {
                            return EventResult::PreventDefault;
                        }
                    }
                }
            }
            _ => {}
        }
        // Pinned-chat drag: follow the pointer and the release at window level.
        let scripted = std::env::var_os("COURIER_TEST_PINDRAG").is_some();
        if let WindowEvent::CursorMoved { position, .. } = ev {
            if let Some(ui) = weak.upgrade().filter(|_| !scripted) {
                let y = position.y as f32 / ui.window().scale_factor();
                CURSOR_Y.with(|c| c.set(y));
                if ui.get_chat_drag_from() >= 0 {
                    let start = DRAG_START.with(|d| d.get());
                    ui.set_chat_drag_dy(y - start);
                }
            }
        }
        if let WindowEvent::MouseInput { state: bstate, button, .. } = ev {
            use slint::winit_030::winit::event::{ElementState, MouseButton};
            if *bstate == ElementState::Released && *button == MouseButton::Left {
                if let Some(ui) = weak.upgrade() {
                    if ui.get_chat_drag_from() >= 0 {
                        finish_chat_drag(&ui, false);
                    }
                }
            }
        }
        if let WindowEvent::Focused(false) = ev {
            if let Some(ui) = weak.upgrade().filter(|_| !scripted) {
                if ui.get_chat_drag_from() >= 0 {
                    finish_chat_drag(&ui, true);
                }
            }
        }
        if let WindowEvent::Focused(focused) = ev {
            let mut st = state.lock().unwrap();
            st.window_focused = *focused;
            heads::main_focus_changed(*focused, &st);
            // Coming back to the window counts as reading the open chat.
            if *focused {
                if let Some(id) = st.current.clone() {
                    st.select(&id);
                    if let Some(ui) = weak.upgrade() {
                        refresh(&ui, &st, false);
                    }
                }
            }
        }
        EventResult::Propagate
    });
}

thread_local! {
    static CHAT_MODEL: std::rc::Rc<VecModel<ChatItem>> = std::rc::Rc::new(VecModel::default());
    static REFRESHES: std::cell::Cell<(u32, Option<std::time::Instant>)> = const { std::cell::Cell::new((0, None)) };
}

/// Updates the chat list in place: only rows whose content changed are touched, so rows keep
/// their elements. (Replacing the whole model rebuilt every row, and a click whose press and
/// release straddled a refresh was lost: while updates came in often, chats wouldn't switch.)
fn apply_chats(ui: &AppWindow, new: Vec<ChatItem>) {
    use slint::Model;
    CHAT_MODEL.with(|model| {
        if ui.get_chats().row_count() != model.row_count() || model.row_count() == 0 {
            model.set_vec(new);
            ui.set_chats(ModelRc::from(model.clone()));
            return;
        }
        let n = new.len();
        for (i, item) in new.into_iter().enumerate() {
            if i < model.row_count() {
                if model.row_data(i).as_ref() != Some(&item) {
                    model.set_row_data(i, item);
                }
            } else {
                model.push(item);
            }
        }
        while model.row_count() > n {
            model.remove(model.row_count() - 1);
        }
    });
}

fn refresh(ui: &AppWindow, st: &State, scroll: bool) {
    // Counts only: how often the UI refreshes (a storm of refreshes makes everything redraw).
    REFRESHES.with(|r| {
        let (n, since) = r.get();
        let since = since.unwrap_or_else(std::time::Instant::now);
        let n = n + 1;
        if since.elapsed() >= Duration::from_secs(60) {
            if n > 120 {
                eprintln!("refresh: {n} in the last {} s", since.elapsed().as_secs());
            }
            r.set((0, Some(std::time::Instant::now())));
        } else {
            r.set((n, Some(since)));
        }
    });
    let t0 = std::time::Instant::now();
    refresh_inner(ui, st, scroll);
    heads::sync(st);
    let ms = t0.elapsed().as_millis();
    if ms >= 30 {
        eprintln!("refresh took {ms} ms");
    }
}

fn refresh_inner(ui: &AppWindow, st: &State, scroll: bool) {
    let unread = st.unread_count();
    notify::set_badge(unread);
    ui.set_window_title(if unread > 0 { format!("Chatbox ({unread})").into() } else { "Chatbox".into() });
    ui.set_self_name(st.self_name.clone().into());
    ui.set_status(st.status.clone().into());
    ui.set_history_banner(st.history_banner());
    ui.set_pin_busy(st.history_state == "restoring");
    ui.set_pin_error(st.pin_error().into());
    if matches!(st.history_state.as_str(), "restored" | "no_backup") {
        ui.set_pin_dialog_open(false);
    }
    let mut chats: Vec<ChatItem> = st
        .sorted_threads()
        .into_iter()
        .map(|t| {
            chat_item(st, t)
        })
        .collect();
    // While a pinned chat is dragged the rows must stay put; the list catches up on drop.
    let dragging = ui.get_chat_drag_from() >= 0;
    if !dragging {
        ui.set_pinned_count(chats.iter().filter(|c| c.pinned).count() as i32);
    }
    // A separator line between the pinned chats and the rest.
    if let Some(i) = chats.iter().position(|c| !c.pinned) {
        if i > 0 {
            chats[i].sep_above = true;
        }
    }
    if !chats.is_empty() {
        static SHOWN: std::sync::Once = std::sync::Once::new();
        SHOWN.call_once(|| eprintln!("startup: chat list on screen after {} ms", START.get().map_or(0, |s| s.elapsed().as_millis())));
    }
    if !dragging {
        apply_chats(ui, chats);
    }

    let Some(cur) = st.current.as_ref().and_then(|id| st.threads.get(id)) else {
        ui.set_current_id(SharedString::new());
        return;
    };
    ui.set_current_id(cur.id.clone().into());
    ui.set_current_is_head(heads::has_head(&cur.id));
    let title = st.title(cur);
    ui.set_current_letter(title.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into());
    ui.set_current_chat(chat_item(st, cur));
    let (owner, url) = st.chat_avatar_owner(cur);
    let cur_avatar = avatar::get(&owner, &url);
    ui.set_current_has_avatar(cur_avatar.is_some());
    ui.set_current_avatar(cur_avatar.unwrap_or_default());
    ui.set_current_title(title.into());
    ui.set_current_encrypted(cur.e2ee);
    let all = st.messages(&cur.id);
    let msgs = build_rows(st, cur, all, VIEW_FRAC.with(|v| v.get()));
    // Scroll handling: keep the view still when older messages are inserted above, follow new
    // messages only if already at the bottom, and jump to the bottom when a chat is opened.
    let first = all.first().map(|m| m.id.clone()).unwrap_or_default();
    let last = all.last().map(|m| (m.id.clone(), m.ts)).unwrap_or_default();
    let (opened, prepended, appended) = LAST_VIEW.with(|v| {
        let mut v = v.borrow_mut();
        let opened = v.0 != cur.id;
        let prepended = !opened && v.1 != first && v.2 == last.0 && all.len() > v.3;
        let appended = !opened && v.2 != last.0;
        *v = (cur.id.clone(), first.clone(), last.0.clone(), all.len());
        (opened, prepended, appended)
    });
    if prepended {
        ui.invoke_anchor_messages();
    }
    let loading = st.loading_older.map_or(false, |t| t.elapsed() < Duration::from_secs(8)) && !prepended;
    ui.set_loading_older(loading);
    // Jump to the bottom once when a chat is opened; afterwards only while the view is pinned to
    // the bottom (scrolling up unpins it, so loads and refreshes never pull you back down).
    if opened {
        ui.set_pinned(true);
        ui.invoke_focus_input();
    }
    let _ = scroll;
    let scroll = opened || (appended && ui.get_pinned());
    apply_messages(ui, msgs, opened);
    update_viewer(ui);
    update_browser(ui, st);
    if scroll {
        // Let the list lay out the new rows before scrolling.
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(30), move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_scroll_to_bottom();
            }
        });
    }
}

/// Bubbles for a message's attachments (images, tiles, link cards).
fn message_parts(m: &state::Msg, load: bool, base: &MsgItem) -> Vec<MsgItem> {
    let mut out = Vec::new();
    for a in &m.attachments {
        let (full, prev) = media::register(a);
        match a.kind.as_str() {
            "image" | "gif" | "sticker" if !prev.is_empty() => {
                let img = media::thumb(&prev, load);
                // Box size is fixed up front (known size, or a standard box) so rows never change
                // height when the image arrives.
                let max = if a.kind == "sticker" { 140.0 } else { 280.0 };
                let (iw, ih) = if a.w > 0 && a.h > 0 { media::fit(a.w, a.h, max) } else if a.kind == "sticker" { (140.0, 140.0) } else { (240.0, 180.0) };
                let sub = media::failed(&prev).unwrap_or_default();
                out.push(MsgItem {
                    kind: "image".into(),
                    has_img: img.is_some(),
                    img: img.unwrap_or_default(),
                    img_w: iw,
                    img_h: ih,
                    sub: sub.into(),
                    key: if full.is_empty() { prev.clone().into() } else { full.clone().into() },
                    ..base.clone()
                });
            }
            "link" => continue, // shown as a card inside the message's bubble
            "link-legacy" => {
                let img = if prev.is_empty() { None } else { media::thumb(&prev, load) };
                let title = if a.title.is_empty() { a.url.clone() } else { a.title.clone() };
                let sub = if a.filename.is_empty() { media::domain(&a.url) } else { format!("{} · {}", media::domain(&a.url), a.filename) };
                out.push(MsgItem {
                    kind: "link".into(),
                    has_img: img.is_some(),
                    img: img.unwrap_or_default(),
                    title: title.into(),
                    sub: sub.into(),
                    url: a.url.clone().into(),
                    ..base.clone()
                });
            }
            "video" | "gif" if !full.is_empty() => {
                // Shown like a video: thumbnail (provided, or the first frame once downloaded), ▶, duration.
                let img = if a.preview_ref.is_empty() { media::cached_thumb(&full) } else { media::thumb(&prev, load) };
                let (iw, ih) = if a.w > 0 && a.h > 0 { media::fit(a.w, a.h, 280.0) } else { media::fit(16, 9, 280.0) };
                let mut sub = if a.kind == "gif" { "GIF".to_string() } else { "Video".to_string() };
                if !a.filename.is_empty() {
                    sub = format!("{sub} · {}", a.filename);
                }
                if media::video_cached(&full) {
                    sub.push_str(" · ✓ Ready");
                }
                out.push(MsgItem {
                    kind: "vid".into(),
                    key: full.clone().into(),
                    has_img: img.is_some(),
                    img: img.unwrap_or_default(),
                    img_w: iw,
                    img_h: ih,
                    icon: media::duration(a.duration_ms).into(),
                    sub: sub.into(),
                    ..base.clone()
                });
            }
            kind => {
                let (icon, title) = match kind {
                    "video" | "gif" => ("🎬", if a.filename.is_empty() { "Video".to_string() } else { a.filename.clone() }),
                    "audio" => (if voice_state(&full).map_or(false, |v| v.2) { "⏸" } else { "▶" }, "Voice message".to_string()),
                    "sticker" | "image" => ("🖼", if a.title.is_empty() { "Image".to_string() } else { a.title.clone() }),
                    _ => ("📎", if a.filename.is_empty() { "File".to_string() } else { a.filename.clone() }),
                };
                let mut sub: Vec<String> = Vec::new();
                if let Some(e) = media::failed(&full) {
                    sub.push(e);
                } else if media::is_opening(&full) {
                    sub.push("Downloading…".into());
                } else if let Some((pos, dur, _)) = voice_state(&full) {
                    sub.push(format!("{} / {}", player::fmt_time(pos), player::fmt_time(dur)));
                } else {
                    sub.extend([media::duration(a.duration_ms), media::human_size(a.size)].into_iter().filter(|s| !s.is_empty()));
                    if full.is_empty() {
                        sub.push("not available".into());
                    }
                }
                out.push(MsgItem {
                    kind: "tile".into(),
                    icon: icon.into(),
                    title: title.into(),
                    sub: sub.join(" · ").into(),
                    key: full.into(),
                    ..base.clone()
                });
            }
        }
    }
    out
}

/// Viewer/browser bookkeeping for the open chat (UI thread only).
#[derive(Default)]
struct ViewState {
    images: Vec<String>, // image keys of the open chat, oldest first
    index: usize,
    key: String,
}

thread_local! {
    static VIEW: std::cell::RefCell<ViewState> = std::cell::RefCell::new(ViewState::default());
}

fn chat_images(st: &State) -> Vec<String> {
    let Some(id) = st.current.as_ref() else { return vec![] };
    let mut keys = Vec::new();
    for m in st.messages(id) {
        for a in &m.attachments {
            if matches!(a.kind.as_str(), "image" | "gif" | "sticker") {
                let (full, prev) = media::register(a);
                let k = if full.is_empty() { prev } else { full };
                if !k.is_empty() {
                    keys.push(k);
                }
            }
        }
    }
    keys
}

fn show_viewer(ui: &AppWindow, st: &State, key: &str) {
    let images = chat_images(st);
    let index = images.iter().position(|k| k == key).unwrap_or(0);
    VIEW.with(|v| *v.borrow_mut() = ViewState { images, index, key: key.to_string() });
    stop_playback();
    ui.set_viewer_video(false);
    ui.set_viewer_external_label("Open in default app".into());
    ui.set_viewer_open(true);
    update_viewer(ui);
}

fn update_viewer(ui: &AppWindow) {
    if !ui.get_viewer_open() || ui.get_viewer_video() {
        return;
    }
    let (key, pos, total) = VIEW.with(|v| {
        let v = v.borrow();
        (v.key.clone(), v.index + 1, v.images.len().max(1))
    });
    let img = media::full(&key);
    let caption = match (&img, media::failed(&key)) {
        (None, Some(e)) => format!("Can't load this image: {e}"),
        _ => format!("{pos} / {total}"),
    };
    ui.set_viewer_has_img(img.is_some());
    ui.set_viewer_img(img.unwrap_or_default());
    ui.set_viewer_caption(caption.into());
}

fn step_viewer(ui: &AppWindow, delta: i32) {
    VIEW.with(|v| {
        let mut v = v.borrow_mut();
        if v.images.is_empty() {
            return;
        }
        let n = v.images.len() as i32;
        let i = (v.index as i32 + delta).clamp(0, n - 1) as usize;
        v.index = i;
        v.key = v.images[i].clone();
    });
    update_viewer(ui);
}

fn viewer_key() -> String {
    VIEW.with(|v| v.borrow().key.clone())
}

/// Recomputes the media browser's grid or list for the open chat.
fn update_browser(ui: &AppWindow, st: &State) {
    if !ui.get_browser_open() {
        return;
    }
    let Some(id) = st.current.as_ref() else { return };
    let tab = ui.get_browser_tab();
    let msgs = st.messages(id);
    if tab == 0 {
        let mut items = Vec::new();
        for m in msgs.iter().rev() {
            for a in &m.attachments {
                if !matches!(a.kind.as_str(), "image" | "gif" | "video") {
                    continue;
                }
                let (full, prev) = media::register(a);
                let is_image = a.kind != "video";
                let thumb_key = if a.kind == "video" && a.preview_ref.is_empty() { String::new() } else { prev.clone() };
                let img = if items.len() < 240 { media::thumb(&thumb_key, true) } else { media::thumb(&thumb_key, false) };
                items.push(GridItem {
                    key: if full.is_empty() { prev.clone().into() } else { full.clone().into() },
                    has_img: img.is_some(),
                    img: img.unwrap_or_default(),
                    icon: if is_image { "".into() } else { "▶".into() },
                });
            }
        }
        // Video links (YouTube, Facebook, TikTok) too, marked with their source.
        let mut vlinks: Vec<(i64, GridItem)> = Vec::new();
        for m in msgs.iter().rev() {
            for l in media::find_links(&m.raw).into_iter().map(|l| l.2).chain(m.attachments.iter().filter(|a| a.kind == "link").map(|a| a.url.clone())) {
                if let Some((source, _)) = media::video_link(&l) {
                    let info = st.previews.get(&l).map(|(c, _)| c.clone()).filter(|c| c.kind == "video");
                    let img = info.as_ref().filter(|c| !c.preview_ref.is_empty()).and_then(|c| {
                        let (_, key) = media::register(c);
                        media::thumb(&key, true)
                    });
                    if info.is_none() && !st.preview_failed.contains(&l) {
                        media::request_video_info(&l);
                    }
                    let icon = if source.starts_with("YouTube") { "▶ YouTube" } else if source.starts_with("TikTok") { "▶ TikTok" } else { "▶ Facebook" };
                    vlinks.push((m.ts, GridItem { key: format!("vlink:{l}").into(), has_img: img.is_some(), img: img.unwrap_or_default(), icon: icon.into() }));
                }
            }
        }
        let _ = vlinks.iter().map(|v| v.0).count();
        items.extend(vlinks.into_iter().map(|v| v.1));
        let rows: Vec<GridRow> = items
            .chunks(4)
            .map(|c| GridRow { items: ModelRc::new(VecModel::from(c.to_vec())) })
            .collect();
        ui.invoke_keep_grid();
        ui.set_grid_rows(ModelRc::new(VecModel::from(rows)));
    } else {
        let mut rows = Vec::new();
        for m in msgs.iter().rev() {
            let when = state::short_time(m.ts);
            for a in &m.attachments {
                let (full, _) = media::register(a);
                match (tab, a.kind.as_str()) {
                    (1, "file") | (1, "audio") => rows.push(ListRow {
                        key: full.into(),
                        url: SharedString::new(),
                        icon: if a.kind == "audio" { "🎤".into() } else { "📎".into() },
                        title: if a.filename.is_empty() { "File".into() } else { a.filename.clone().into() },
                        sub: [when.clone(), media::human_size(a.size), media::duration(a.duration_ms)]
                            .into_iter()
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(" · ")
                            .into(),
                    }),
                    (2, "link") => rows.push(ListRow {
                        key: SharedString::new(),
                        url: a.url.clone().into(),
                        icon: "🔗".into(),
                        title: if a.title.is_empty() { a.url.clone().into() } else { a.title.clone().into() },
                        sub: format!("{} · {}", media::domain(&a.url), when).into(),
                    }),
                    _ => {}
                }
            }
            if tab == 2 {
                // Plain links typed in messages.
                for word in m.raw.split_whitespace() {
                    if word.starts_with("https://") || word.starts_with("http://") {
                        rows.push(ListRow {
                            key: SharedString::new(),
                            url: word.to_string().into(),
                            icon: "🔗".into(),
                            title: word.to_string().into(),
                            sub: format!("{} · {}", media::domain(word), when).into(),
                        });
                    }
                }
            }
        }
        ui.invoke_keep_grid();
        ui.set_list_rows(ModelRc::new(VecModel::from(rows)));
    }
}

/// Fills the link card for a message: Facebook's metadata if it has some, else a fetched page
/// preview, else just the domain (and asks for a preview of the page).
fn fill_card(item: &mut MsgItem, st: &State, fb: Option<&core::Attachment>, url: &str, load: bool) {
    let domain = media::domain(url);
    let meaningful = |t: &str| !t.is_empty() && t != domain && t != url && t.trim_start_matches("www.") != domain;
    let card = match fb {
        Some(a) if meaningful(&a.title) || !a.preview_ref.is_empty() => Some(a.clone()),
        _ => st.previews.get(url).map(|(c, _)| c.clone()),
    };
    if card.is_none() && load && !st.preview_failed.contains(url) {
        media::request_preview(url);
    }
    item.has_card = true;
    item.card_url = url.into();
    item.card_domain = domain.clone().into();
    if let Some(c) = card {
        if meaningful(&c.title) {
            item.card_title = media::breakable(&media::truncate_chars(&c.title, 100)).into();
        }
        if meaningful(&c.filename) && c.filename != c.title {
            item.card_desc = media::breakable(&media::truncate_chars(&c.filename, 160)).into();
        }
        if !c.preview_ref.is_empty() {
            item.card_img_space = true;
            let (_, prev) = media::register(&c);
            if let Some(img) = media::thumb(&prev, load) {
                item.card_img = img;
                item.has_card_img = true;
            }
        }
    }
}

thread_local! {
    /// (chat id, first message id, last message id, count) as last shown.
    static LAST_VIEW: std::cell::RefCell<(String, String, String, usize)> = std::cell::RefCell::new(Default::default());
}

// ---- Playback (video in the viewer, voice messages inline) ----

struct Playing {
    key: String,
    video: bool,
    handle: player::Handle,
    pos: f64,
    duration: f64,
    playing: bool,
    shown: bool,
}

thread_local! {
    static PLAY: std::cell::RefCell<Option<Playing>> = std::cell::RefCell::new(None);
    static UI: std::cell::RefCell<Option<slint::Weak<AppWindow>>> = std::cell::RefCell::new(None);
    static VOLUME: std::cell::Cell<(f32, bool)> = std::cell::Cell::new((1.0, false));
}

/// (position s, duration s, playing) of a voice message, if it's the one loaded in the player.
fn voice_state(key: &str) -> Option<(f64, f64, bool)> {
    PLAY.with(|p| p.borrow().as_ref().filter(|p| p.key == key && !p.video).map(|p| (p.pos, p.duration, p.playing)))
}

fn stop_playback() {
    PLAY.with(|p| {
        if let Some(old) = p.borrow_mut().take() {
            old.handle.send(player::Cmd::Stop);
        }
    });
}

fn effective_volume() -> f32 {
    let (v, muted) = VOLUME.with(|v| v.get());
    if muted { 0.0 } else { v }
}

fn start_playback(key: String, path: String, video: bool) {
    start_streams(key, path, None, None, None, video);
}

fn start_stream_playback(key: String, video_url: String, audio_url: Option<String>, user_agent: Option<String>) {
    start_streams(key, video_url, audio_url, user_agent, None, true);
}

fn start_streams(key: String, path: String, audio: Option<String>, ua: Option<String>, headers: Option<String>, video: bool) {
    stop_playback();
    let weak = UI.with(|u| u.borrow().clone());
    let Some(weak) = weak else { return };
    let k = key.clone();
    let handle = player::play_streams(path, audio, ua, headers, video, effective_volume(), move |u| {
        let (weak, k) = (weak.clone(), k.clone());
        let _ = slint::invoke_from_event_loop(move || on_player_update(&weak, &k, u));
    });
    PLAY.with(|p| *p.borrow_mut() = Some(Playing { key, video, handle, pos: 0.0, duration: 0.0, playing: true, shown: false }));
}

fn on_player_update(weak: &slint::Weak<AppWindow>, key: &str, u: player::Update) {
    let Some(ui) = weak.upgrade() else { return };
    let (current, video) = PLAY.with(|p| p.borrow().as_ref().map(|p| (p.key == key, p.video)).unwrap_or((false, false)));
    if !current {
        return;
    }
    match u {
        player::Update::Frame(buf) => {
            if ui.get_viewer_open() && ui.get_viewer_video() {
                ui.set_viewer_img(slint::Image::from_rgba8(buf));
                ui.set_viewer_has_img(true);
                // First frame of this playback: clear "Loading…" / "Trying another way…".
                let first = PLAY.with(|p| p.borrow_mut().as_mut().map_or(false, |p| !std::mem::replace(&mut p.shown, true)));
                if first {
                    ui.set_viewer_caption(SharedString::new());
                }
            }
        }
        player::Update::Buffering(on) => {
            if video && ui.get_viewer_open() {
                ui.set_viewer_buffering(on);
            }
        }
        player::Update::Progress { pos, duration, playing } => {
            PLAY.with(|p| {
                if let Some(p) = p.borrow_mut().as_mut() {
                    p.pos = pos;
                    p.duration = duration;
                    p.playing = playing;
                }
            });
            if video {
                ui.set_viewer_playing(playing);
                ui.set_viewer_pos(if duration > 0.0 { (pos / duration) as f32 } else { 0.0 });
                ui.set_viewer_time(format!("{} / {}", player::fmt_time(pos), player::fmt_time(duration)).into());
            } else {
                media::refresh_now();
            }
        }
        player::Update::Ended => {
            if !video {
                PLAY.with(|p| {
                    if let Some(p) = p.borrow_mut().as_mut() {
                        p.playing = false;
                        p.pos = 0.0;
                    }
                });
                media::refresh_now();
            }
        }
        player::Update::Failed(e) => {
            eprintln!("playback failed: {e}");
            stop_playback();
            if let Some(url) = key.strip_prefix("vlink:") {
                vlink_failed(&ui, url, &e);
            } else if video {
                // Can't decode it here: hand it to the default app instead.
                ui.set_viewer_caption(format!("Can't play this here ({e}), opening it in the default app…").into());
                media::open_external(key);
            } else {
                media::open_external(key);
            }
        }
    }
}

fn toggle_voice(key: &str) {
    let same = PLAY.with(|p| p.borrow().as_ref().map_or(false, |p| p.key == key && !p.video));
    if same {
        PLAY.with(|p| {
            if let Some(p) = p.borrow_mut().as_mut() {
                p.playing = !p.playing;
                p.handle.send(player::Cmd::TogglePause);
            }
        });
        media::refresh_now();
    } else {
        media::play_when_ready(key, false);
    }
}

fn show_video(ui: &AppWindow, key: &str) {
    stop_playback();
    VIEW.with(|v| *v.borrow_mut() = ViewState { images: vec![], index: 0, key: key.to_string() });
    ui.set_viewer_video(true);
    ui.set_viewer_has_img(false);
    ui.set_viewer_playing(false);
    ui.set_viewer_pos(0.0);
    ui.set_viewer_time("".into());
    ui.set_viewer_caption("Loading video…".into());
    ui.set_viewer_external_label("Open in default app".into());
    ui.set_viewer_open(true);
    media::play_when_ready(key, true);
}

// ---- Attachments to send (staging strip) ----

struct Staged {
    id: u64,
    path: std::path::PathBuf,
    name: String,
    img: Option<slint::Image>,
    status: String,
    too_large: bool,
    /// Set while a video is being converted before sending (removing the item cancels it).
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

thread_local! {
    static STAGED: std::cell::RefCell<Vec<Staged>> = std::cell::RefCell::new(Vec::new());
    static NEXT_STAGED: std::cell::Cell<u64> = std::cell::Cell::new(1);
}

const MAX_SEND: u64 = 100 * 1024 * 1024;

fn update_staged(ui: &AppWindow) {
    let items: Vec<StagedItem> = STAGED.with(|s| {
        s.borrow()
            .iter()
            .map(|x| StagedItem {
                name: x.name.clone().into(),
                has_img: x.img.is_some(),
                img: x.img.clone().unwrap_or_default(),
                status: x.status.clone().into(),
            })
            .collect()
    });
    ui.set_staged(ModelRc::new(VecModel::from(items)));
}

fn stage_paths(ui: &AppWindow, paths: Vec<std::path::PathBuf>) {
    for path in paths {
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if !meta.is_file() {
            continue;
        }
        let id = NEXT_STAGED.with(|n| {
            let v = n.get();
            n.set(v + 1);
            v
        });
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // Videos are converted before sending, so only other files are limited by their size here.
        let too_large = meta.len() > MAX_SEND && !vidprep::is_video(&path);
        let status = if too_large { "Too large (max 100 MB)".to_string() } else { String::new() };
        let is_image = matches!(
            path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
            Some("jpg" | "jpeg" | "png" | "gif" | "webp")
        );
        STAGED.with(|s| s.borrow_mut().push(Staged { id, path: path.clone(), name, img: None, status, too_large, cancel: None }));
        if is_image && !too_large {
            let weak = ui.as_weak();
            std::thread::spawn(move || {
                let Ok(img) = image::open(&path) else { return };
                let rgba = img.thumbnail(256, 160).to_rgba8();
                let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    STAGED.with(|s| {
                        if let Some(x) = s.borrow_mut().iter_mut().find(|x| x.id == id) {
                            x.img = Some(slint::Image::from_rgba8(buf));
                        }
                    });
                    update_staged(&ui);
                });
            });
        }
    }
    update_staged(ui);
}

/// Paste: files copied in Finder/Explorer, or image data (saved to a temporary PNG).
fn paste_files(ui: &AppWindow) -> bool {
    let paths = clipboard_paths();
    if paths.is_empty() {
        return false;
    }
    stage_paths(ui, paths);
    true
}

/// Files copied in Finder/Explorer, or image data saved to a temporary PNG.
pub fn clipboard_paths() -> Vec<std::path::PathBuf> {
    let Ok(mut cb) = arboard::Clipboard::new() else { return vec![] };
    if let Ok(files) = cb.get().file_list() {
        if !files.is_empty() {
            return files;
        }
    }
    if let Ok(img) = cb.get_image() {
        let Some(buf) = image::RgbaImage::from_raw(img.width as u32, img.height as u32, img.bytes.into_owned()) else { return vec![] };
        let dir = std::env::temp_dir().join("courier-paste");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("pasted-{}.png", chrono::Local::now().format("%Y%m%d-%H%M%S%3f")));
        if buf.save(&path).is_ok() {
            return vec![path];
        }
    }
    vec![]
}

/// Sends the staged files (the text goes along as the first file's caption). Returns false if
/// there was nothing staged.
fn send_staged(ui: &AppWindow, tid: i64, text: &str) -> bool {
    let jobs: Vec<(u64, String, std::sync::Arc<std::sync::atomic::AtomicBool>)> = STAGED.with(|s| {
        s.borrow_mut()
            .iter_mut()
            .filter(|x| !x.too_large && x.status != "Sending…" && x.cancel.is_none())
            .map(|x| {
                x.status = "Sending…".into();
                let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                if vidprep::is_video(&x.path) {
                    x.cancel = Some(cancel.clone());
                }
                (x.id, x.path.to_string_lossy().into_owned(), cancel)
            })
            .collect()
    });
    if jobs.is_empty() {
        return false;
    }
    update_staged(ui);
    let weak = ui.as_weak();
    let caption = text.to_string();
    std::thread::spawn(move || {
        for (i, (id, path, cancel)) in jobs.into_iter().enumerate() {
            let cap = if i == 0 { caption.as_str() } else { "" };
            let w2 = weak.clone();
            let mut progress = move |f: f32| {
                let status = if f >= 1.0 { "Sending…".to_string() } else { format!("Converting video… {:.0}%", f * 100.0) };
                let _ = w2.upgrade_in_event_loop(move |ui| {
                    STAGED.with(|s| {
                        if let Some(x) = s.borrow_mut().iter_mut().find(|x| x.id == id) {
                            x.status = status;
                        }
                    });
                    update_staged(&ui);
                });
            };
            let result = core::send_file_with(&[tid], &path, cap, &mut progress, &cancel).into_iter().next().unwrap_or(Ok(()));
            let _ = weak.upgrade_in_event_loop(move |ui| {
                STAGED.with(|s| {
                    let mut s = s.borrow_mut();
                    match result {
                        Ok(()) => s.retain(|x| x.id != id),
                        Err(e) => {
                            if let Some(x) = s.iter_mut().find(|x| x.id == id) {
                                x.status = format!("Not sent: {e}");
                                x.cancel = None;
                            }
                        }
                    }
                });
                update_staged(&ui);
            });
        }
    });
    true
}

thread_local! {
    static MSG_MODEL: std::rc::Rc<VecModel<MsgItem>> = std::rc::Rc::new(VecModel::default());
}

/// Updates the conversation model in place (insert/append/set_row_data) instead of replacing it,
/// so rows aren't rebuilt and the scroll position isn't disturbed.
fn apply_messages(ui: &AppWindow, new: Vec<MsgItem>, opened: bool) {
    use slint::Model;
    MSG_MODEL.with(|model| {
        if ui.get_messages().row_count() != model.row_count() || opened {
            // First use (or a different chat): hand the persistent model to the UI.
            model.set_vec(new);
            ui.set_messages(ModelRc::from(model.clone()));
            return;
        }
        let old_ids: Vec<SharedString> = (0..model.row_count()).filter_map(|i| model.row_data(i)).map(|r| r.row_id).collect();
        let new_ids: Vec<&SharedString> = new.iter().map(|r| &r.row_id).collect();
        // Common prefix/suffix by row id; replace only the middle.
        let mut pre = 0;
        while pre < old_ids.len() && pre < new_ids.len() && &old_ids[pre] == new_ids[pre] {
            pre += 1;
        }
        let mut suf = 0;
        while suf < old_ids.len() - pre && suf < new_ids.len() - pre && &old_ids[old_ids.len() - 1 - suf] == new_ids[new_ids.len() - 1 - suf] {
            suf += 1;
        }
        // Rows kept at both ends: update only those whose content changed.
        for i in 0..pre {
            if model.row_data(i).as_ref() != Some(&new[i]) {
                model.set_row_data(i, new[i].clone());
            }
        }
        let old_mid = old_ids.len() - pre - suf;
        let new_mid = new.len() - pre - suf;
        for _ in 0..old_mid {
            model.remove(pre);
        }
        for k in 0..new_mid {
            model.insert(pre + k, new[pre + k].clone());
        }
        for j in 0..suf {
            let ni = new.len() - suf + j;
            let oi = pre + new_mid + j;
            if model.row_data(oi).as_ref() != Some(&new[ni]) {
                model.set_row_data(oi, new[ni].clone());
            }
        }
    });
}

// ---- Avatars, reactions, replies ----

/// Decoded avatar for a picture URL (downloads it through the media cache on first use).

fn reaction_chips(st: &State, msg_id: &str) -> Vec<ReactChip> {
    let Some(map) = st.reactions.get(msg_id) else { return vec![] };
    let mut chips: Vec<ReactChip> = Vec::new();
    for (actor, emoji) in map {
        let mine = *actor == st.self_id;
        if let Some(c) = chips.iter_mut().find(|c| c.emoji.as_str() == emoji) {
            c.count += 1;
            c.mine |= mine;
        } else {
            chips.push(ReactChip { emoji: emoji.clone().into(), count: 1, mine });
        }
    }
    chips
}

thread_local! {
    static VIEW_FRAC: std::cell::Cell<f32> = std::cell::Cell::new(1.0);
    static VIEW_TIMER: std::cell::RefCell<Option<slint::Timer>> = std::cell::RefCell::new(None);
}

struct ReadsCheck {
    last: Option<std::time::Instant>,
    extra: Vec<std::time::Instant>,
    interval: Duration,
    was_focused: bool,
    chat: Option<i64>,
}

thread_local! {
    static READS: std::cell::RefCell<ReadsCheck> = std::cell::RefCell::new(ReadsCheck { last: None, extra: vec![], interval: Duration::from_secs(30), was_focused: false, chat: None });
}

thread_local! {
    static HIGHLIGHT: std::cell::RefCell<Option<(String, std::time::Instant)>> = std::cell::RefCell::new(None);
    static REPLY: std::cell::RefCell<Option<(String, String)>> = std::cell::RefCell::new(None);
}

fn chat_item(st: &State, t: &state::Thread) -> ChatItem {
    let title = st.title(t);
    let (owner, url) = st.chat_avatar_owner(t);
    let avatar = avatar::get(&owner, &url);
    // Group without a picture: combine two members (recent senders first, never ourselves).
    let mut composite = false;
    let (mut a, mut b) = (None, None);
    // (Also when the chat's picture URL is only a fallback that gave no real picture.)
    if t.group && avatar.is_none() {
        let mut members: Vec<String> = Vec::new();
        for m in st.messages(&t.id).iter().rev() {
            if m.sender != st.self_id && !members.contains(&m.sender) {
                members.push(m.sender.clone());
            }
            if members.len() >= 2 {
                break;
            }
        }
        for p in &t.participants {
            if members.len() >= 2 {
                break;
            }
            if *p != st.self_id && !members.contains(p) {
                members.push(p.clone());
            }
        }
        let pic = |id: &String| avatar::get(id, st.avatars.get(id).map_or("", |u| u.as_str()));
        match members.len() {
            0 => {}
            1 => a = pic(&members[0]),
            _ => {
                composite = true;
                a = pic(&members[0]);
                b = pic(&members[1]);
            }
        }
    }
    let (avatar, single) = if !composite && avatar.is_none() && a.is_some() { (a.clone(), true) } else { (avatar, false) };
    let _ = single;
    ChatItem {
        composite,
        a_has: a.is_some(),
        a_img: a.unwrap_or_default(),
        b_has: b.is_some(),
        b_img: b.unwrap_or_default(),
        has_avatar: avatar.is_some(),
        avatar: avatar.unwrap_or_default(),
        id: t.id.clone().into(),
        letter: title.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into(),
        title: title.into(),
        snippet: t.snippet.clone().into(),
        time: state::short_time(t.ts).into(),
        unread: t.unread,
        encrypted: t.e2ee,
        pinned: st.is_pinned(&t.id),
        sep_above: false,
    }
}

/// Scrolls to a loaded message and flashes it. Returns false if it isn't loaded.
fn jump_to_msg(ui: &AppWindow, state: &Arc<Mutex<State>>, id: &str) -> bool {
    use slint::Model;
    let model = ui.get_messages();
    let n = model.row_count();
    let Some(row) = (0..n).filter_map(|i| model.row_data(i)).find(|r| r.msg_id == id).map(|r| r.row_id) else { return false };
    HIGHLIGHT.with(|h| *h.borrow_mut() = Some((id.to_string(), std::time::Instant::now())));
    ui.set_pinned(false);
    refresh(ui, &state.lock().unwrap(), false);
    // The row measures its own position after layout and scrolls there (see Bubble.located).
    ui.set_jump_row(row.clone());
    let weak = ui.as_weak();
    // Re-check once things in between have settled.
    slint::Timer::single_shot(Duration::from_millis(400), move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_jump_row(row);
        }
    });
    let (weak, state) = (ui.as_weak(), state.clone());
    slint::Timer::single_shot(Duration::from_millis(2100), move || {
        if let Some(ui) = weak.upgrade() {
            refresh(&ui, &state.lock().unwrap(), false);
        }
    });
    true
}

/// The replied-to message isn't loaded: load older pages (up to 10) until it is, then jump.
fn find_and_jump(ui: &AppWindow, state: &Arc<Mutex<State>>, id: String, tries: u32) {
    if jump_to_msg(ui, state, &id) {
        let mut st = state.lock().unwrap();
        if st.status.starts_with("Finding message") {
            st.status.clear();
        }
        return;
    }
    if tries >= 10 {
        let mut st = state.lock().unwrap();
        st.status = "Couldn't find that message in the last 10 pages.".into();
        refresh(ui, &st, false);
        return;
    }
    {
        let mut st = state.lock().unwrap();
        st.status = "Finding message…".into();
        st.request_older();
        refresh(ui, &st, false);
    }
    let (weak, state) = (ui.as_weak(), state.clone());
    slint::Timer::single_shot(Duration::from_millis(1500), move || {
        if let Some(ui) = weak.upgrade() {
            find_and_jump(&ui, &state, id, tries + 1);
        }
    });
}

thread_local! {
    /// In-chat search: matching message ids (newest first) and the current one.
    static SEARCH: std::cell::RefCell<(Vec<String>, usize)> = std::cell::RefCell::new((vec![], 0));
}

fn fold(s: &str) -> String {
    s.to_lowercase()
}

fn search_show(ui: &AppWindow, state: &Arc<Mutex<State>>) {
    let (ids, idx) = SEARCH.with(|s| s.borrow().clone());
    if ids.is_empty() {
        ui.set_search_status("No matches".into());
        return;
    }
    ui.set_search_status(format!("{} of {}", idx + 1, ids.len()).into());
    jump_to_msg(ui, state, &ids[idx]);
}

// ---- Emoji browser ----

#[derive(Clone)]
enum EmojiTarget {
    Reaction(String, String), // message id, its sender
    Input,
}

thread_local! {
    static EMOJI: std::cell::RefCell<(Option<EmojiTarget>, String)> = std::cell::RefCell::new((None, String::new()));
}

fn recent_path() -> PathBuf {
    data_dir().join("recent-emoji.json")
}

fn recent_emoji() -> Vec<String> {
    std::fs::read_to_string(recent_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn remember_emoji(e: &str) {
    let mut r = recent_emoji();
    r.retain(|x| x != e);
    r.insert(0, e.to_string());
    r.truncate(24);
    let _ = std::fs::write(recent_path(), serde_json::to_string(&r).unwrap_or_default());
}

fn tone(i: i32) -> Option<emojis::SkinTone> {
    use emojis::SkinTone::*;
    match i {
        1 => Some(Light),
        2 => Some(MediumLight),
        3 => Some(Medium),
        4 => Some(MediumDark),
        5 => Some(Dark),
        _ => None,
    }
}

fn with_tone(e: &'static emojis::Emoji, t: i32) -> &'static emojis::Emoji {
    match tone(t) {
        Some(st) => e.with_skin_tone(st).unwrap_or(e),
        None => e,
    }
}

/// Rebuilds the emoji grid for the current tab, search text and skin tone.
fn update_emoji(ui: &AppWindow) {
    use emojis::Group::*;
    let query = EMOJI.with(|e| e.borrow().1.to_lowercase());
    let t = ui.get_emoji_tone();
    let list: Vec<String> = if !query.is_empty() {
        emojis::iter()
            .filter(|e| e.skin_tone().map_or(true, |s| s == emojis::SkinTone::Default))
            .filter(|e| e.name().contains(&query) || e.shortcodes().any(|c| c.contains(&query)))
            .map(|e| with_tone(e, t).as_str().to_string())
            .collect()
    } else {
        let groups: &[emojis::Group] = match ui.get_emoji_tab() {
            0 => &[],
            1 => &[SmileysAndEmotion, PeopleAndBody],
            2 => &[AnimalsAndNature],
            3 => &[FoodAndDrink],
            4 => &[Activities],
            5 => &[TravelAndPlaces],
            6 => &[Objects],
            7 => &[Symbols],
            _ => &[Flags],
        };
        if groups.is_empty() {
            recent_emoji()
        } else {
            groups
                .iter()
                .flat_map(|g| g.emojis())
                .filter(|e| e.skin_tone().map_or(true, |s| s == emojis::SkinTone::Default))
                .map(|e| with_tone(e, t).as_str().to_string())
                .collect()
        }
    };
    ui.set_emoji_count(list.len() as i32);
    let rows: Vec<EmojiRow> = list
        .chunks(8)
        .map(|c| EmojiRow { items: ModelRc::new(VecModel::from(c.iter().map(|x| SharedString::from(x.as_str())).collect::<Vec<_>>())) })
        .collect();
    ui.set_emoji_rows(ModelRc::new(VecModel::from(rows)));
}

fn open_emoji(ui: &AppWindow, target: EmojiTarget) {
    EMOJI.with(|e| *e.borrow_mut() = (Some(target), String::new()));
    ui.set_emoji_sel(0);
    if recent_emoji().is_empty() && ui.get_emoji_tab() == 0 {
        ui.set_emoji_tab(1);
    }
    update_emoji(ui);
    ui.set_emoji_open(true);
}

// ---- Video links (YouTube, Facebook, TikTok) ----

fn video_part(st: &State, url: &str, source: &str, vertical: bool, load: bool, base: &MsgItem, fb: Option<&core::Attachment>) -> MsgItem {
    // Facebook's own share data (thumbnail, title) first; fetched metadata adds the duration.
    let fetched = st.previews.get(url).map(|(c, _)| c.clone()).filter(|c| c.kind == "video");
    let shared = fb.filter(|a| !a.preview_ref.is_empty() || !a.title.is_empty()).map(|a| core::Attachment { kind: "video".into(), ..a.clone() });
    let info = match (fetched, shared) {
        (Some(mut f), Some(s)) => {
            if f.preview_ref.is_empty() {
                f.preview_ref = s.preview_ref.clone();
            }
            if f.title.is_empty() {
                f.title = s.title.clone();
            }
            Some(f)
        }
        (f, s) => f.or(s),
    };
    if !st.previews.contains_key(url) && load && !st.preview_failed.contains(url) {
        media::request_video_info(url);
    }
    if load {
        // Resolve the stream ahead of time (at most 2 at once in the core), so a click plays at once.
        media::prefetch_stream(url);
    }
    // Box size from the URL type, so it's fixed before metadata arrives.
    let (w, h) = if vertical { (9, 16) } else { (16, 9) };
    let (iw, ih) = media::fit(w, h, 280.0);
    let mut item = MsgItem { kind: "vlink".into(), url: url.into(), img_w: iw, img_h: ih, ..base.clone() };
    let mut sub = source.to_string();
    if let Some(c) = info {
        item.title = media::truncate_chars(&c.title, 90).into();
        if c.duration_ms > 0 {
            item.icon = media::duration(c.duration_ms).into();
        }
        if !c.preview_ref.is_empty() {
            let (_, key) = media::register(&c);
            if let Some(img) = media::thumb(&key, load) {
                item.img = img;
                item.has_img = true;
            }
        }
    } else if st.preview_failed.contains(url) {
        sub.push_str(" · preview unavailable");
    }
    if media::video_cached(url) {
        sub.push_str(" · ✓ Ready");
    }
    item.sub = sub.into();
    item
}

thread_local! {
    /// The video link currently open in the viewer (for "Open in browser").
    static VLINK: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
}

fn show_vlink(ui: &AppWindow, url: &str) {
    stop_playback();
    VLINK.with(|v| *v.borrow_mut() = Some(url.to_string()));
    VIEW.with(|v| *v.borrow_mut() = ViewState { images: vec![], index: 0, key: format!("vlink:{url}") });
    ui.set_viewer_video(true);
    ui.set_viewer_has_img(false);
    ui.set_viewer_playing(false);
    ui.set_viewer_pos(0.0);
    ui.set_viewer_time("".into());
    ui.set_viewer_caption("Loading video…".into());
    ui.set_viewer_external_label("Open in browser".into());
    ui.set_viewer_open(true);
    // Downloaded already (prefetched or watched before): play the file, no buffering.
    if let Some(path) = core::cached_video(url) {
        start_streams(format!("vlink:{url}"), path, None, None, None, true);
        return;
    }
    // Keep a copy while you watch, so watching again or seeking back is instant.
    core::video_download(url, true);
    // If this link needed the second way before, go straight to it.
    let alt = NEEDS_ALT.with(|n| n.borrow().contains(url));
    VLINK_ALT.with(|a| a.set(alt));
    core::video_stream(url, alt);
}

thread_local! {
    /// Whether the open video link already had its second try (other YouTube clients).
    static VLINK_ALT: std::cell::Cell<bool> = std::cell::Cell::new(false);
    static NEEDS_ALT: std::cell::RefCell<std::collections::HashSet<String>> = std::cell::RefCell::new(Default::default());
}

/// The stream was refused (often 403): ask yt-dlp once more with other clients, then give up
/// and open the browser.
fn vlink_failed(ui: &AppWindow, url: &str, why: &str) {
    eprintln!("video link playback failed: {why}");
    if !VLINK_ALT.with(|a| a.replace(true)) {
        NEEDS_ALT.with(|n| n.borrow_mut().insert(url.to_string()));
        ui.set_viewer_caption("Trying another way to stream this video…".into());
        core::video_stream(url, true);
        return;
    }
    ui.set_viewer_caption("Couldn't stream this video here, opened it in your browser".into());
    media::open_link(url);
}

/// yt-dlp answered: play the stream in the viewer, or fall back to the browser.
fn on_video_stream(ui: &AppWindow, ev: core::Event) {
    let current = VLINK.with(|v| v.borrow().clone());
    if current.as_deref() != Some(ev.msg_id.as_str()) || !ui.get_viewer_open() {
        return;
    }
    if !ev.error.is_empty() || ev.text.is_empty() {
        let why = if ev.error.is_empty() { "no stream".to_string() } else { ev.error.clone() };
        vlink_failed(ui, &ev.msg_id, &why);
        return;
    }
    let audio = if ev.name.is_empty() { None } else { Some(ev.name.clone()) };
    let ua = if ev.sender_id.is_empty() { None } else { Some(ev.sender_id.clone()) };
    let headers = if ev.reply_text.is_empty() { None } else { Some(ev.reply_text.clone()) };
    start_streams(format!("vlink:{}", ev.msg_id), ev.text, audio, ua, headers, true);
}

/// A video sent as an attachment: play the cached file, or stream it (plain CDN) while caching,
/// or download + decrypt then play (encrypted).
fn play_video_attachment(ui: &AppWindow, key: &str) {
    let Some(item) = media::item(key) else { return };
    if let Some(path) = media::path(key) {
        touch(&path);
        show_video(ui, key);
        return;
    }
    if let Some(url) = item.ref_.strip_prefix("url:") {
        stop_playback();
        VIEW.with(|v| *v.borrow_mut() = ViewState { images: vec![], index: 0, key: key.to_string() });
        ui.set_viewer_video(true);
        ui.set_viewer_has_img(false);
        ui.set_viewer_caption("Loading video…".into());
        ui.set_viewer_external_label("Open in default app".into());
        ui.set_viewer_open(true);
        start_streams(key.to_string(), url.to_string(), None, None, None, true);
        media::request_video(key);
    } else {
        show_video(ui, key);
    }
}

/// Marks a cached file as just used (the video cache deletes files ~30 min after last use).
fn touch(path: &str) {
    if let Ok(f) = std::fs::OpenOptions::new().append(true).open(path) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
}

/// Starts background downloads for videos in new unread messages.
fn handle_prefetch(prefetch: Vec<state::Prefetch>) {
    for p in prefetch {
        match p {
            state::Prefetch::Attachment(a) => {
                let (full, _) = media::register(&a);
                if !full.is_empty() {
                    eprintln!("prefetch: video attachment from a new unread message");
                    media::request_video(&full);
                }
            }
            state::Prefetch::Link(url) => {
                eprintln!("prefetch: video link from a new unread message");
                core::video_download(&url, false);
            }
        }
    }
}

fn copy_text(t: &str) {
    // Long words carry invisible break points for wrapping; don't copy those.
    let clean: String = t.chars().filter(|c| *c != '\u{200B}').collect();
    if let Ok(mut cb) = arboard::Clipboard::new() {
        let _ = cb.set_text(clean);
    }
}

/// Copies a downloaded image to the clipboard as image data (pastes into other apps).
fn copy_image(ui: &AppWindow, key: &str) {
    let note = |ui: &AppWindow, t: &str| {
        if ui.get_viewer_open() {
            ui.set_viewer_caption(t.into());
        } else {
            ui.set_status(t.into());
        }
    };
    let Some(path) = media::path(key) else {
        media::full(key);
        note(ui, "The image is still loading — try again in a moment.");
        return;
    };
    let result = image::open(&path).map_err(|e| e.to_string()).and_then(|img| {
        let rgba = img.to_rgba8();
        let data = arboard::ImageData { width: rgba.width() as usize, height: rgba.height() as usize, bytes: std::borrow::Cow::Owned(rgba.into_raw()) };
        arboard::Clipboard::new().and_then(|mut cb| cb.set_image(data)).map_err(|e| e.to_string())
    });
    match result {
        Ok(()) => note(ui, "Image copied"),
        Err(e) => note(ui, &format!("Couldn't copy the image: {e}")),
    }
}

/// The first short-video link (YouTube Short, Facebook reel, TikTok) in a message.
fn short_video_link(m: &state::Msg) -> Option<String> {
    media::find_links(&m.raw)
        .into_iter()
        .map(|l| l.2)
        .chain(m.attachments.iter().filter(|a| a.kind == "link").map(|a| a.url.clone()))
        .chain(m.attachments.iter().filter(|a| a.kind == "link" && a.mime == "video/reel").map(|a| a.url.clone()))
        .find(|u| media::video_link(u).map_or(false, |v| v.1) || u.contains("/reel/"))
        .map(|u| media::unwrap_fb(&u))
}

#[derive(Default)]
struct ForwardState {
    msg: Option<state::Msg>,
    targets: Vec<String>,
    query: String,
    as_video: bool,
}

thread_local! {
    static FORWARD: std::cell::RefCell<ForwardState> = std::cell::RefCell::new(ForwardState::default());
    /// Media waiting to download before it can be forwarded: key -> chat ids.
    static PENDING_MEDIA: std::cell::RefCell<std::collections::HashMap<String, Vec<i64>>> = Default::default();
    /// Video links being prepared for sending: link -> (chat ids, original message text).
    static PENDING_VIDEO: std::cell::RefCell<std::collections::HashMap<String, (Vec<i64>, String)>> = Default::default();
    static STATE_REF: std::cell::RefCell<Option<Arc<Mutex<State>>>> = std::cell::RefCell::new(None);
}

fn wire_message_actions(ui: &AppWindow, state: Arc<Mutex<State>>) {
    STATE_REF.with(|s| *s.borrow_mut() = Some(state.clone()));
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_message_action(move |action, msg_id, key| {
            let Some(ui) = weak.upgrade() else { return };
            let tid = state.lock().unwrap().current.clone();
            if let Some(tid) = tid {
                message_action_in(&ui, &state, &tid, &action, &msg_id, &key);
            }
        });
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_open_menu(move |ctx, msg_id, key, x, y| {
            let Some(ui) = weak.upgrade() else { return };
            let items = menu_items(&ui, &state, &ctx, &msg_id, &key);
            if items.is_empty() {
                return;
            }
            MENU.with(|m| *m.borrow_mut() = (ctx.to_string(), msg_id.to_string(), key.to_string()));
            ui.set_menu_items(ModelRc::new(VecModel::from(items)));
            ui.set_menu_x(x);
            ui.set_menu_y(y);
            ui.set_menu_sel(-1);
            ui.set_menu_open(true);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_menu_pick(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let (ctx, msg_id, key) = MENU.with(|m| m.borrow().clone());
            if ctx == "chat" {
                if let Some(state) = STATE_REF.with(|s| s.borrow().clone()) {
                    if id == "pin-chat" || id == "unpin-chat" {
                        let mut st = state.lock().unwrap();
                        st.pinned.retain(|p| p != msg_id.as_str());
                        if id == "pin-chat" {
                            st.pinned.push(msg_id.to_string());
                        }
                        save_pins(&st);
                        refresh(&ui, &st, false);
                        return;
                    }
                    let st = state.lock().unwrap();
                    match id.as_str() {
                        "pop-out" => heads::pin(&msg_id, &st),
                        "close-head" => heads::close_head_pub(&msg_id),
                        "unpin-head" => heads::unpin(&msg_id, &st),
                        _ => {}
                    }
                }
                return;
            }
            if ctx == "viewer" {
                match id.as_str() {
                    "copy" => ui.invoke_viewer_copy(),
                    "save" => ui.invoke_viewer_save(),
                    "external" => ui.invoke_viewer_external(),
                    "forward" => ui.invoke_viewer_forward(),
                    "show" => ui.invoke_viewer_show_in_chat(),
                    _ => {}
                }
                return;
            }
            ui.invoke_message_action(id, msg_id.into(), key.into());
            if !ui.get_forward_open() && !ui.get_viewer_open() {
                ui.invoke_focus_input();
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_chat_drag_begin(move |i| {
            if let Some(ui) = weak.upgrade() {
                DRAG_START.with(|d| d.set(CURSOR_Y.with(|c| c.get())));
                ui.set_chat_drag_dy(0.0);
                ui.set_chat_drag_from(i);
            }
        });
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_chat_reorder(move |id, dy| {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = state.lock().unwrap();
            let Some(i) = st.pinned.iter().position(|p| *p == id.as_str()) else { return };
            // Rows are 68 px; stays within the pinned section (dropping below doesn't unpin).
            let steps = (dy / 68.0).round() as i64;
            let to = (i as i64 + steps).clamp(0, st.pinned.len() as i64 - 1) as usize;
            if to != i {
                let item = st.pinned.remove(i);
                st.pinned.insert(to, item);
                save_pins(&st);
            }
            refresh(&ui, &st, false);
        });
    }
    {
        let state = state.clone();
        ui.on_pop_out_head(move || {
            let id = state.lock().unwrap().current.clone();
            if let Some(id) = id {
                if heads::has_head(&id) {
                    heads::close_head_pub(&id);
                } else {
                    heads::pin(&id, &state.lock().unwrap());
                }
            }
        });
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        let p = heads::prefs();
        ui.set_heads_mode(p.mode as i32);
        ui.set_heads_hide_front(p.hide_in_front);
        {
            let state = state.clone();
            ui.on_heads_recover(move |reset| {
                let st = state.lock().unwrap();
                heads::recover(reset, &st);
            });
        }
        ui.on_heads_settings(move |mode, hide| {
            if let Some(ui) = weak.upgrade() {
                ui.set_heads_mode(mode);
                ui.set_heads_hide_front(hide);
            }
            let st = state.lock().unwrap();
            heads::set_prefs(heads::Prefs { mode: mode as u8, hide_in_front: hide }, &st);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_viewer_copy(move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_viewer_video() {
                    copy_frame(&ui);
                } else {
                    copy_image(&ui, &viewer_key());
                }
            }
        });
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_viewer_forward(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(msg) = viewer_message(&state) {
                stop_playback();
                ui.set_viewer_open(false);
                open_forward(&ui, &state, msg, false);
            }
        });
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_viewer_show_in_chat(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(msg) = viewer_message(&state) {
                stop_playback();
                ui.set_viewer_open(false);
                ui.invoke_viewer_closed();
                find_and_jump(&ui, &state, msg.id, 0);
            }
        });
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_forward_search(move |q| {
            FORWARD.with(|f| f.borrow_mut().query = q.to_string());
            if let Some(ui) = weak.upgrade() {
                update_forward(&ui, &state.lock().unwrap());
            }
        });
    }
    {
        let (weak, state) = (ui.as_weak(), state.clone());
        ui.on_forward_toggle(move |id| {
            FORWARD.with(|f| {
                let mut f = f.borrow_mut();
                if let Some(i) = f.targets.iter().position(|t| *t == id.as_str()) {
                    f.targets.remove(i);
                } else {
                    f.targets.push(id.to_string());
                }
            });
            if let Some(ui) = weak.upgrade() {
                update_forward(&ui, &state.lock().unwrap());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_forward_send(move || {
            if let Some(ui) = weak.upgrade() {
                forward_send(&ui, false);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_forward_long_choice(move |video| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_forward_ask_long(false);
            let pending = PENDING_VIDEO.with(|p| {
                let mut p = p.borrow_mut();
                let k = p.keys().next().cloned();
                k.and_then(|k| p.remove(&k).map(|v| (k, v)))
            });
            if let Some((link, (tids, text))) = pending {
                if video {
                    start_video_send(&ui, link, tids, text, true);
                } else {
                    send_texts(&ui, tids, text);
                    ui.set_forward_open(false);
                }
            }
        });
    }
}

fn open_forward(ui: &AppWindow, state: &Arc<Mutex<State>>, msg: state::Msg, as_video: bool) {
    FORWARD.with(|f| *f.borrow_mut() = ForwardState { msg: Some(msg), targets: vec![], query: String::new(), as_video });
    ui.set_forward_status(SharedString::new());
    ui.set_forward_ask_long(false);
    update_forward(ui, &state.lock().unwrap());
    ui.set_forward_open(true);
}

fn update_forward(ui: &AppWindow, st: &State) {
    let (query, targets) = FORWARD.with(|f| {
        let f = f.borrow();
        (f.query.to_lowercase(), f.targets.clone())
    });
    let rows: Vec<ForwardRow> = st
        .sorted_threads()
        .into_iter()
        .filter(|t| query.is_empty() || st.title(t).to_lowercase().contains(&query))
        .take(60)
        .map(|t| {
            let title = st.title(t);
            let (owner, url) = st.chat_avatar_owner(t);
            let img = avatar::get(&owner, &url);
            ForwardRow {
                id: t.id.clone().into(),
                letter: title.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into(),
                title: title.into(),
                has_img: img.is_some(),
                img: img.unwrap_or_default(),
                selected: targets.contains(&t.id),
            }
        })
        .collect();
    ui.set_forward_rows(ModelRc::new(VecModel::from(rows)));
    ui.set_forward_count(targets.len() as i32);
}

/// Sends the picked message to the picked chats: text as text, media re-sent as files, and a
/// short-video link as a downloaded video (falls back to the link).
fn forward_send(ui: &AppWindow, _force: bool) {
    let (msg, targets) = FORWARD.with(|f| {
        let f = f.borrow();
        (f.msg.clone(), f.targets.clone())
    });
    let Some(msg) = msg else { return };
    let tids: Vec<i64> = targets.iter().filter_map(|t| t.parse().ok()).collect();
    if tids.is_empty() {
        return;
    }
    if let Some(link) = short_video_link(&msg) {
        start_video_send(ui, link, tids, msg.raw.clone(), false);
        return;
    }
    let media: Vec<&core::Attachment> = msg.attachments.iter().filter(|a| matches!(a.kind.as_str(), "image" | "video" | "gif" | "file" | "audio" | "sticker") && !a.r#ref.is_empty()).collect();
    for a in &media {
        let (full, _) = media::register(a);
        if full.is_empty() {
            continue;
        }
        if let Some(path) = media::path(&full) {
            send_files(ui, tids.clone(), path);
        } else {
            PENDING_MEDIA.with(|p| p.borrow_mut().entry(full.clone()).or_default().extend(tids.iter().copied()));
            ui.set_forward_status("Downloading…".into());
            if matches!(a.kind.as_str(), "video" | "gif") {
                media::request_video(&full);
            } else {
                media::full(&full);
            }
        }
    }
    let text = msg.raw.trim().to_string();
    if !text.is_empty() {
        send_texts(ui, tids.clone(), text);
    }
    if PENDING_MEDIA.with(|p| p.borrow().is_empty()) {
        ui.set_forward_open(false);
        ui.set_status(format!("Forwarded to {} chat{}", tids.len(), if tids.len() == 1 { "" } else { "s" }).into());
    }
}

fn send_texts(ui: &AppWindow, tids: Vec<i64>, text: String) {
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let mut failed = 0;
        for tid in &tids {
            if core::send_text(*tid, &text).is_err() {
                failed += 1;
            }
        }
        if failed > 0 {
            let _ = weak.upgrade_in_event_loop(move |ui| ui.set_status(format!("Couldn't send to {failed} chat(s)").into()));
        }
    });
}

fn send_files(ui: &AppWindow, tids: Vec<i64>, path: String) {
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let w2 = weak.clone();
        let mut progress = move |f: f32| {
            if f < 1.0 {
                let msg = format!("Converting video… {:.0}%", f * 100.0);
                let _ = w2.upgrade_in_event_loop(move |ui| ui.set_status(msg.into()));
            }
        };
        let results = core::send_file_with(&tids, &path, "", &mut progress, &std::sync::atomic::AtomicBool::new(false));
        let failed = results.iter().filter(|r| r.is_err()).count();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_status(if failed > 0 { format!("Couldn't send to {failed} chat(s)") } else { "Sent".to_string() }.into());
        });
    });
}

fn start_video_send(ui: &AppWindow, link: String, tids: Vec<i64>, text: String, force: bool) {
    PENDING_VIDEO.with(|p| p.borrow_mut().insert(link.clone(), (tids, text)));
    let msg = "Downloading video…";
    ui.set_forward_status(msg.into());
    ui.set_status(msg.into());
    if !core::video_for_send(&link, force) {
        ui.set_status("Not connected yet — try again in a moment.".into());
    }
}

fn on_send_video(ui: &AppWindow, ev: core::Event) {
    let link = ev.msg_id.clone();
    if ev.error == "too_long" {
        // Over 3 minutes: ask (in the picker when it's open; otherwise send the link).
        if ui.get_forward_open() {
            ui.set_forward_ask_long(true);
            ui.set_forward_status(SharedString::new());
            return;
        }
        if let Some((tids, text)) = PENDING_VIDEO.with(|p| p.borrow_mut().remove(&link)) {
            ui.set_status("That video is over 3 minutes — sent the link instead.".into());
            send_texts(ui, tids, text);
        }
        return;
    }
    let Some((tids, text)) = PENDING_VIDEO.with(|p| p.borrow_mut().remove(&link)) else { return };
    ui.set_forward_open(false);
    if !ev.error.is_empty() || ev.text.is_empty() {
        let why = if ev.error == "too_large" { "it's over 100 MB" } else { "the download failed" };
        ui.set_status(format!("Couldn't send it as a video ({why}) — sent the link instead.").into());
        send_texts(ui, tids, text);
        return;
    }
    ui.set_status("Sending video…".into());
    send_files(ui, tids, ev.text);
}

fn on_media_for_forward(ui: &AppWindow, key: &str, path: &str, error: &str) {
    let Some(tids) = PENDING_MEDIA.with(|p| p.borrow_mut().remove(key)) else { return };
    if !error.is_empty() || path.is_empty() {
        ui.set_status("Couldn't download that file to forward it.".into());
    } else {
        send_files(ui, tids, path.to_string());
    }
    if PENDING_MEDIA.with(|p| p.borrow().is_empty()) {
        ui.set_forward_open(false);
    }
}

/// The message the viewer's current item belongs to (open chat).
fn viewer_message(state: &Arc<Mutex<State>>) -> Option<state::Msg> {
    let key = viewer_key();
    let st = state.lock().unwrap();
    let cur = st.current.clone()?;
    let link = key.strip_prefix("vlink:").map(|s| s.to_string());
    st.messages(&cur)
        .iter()
        .rev()
        .find(|m| match &link {
            Some(l) => m.raw.contains(l.as_str()) || m.attachments.iter().any(|a| media::unwrap_fb(&a.url) == *l),
            None => m.attachments.iter().any(|a| {
                let (full, prev) = media::register(a);
                full == key || prev == key
            }),
        })
        .cloned()
}

/// Copies the video frame on screen.
fn copy_frame(ui: &AppWindow) {
    let Some(buf) = ui.get_viewer_img().to_rgba8() else {
        ui.set_viewer_caption("No frame to copy yet".into());
        return;
    };
    let data = arboard::ImageData { width: buf.width() as usize, height: buf.height() as usize, bytes: std::borrow::Cow::Owned(buf.as_bytes().to_vec()) };
    match arboard::Clipboard::new().and_then(|mut cb| cb.set_image(data)) {
        Ok(()) => ui.set_viewer_caption("Frame copied".into()),
        Err(e) => ui.set_viewer_caption(format!("Couldn't copy the frame: {e}").into()),
    }
}

thread_local! {
    /// What the open menu is for: context ("bubble"/"viewer"), message id, media key.
    static MENU: std::cell::RefCell<(String, String, String)> = Default::default();
}

fn message_link(m: &state::Msg) -> Option<String> {
    media::find_links(&m.raw)
        .into_iter()
        .map(|l| l.2)
        .chain(m.attachments.iter().filter(|a| a.kind == "link" && !a.url.is_empty()).map(|a| a.url.clone()))
        .next()
        .map(|u| media::unwrap_fb(&u))
}

/// Builds the menu for a message bubble or the viewer's current item.
fn menu_items(ui: &AppWindow, state: &Arc<Mutex<State>>, ctx: &str, msg_id: &str, key: &str) -> Vec<MenuEntry> {
    let e = |id: &str, label: &str, icon: &str| MenuEntry { id: id.into(), label: label.into(), icon: icon.into() };
    if ctx == "chat" {
        let pinned = state.lock().unwrap().is_pinned(msg_id);
        let mut v = vec![if pinned { e("unpin-chat", "Unpin chat", "pin") } else { e("pin-chat", "Pin chat", "pin") }];
        if !heads::has_head(msg_id) {
            v.push(e("pop-out", "Pop out as head", "head"));
        } else {
            v.push(e("close-head", "Close head", "close"));
            if heads::is_pinned(msg_id) {
                v.push(e("unpin-head", "Let head close when read", "head"));
            }
        }
        return v;
    }
    if ctx == "viewer" {
        let video = ui.get_viewer_video();
        return vec![
            e("copy", if video { "Copy current frame" } else { "Copy image" }, "copy"),
            e("save", "Save…", "save"),
            e("external", ui.get_viewer_external_label().as_str(), "external"),
            e("forward", "Forward…", "forward"),
            e("show", "Show in chat", "chat"),
        ];
    }
    let tid = state.lock().unwrap().current.clone().unwrap_or_default();
    bubble_menu_items(state, &tid, msg_id, key)
}

/// Menu for a message bubble in a given chat (main window or a chat-head mini chat).
pub fn bubble_menu_items(state: &Arc<Mutex<State>>, tid: &str, msg_id: &str, key: &str) -> Vec<MenuEntry> {
    let e = |id: &str, label: &str, icon: &str| MenuEntry { id: id.into(), label: label.into(), icon: icon.into() };
    let msg = state.lock().unwrap().messages(tid).iter().find(|m| m.id == msg_id).cloned();
    let Some(msg) = msg else { return vec![] };
    let kind = media::item(key).map(|i| i.kind.clone()).unwrap_or_default();
    let mut v = Vec::new();
    if !msg.raw.trim().is_empty() {
        v.push(e("copy-message", "Copy message", "copy"));
    }
    if kind == "image" {
        v.push(e("copy-image", "Copy image", "copy"));
    }
    if !key.is_empty() && !key.starts_with("vlink:") && !kind.is_empty() {
        v.push(e("save", "Save…", "save"));
    }
    if message_link(&msg).is_some() {
        v.push(e("copy-link", "Copy link", "copy"));
        v.push(e("open-link", "Open in browser", "external"));
    }
    v.push(e("forward", "Forward…", "forward"));
    if short_video_link(&msg).is_some() {
        v.push(e("send-as-video", "Send as video here", "play"));
    }
    v
}

/// The conversation rows (bubbles, quotes, read heads…) for a chat. Used by the main window and
/// the chat-head mini chat. `view_frac` says where the view is (images load near it).
fn build_rows(st: &State, cur: &state::Thread, all: &[state::Msg], view_frac: f32) -> Vec<MsgItem> {
    let mut prev_sender = String::new();
    let mut msgs: Vec<MsgItem> = Vec::with_capacity(all.len());
    // Images load for rows near the view (and always for the newest 50); rows far away show
    // their reserved box only, so their decoded images can be released.
    // Read heads (Messenger's rule): each other person appears once, under the newest message
    // they've read or sent (they've always "read" their own), whoever sent it. Encrypted times
    // are whole seconds, hence the slack.
    let mut heads: std::collections::HashMap<usize, Vec<String>> = Default::default();
    {
        let mut marks: std::collections::HashMap<String, i64> = st.seen.get(&cur.id).cloned().unwrap_or_default();
        for m in all.iter() {
            if !m.from_me && m.sender != st.self_id && !m.sender.is_empty() {
                let e = marks.entry(m.sender.clone()).or_insert(0);
                *e = (*e).max(m.ts);
            }
        }
        let mut people: Vec<(String, i64)> = marks.into_iter().filter(|(p, _)| *p != st.self_id).collect();
        people.sort_by(|a, b| b.1.cmp(&a.1));
        for (p, wm) in people {
            if let Some(i) = all.iter().rposition(|m| m.ts <= wm + 999) {
                heads.entry(i).or_default().push(p);
            }
        }
    }
    let recent_from = all.len().saturating_sub(50);
    let center = (view_frac * all.len() as f32) as usize;
    let near = |i: usize| i >= recent_from || (i + 40 >= center && i <= center + 40);
    for (i, m) in all.iter().enumerate() {
        let mut show = cur.group && !m.from_me && m.sender != prev_sender;
        prev_sender = m.sender.clone();
        let sender_name = st.contact_name(&m.sender);
        let base = MsgItem {
            letter: sender_name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into(),
            sender: sender_name.into(),
            from_me: m.from_me,
            time: state::short_time(m.ts).into(),
            kind: "text".into(),
            msg_id: m.id.clone().into(),
            sender_id: m.sender.clone().into(),
            avatar_space: cur.group && !m.from_me,
            highlight: HIGHLIGHT.with(|h| h.borrow().as_ref().map_or(false, |(id, at)| *id == m.id && at.elapsed() < Duration::from_secs(2))),
            ..Default::default()
        };
        let mut base = base;
        base.short_video = short_video_link(m).is_some();
        let load = near(i);
        let mut parts = message_parts(m, load, &base);
        // One link card per message: Facebook's own link attachment first, else the first URL in the text.
        let link_att = m.attachments.iter().find(|a| a.kind == "link");
        let card_url = link_att
            .map(|a| a.url.clone())
            .filter(|u| !u.is_empty())
            .or_else(|| media::find_links(&m.raw).into_iter().next().map(|l| l.2));
        let only_links = !m.attachments.is_empty() && m.attachments.iter().all(|a| a.kind == "link");
        if !m.raw.is_empty() || card_url.is_some() || parts.is_empty() {
            let mut text = if m.attachments.is_empty() { m.text.clone() } else if only_links || !parts.is_empty() { m.raw.clone() } else { m.text.clone() };
            // A shared link with no text of its own: show the address itself (the card follows).
            if text.trim().is_empty() {
                if let Some(u) = &card_url {
                    text = media::unwrap_fb(u);
                }
            }
            // Never an empty bubble.
            if text.trim().is_empty() && card_url.is_none() && parts.is_empty() {
                let kinds: Vec<&str> = m.attachments.iter().map(|a| a.kind.as_str()).collect();
                eprintln!("render: message with nothing to show (attachments {kinds:?})");
                text = if let Some(a) = m.attachments.iter().find(|a| !a.title.is_empty()) { a.title.clone() } else { "Unsupported message".into() };
            }
            let mut item = MsgItem { text: media::breakable(&text).into(), ..base.clone() };
            if let Some((rich, links)) = media::linkify(&text) {
                item.rich = rich;
                item.links = ModelRc::new(VecModel::from(links.into_iter().map(SharedString::from).collect::<Vec<_>>()));
            }
            let mut vpart = None;
            if let Some(url) = card_url {
                let hinted = link_att.filter(|a| a.mime == "video/reel" || a.mime == "video/fb").map(|a| if a.mime == "video/reel" { ("Facebook Reel", true) } else { ("Facebook video", false) });
                if let Some((source, vertical)) = media::video_link(&url).or(hinted) {
                    let url = media::unwrap_fb(&url);
                    // Shown like a sent video: thumbnail with ▶, source and title under it.
                    vpart = Some(video_part(st, &url, source, vertical, load, &base, link_att));
                    if text.trim() == url.trim() || media::find_links(&text).len() == 1 && text.trim().len() == url.trim().len() {
                        item.text = SharedString::new();
                    }
                } else {
                    fill_card(&mut item, st, link_att, &media::unwrap_fb(&url), load);
                }
            }
            if !item.text.is_empty() || vpart.is_none() {
                parts.push(item);
            }
            if let Some(v) = vpart {
                parts.push(v);
            }
        }
        let nparts = parts.len();
        let chips = reaction_chips(st, &m.id);
        for (pi, mut p) in parts.into_iter().enumerate() {
            p.show_sender = show;
            if pi == 0 {
                // Avatar next to the first bubble of a run from the same person (groups).
                p.show_avatar = show && p.avatar_space;
                if p.show_avatar {
                    if let Some(img) = avatar::get(&m.sender, st.avatars.get(&m.sender).map_or("", |u| u.as_str())) {
                        p.avatar = img;
                        p.has_avatar = true;
                    }
                }
                if !m.reply_to.is_empty() {
                    p.has_reply = true;
                    p.reply_id = m.reply_to.clone().into();
                    p.reply_sender = if m.reply_sender.is_empty() { "Reply".into() } else if m.reply_sender == st.self_id { "You".into() } else { st.contact_name(&m.reply_sender).into() };
                    let orig = st.messages(&cur.id).iter().find(|o| o.id == m.reply_to);
                    let media_att = orig.and_then(|o| o.attachments.iter().find(|a| matches!(a.kind.as_str(), "image" | "video" | "gif" | "sticker")));
                    let mut snip = if !m.reply_text.is_empty() { m.reply_text.clone() } else { st.snippet_of(&cur.id, &m.reply_to).unwrap_or_else(|| "earlier message".into()) };
                    if let Some(a) = media_att {
                        // Short label ("Photo") unless there's a caption, plus a thumbnail.
                        if orig.map_or(true, |o| o.raw.trim().is_empty()) {
                            snip = match a.kind.as_str() { "video" => "Video", "gif" => "GIF", "sticker" => "Sticker", _ => "Photo" }.into();
                        }
                        let (full, prev) = media::register(a);
                        let img = if !prev.is_empty() { media::thumb(&prev, true) } else { media::cached_thumb(&full) };
                        if let Some(img) = img {
                            p.reply_img = img;
                            p.reply_has_img = true;
                            p.reply_video = a.kind == "video";
                        }
                    }
                    p.reply_text = media::truncate_chars(&snip, 90).into();
                }
            }
            if pi + 1 == nparts && !chips.is_empty() {
                p.reactions = ModelRc::new(VecModel::from(chips.clone()));
                p.has_reactions = true;
                let total: i32 = chips.iter().map(|c| c.count).sum();
                let faces: String = chips.iter().take(3).map(|c| c.emoji.to_string()).collect();
                p.react_summary = if total > 1 { format!("{faces} {total}") } else { faces }.into();
                let reactors: Vec<ReactorItem> = st
                    .reactions
                    .get(&m.id)
                    .map(|map| {
                        map.iter()
                            .map(|(actor, e)| ReactorItem { name: st.contact_name(actor).into(), emoji: e.clone().into(), mine: *actor == st.self_id })
                            .collect()
                    })
                    .unwrap_or_default();
                p.reactors = ModelRc::new(VecModel::from(reactors));
            }
            if pi + 1 == nparts {
                if let Some(people) = heads.get(&i) {
                    let items: Vec<HeadItem> = people
                        .iter()
                        .take(5)
                        .map(|pid| {
                            let name = st.contact_name(pid);
                            let img = avatar::get(pid, st.avatars.get(pid).map_or("", |u| u.as_str()));
                            HeadItem {
                                letter: name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into(),
                                name: name.into(),
                                has_img: img.is_some(),
                                img: img.unwrap_or_default(),
                            }
                        })
                        .collect();
                    p.has_heads = true;
                    p.heads_more = people.len().saturating_sub(5) as i32;
                    p.heads = ModelRc::new(VecModel::from(items));
                }
            }
            show = false;
            p.row_id = format!("{}#{}#{}", m.id, m.ts, pi).into();
            if p.has_reply {
                // The quote is its own row above the bubble, sized to its own content (so the
                // bubble keeps its own width and the hover icons sit right beside it).
                let mut q = p.clone();
                q.kind = "quote".into();
                q.row_id = format!("{}#{}#q", m.id, m.ts).into();
                q.show_avatar = false;
                q.has_reactions = false;
                q.has_heads = false;
                p.has_reply = false;
                p.show_sender = false;
                msgs.push(q);
            }
            msgs.push(p);
        }
    }
    msgs
}

pub fn message_action_in(ui: &AppWindow, state: &Arc<Mutex<State>>, tid: &str, action: &str, msg_id: &str, key: &str) {
    {
            let msg = state.lock().unwrap().messages(tid).iter().find(|m| m.id == msg_id).cloned();
            let Some(msg) = msg else { return };
            match action {
                "copy-message" => copy_text(&msg.raw),
                "copy-link" => {
                    if let Some(l) = message_link(&msg) {
                        copy_text(&l);
                    }
                }
                "open-link" => {
                    if let Some(l) = message_link(&msg) {
                        media::open_link(&l);
                    }
                }
                "save" => {
                    if let Err(e) = media::save_as(key) {
                        ui.set_status(format!("Not saved: {e}").into());
                    }
                }
                "copy-image" => copy_image(ui, key),
                "forward" => open_forward(ui, state, msg, false),
                "send-as-video" => {
                    if let (Ok(tid), Some(link)) = (tid.parse::<i64>(), short_video_link(&msg)) {
                        start_video_send(ui, link, vec![tid], msg.raw.clone(), false);
                    }
                }
                _ => {}
            }
        }
}

thread_local! {
    static PINS_PATH: std::cell::RefCell<PathBuf> = std::cell::RefCell::new(PathBuf::new());
}

fn save_pins(st: &State) {
    let path = PINS_PATH.with(|p| p.borrow().clone());
    if !path.as_os_str().is_empty() {
        if let Ok(j) = serde_json::to_vec_pretty(&st.pinned) {
            let _ = std::fs::write(path, j);
        }
    }
}

thread_local! {
    static CURSOR_Y: std::cell::Cell<f32> = const { std::cell::Cell::new(0.0) };
    static DRAG_START: std::cell::Cell<f32> = const { std::cell::Cell::new(0.0) };
}

/// Ends a pinned-chat drag: commit the landing spot, or (cancel / far outside) put it back.
fn finish_chat_drag(ui: &AppWindow, cancel: bool) {
    use slint::Model;
    let from = ui.get_chat_drag_from();
    let pc = ui.get_pinned_count().max(1);
    let dy = ui.get_chat_drag_dy();
    ui.set_chat_drag_from(-1);
    ui.set_chat_drag_dy(0.0);
    if from < 0 {
        return;
    }
    let min = -(from as f32) * 68.0;
    let max = (pc - 1 - from) as f32 * 68.0;
    let outside = dy < min - 68.0 || dy > max + 68.0;
    let applied = dy.clamp(min, max);
    let to = from + (applied / 68.0).round() as i32;
    let id = ui.get_chats().row_data(from as usize).map(|c| c.id);
    if std::env::var_os("COURIER_TEST_PINDRAG").is_some() {
        eprintln!("test: finish from {from} dy {dy} pinned {pc} to {to} outside {outside} cancel {cancel} id {:?}", id);
    }
    match id {
        Some(id) if !cancel && !outside && to != from => ui.invoke_chat_reorder(id, (to - from) as f32 * 68.0),
        _ => {
            // Nothing moves: just let the list catch up with anything that came in meanwhile.
            if let Some(state) = STATE_REF.with(|s| s.borrow().clone()) {
                refresh(ui, &state.lock().unwrap(), false);
            }
        }
    }
}
