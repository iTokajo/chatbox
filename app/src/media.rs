//! Media on the UI side: download requests, decoded image cache, the viewer and the media browser.
//!
//! Everything here lives on the UI thread (thread-local); image decoding happens on worker threads
//! and comes back through the Slint event loop.
use crate::core::{self, Attachment};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;

/// Thumbnails are decoded at 2× their largest on-screen size (280 logical px) for sharp HiDPI.
const THUMB_PX: u32 = 560;
const FULL_PX: u32 = 2560;

#[derive(Clone, Default)]
pub struct Item {
    pub kind: String,
    pub ref_: String,
    pub preview_ref: String,
    pub mime: String,
    pub name: String,
}

#[derive(Default)]
struct Media {
    images: HashMap<String, Image>, // "t:<key>" / "f:<key>"
    dims: HashMap<String, (u32, u32)>,
    requested: HashSet<String>,
    paths: HashMap<String, String>,
    failed: HashMap<String, (String, std::time::Instant)>,
    decoding: HashSet<String>,
    want_full: HashSet<String>,
    open_after: HashSet<String>,
    items: HashMap<String, Item>,
    refresher: Option<Rc<dyn Fn()>>,
    play_after: Option<(String, bool)>,
    tick: u64,
    video_ready: HashSet<String>,
    used: HashMap<String, u64>, // image tag -> last use (for releasing least recently used)
    play_hook: Option<Rc<dyn Fn(String, String, bool)>>,
}

thread_local! {
    static M: RefCell<Media> = RefCell::new(Media::default());
}

/// Called with (key, path, video) when a file that should play has been downloaded.
pub fn set_play_hook(f: Rc<dyn Fn(String, String, bool)>) {
    M.with(|m| m.borrow_mut().play_hook = Some(f));
}

/// Plays a file once it's downloaded (now, if it already is).
pub fn play_when_ready(key: &str, video: bool) {
    if let Some(p) = path(key) {
        let hook = M.with(|m| m.borrow().play_hook.clone());
        if let Some(h) = hook {
            h(key.to_string(), p, video);
        }
        return;
    }
    M.with(|m| m.borrow_mut().play_after = Some((key.to_string(), video)));
    if video {
        request_video(key);
    } else {
        request(key);
    }
}

/// Downloads a video attachment into the short-lived video cache.
pub fn request_video(key: &str) {
    let item = M.with(|m| {
        let mut m = m.borrow_mut();
        if m.requested.contains(key) || m.paths.contains_key(key) {
            return None;
        }
        m.requested.insert(key.to_string());
        m.items.get(key).cloned()
    });
    if let Some(it) = item {
        if let Some(path) = it.ref_.strip_prefix("file:") {
            // Already a local file (tests, or a video we just sent).
            let (key, path) = (key.to_string(), path.to_string());
            slint::Timer::single_shot(std::time::Duration::from_millis(1), move || {
                on_downloaded(key.clone(), path.clone(), String::new());
                mark_video_cached(&key, &path);
            });
            return;
        }
        core::download_media_to(key, &it.ref_, &it.mime, &it.name, "videos");
    }
}

/// Thumbnail already decoded for a key (never starts a download).
pub fn cached_thumb(key: &str) -> Option<Image> {
    M.with(|m| m.borrow().images.get(&format!("t:{key}")).cloned())
}

/// Video files known to be fully cached (attachment keys and link URLs).
pub fn video_cached(id: &str) -> bool {
    M.with(|m| m.borrow().video_ready.contains(id))
}

pub fn mark_video_cached(id: &str, path: &str) {
    M.with(|m| {
        let mut m = m.borrow_mut();
        m.video_ready.insert(id.to_string());
        if m.items.contains_key(id) {
            m.paths.insert(id.to_string(), path.to_string());
        }
    });
    first_frame_thumb(id, path);
    refresh_later();
}

/// Videos without a provided thumbnail: use their first frame once the file is here.
pub fn first_frame_thumb(key: &str, path: &str) {
    let needs = M.with(|m| {
        let m = m.borrow();
        let is_video = m.items.get(key).map_or(false, |i| matches!(i.kind.as_str(), "video" | "gif") && i.preview_ref.is_empty());
        is_video && !m.images.contains_key(&format!("t:{key}"))
    });
    if !needs {
        return;
    }
    let (key, path) = (key.to_string(), path.to_string());
    std::thread::spawn(move || {
        if let Some(buf) = crate::player::first_frame(&path, THUMB_PX) {
            let _ = slint::invoke_from_event_loop(move || {
                M.with(|m| {
                    m.borrow_mut().images.insert(format!("t:{key}"), Image::from_rgba8(buf));
                });
                refresh_later();
            });
        }
    });
}

pub fn set_refresher(f: Rc<dyn Fn()>) {
    M.with(|m| m.borrow_mut().refresher = Some(f));
}

/// Asks for a UI refresh (coalesced, next tick).
pub fn refresh_now() {
    refresh_later();
}

fn refresh_later() {
    let f = M.with(|m| m.borrow().refresher.clone());
    if let Some(f) = f {
        // Coalesce: run after the current callback returns.
        slint::Timer::single_shot(std::time::Duration::from_millis(1), move || f());
    }
}

pub fn key_of(r: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    r.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// Registers an attachment so clicks and downloads can find it by key; returns its keys
/// (full, preview). Either may be empty when the attachment can't be downloaded.
pub fn register(a: &Attachment) -> (String, String) {
    let full = if a.r#ref.is_empty() { String::new() } else { key_of(&a.r#ref) };
    let prev = if a.preview_ref.is_empty() { full.clone() } else { key_of(&a.preview_ref) };
    M.with(|m| {
        let mut m = m.borrow_mut();
        if !full.is_empty() {
            m.items.entry(full.clone()).or_insert_with(|| Item {
                kind: a.kind.clone(),
                ref_: a.r#ref.clone(),
                preview_ref: a.preview_ref.clone(),
                mime: a.mime.clone(),
                name: a.filename.clone(),
            });
        }
        if !prev.is_empty() && prev != full {
            m.items.entry(prev.clone()).or_insert_with(|| Item {
                kind: a.kind.clone(),
                ref_: a.preview_ref.clone(),
                preview_ref: a.preview_ref.clone(),
                mime: "image/jpeg".into(),
                name: String::new(),
            });
        }
    });
    (full, prev)
}

fn request(key: &str) {
    let item = M.with(|m| {
        let mut m = m.borrow_mut();
        if m.requested.contains(key) || m.paths.contains_key(key) || blocked(&m, key) {
            return None;
        }
        m.failed.remove(key);
        m.requested.insert(key.to_string());
        m.items.get(key).cloned()
    });
    if let Some(it) = item {
        if let Some(path) = it.ref_.strip_prefix("file:") {
            // A local file (e.g. an encrypted video's inline thumbnail). In the scroll-test demo it
            // "downloads" after a random 1–6 s delay.
            let (key, path) = (key.to_string(), path.to_string());
            let delay = if std::env::var_os("COURIER_DEMO_IMAGES").is_some() { 1000 + (key_of(&key).bytes().map(|b| b as u64).sum::<u64>() % 5000) } else { 0 };
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(delay));
                let _ = slint::invoke_from_event_loop(move || on_downloaded(key, path, String::new()));
            });
            return;
        }
        core::download_media(key, &it.ref_, &it.mime, &it.name);
    }
}

/// Thumbnail for an image key, if decoded; otherwise starts the download/decode and returns None.
pub fn thumb(key: &str, load: bool) -> Option<Image> {
    if key.is_empty() {
        return None;
    }
    if !load {
        // Off-screen rows show their reserved box only; their images can be released.
        return None;
    }
    if let Some(img) = M.with(|m| {
        let mut m = m.borrow_mut();
        m.tick += 1;
        let t = m.tick;
        let tag = format!("t:{key}");
        m.used.insert(tag.clone(), t);
        m.images.get(&tag).cloned()
    }) {
        return Some(img);
    }
    if load {
        if let Some(path) = M.with(|m| m.borrow().paths.get(key).cloned()) {
            decode(key, &path, false);
        } else {
            request(key);
        }
    }
    None
}

/// Decoded pixel size of a key's image, once known.
pub fn dims(key: &str) -> Option<(u32, u32)> {
    M.with(|m| m.borrow().dims.get(key).copied())
}

pub fn failed(key: &str) -> Option<String> {
    M.with(|m| m.borrow().failed.get(key).map(|f| f.0.clone()))
}

/// Whether a failed download should be left alone for now (permanent errors always,
/// temporary ones for a minute) instead of being asked for again on every refresh.
fn blocked(m: &Media, key: &str) -> bool {
    match m.failed.get(key) {
        None => false,
        Some((e, at)) => {
            let permanent = matches!(e.as_str(), "link expired" | "no longer available" | "can't show this image");
            permanent || at.elapsed() < std::time::Duration::from_secs(60)
        }
    }
}

/// Full-size image for the viewer (starts loading it if needed).
pub fn full(key: &str) -> Option<Image> {
    if let Some(img) = M.with(|m| m.borrow().images.get(&format!("f:{key}")).cloned()) {
        return Some(img);
    }
    M.with(|m| m.borrow_mut().want_full.insert(key.to_string()));
    if let Some(path) = M.with(|m| m.borrow().paths.get(key).cloned()) {
        decode(key, &path, true);
    } else {
        request(key);
    }
    None
}

pub fn path(key: &str) -> Option<String> {
    M.with(|m| m.borrow().paths.get(key).cloned())
}

pub fn item(key: &str) -> Option<Item> {
    M.with(|m| m.borrow().items.get(key).cloned())
}

/// Downloads a file (if needed) and opens it in the default app.
pub fn open_external(key: &str) {
    if let Some(p) = path(key) {
        let _ = open::that_detached(p);
        return;
    }
    M.with(|m| m.borrow_mut().open_after.insert(key.to_string()));
    request(key);
    refresh_later();
}

pub fn is_opening(key: &str) -> bool {
    M.with(|m| m.borrow().open_after.contains(key))
}

/// A "media" event from the core: a download finished (path) or failed (error).
pub fn on_downloaded(key: String, path: String, error: String) {
    let (open, thumb_wanted, full_wanted) = M.with(|m| {
        let mut m = m.borrow_mut();
        m.requested.remove(&key);
        if !error.is_empty() {
            m.failed.insert(key.clone(), (error.clone(), std::time::Instant::now()));
            m.open_after.remove(&key);
            return (false, false, false);
        }
        m.paths.insert(key.clone(), path.clone());
        let open = m.open_after.remove(&key);
        let item_kind = m.items.get(&key).map(|i| i.kind.clone()).unwrap_or_default();
        let is_image = matches!(item_kind.as_str(), "image" | "gif" | "sticker" | "link") || m.items.get(&key).map_or(false, |i| i.mime.starts_with("image/"));
        (open, is_image, m.want_full.contains(&key))
    });
    if open {
        let _ = open::that_detached(&path);
    }
    let play = M.with(|m| {
        let mut m = m.borrow_mut();
        match &m.play_after {
            Some((k, v)) if *k == key => {
                let v = *v;
                m.play_after = None;
                m.play_hook.clone().map(|h| (h, v))
            }
            _ => None,
        }
    });
    if let Some((hook, video)) = play {
        hook(key.clone(), path.clone(), video);
    }
    if thumb_wanted {
        decode(&key, &path, false);
    }
    first_frame_thumb(&key, &path);
    if full_wanted {
        decode(&key, &path, true);
    }
    refresh_later();
}

fn decode(key: &str, path: &str, full: bool) {
    let tag = format!("{}:{key}", if full { "f" } else { "t" });
    let start = M.with(|m| {
        let mut m = m.borrow_mut();
        !m.images.contains_key(&tag) && m.decoding.insert(tag.clone())
    });
    if !start {
        return;
    }
    let (key, path) = (key.to_string(), path.to_string());
    std::thread::spawn(move || {
        let max = if full { FULL_PX } else { THUMB_PX };
        let result = image::ImageReader::open(&path)
            .and_then(|r| r.with_guessed_format())
            .map_err(|e| e.to_string())
            .and_then(|r| r.decode().map_err(|e| e.to_string()))
            .map(|img| {
                let (w, h) = (img.width(), img.height());
                let img = if w > max || h > max { img.thumbnail(max, max) } else { img };
                let rgba = img.to_rgba8();
                let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
                (buf, (w, h))
            });
        let _ = slint::invoke_from_event_loop(move || {
            M.with(|m| {
                let mut m = m.borrow_mut();
                m.decoding.remove(&tag);
                match result {
                    Ok((buf, dims)) => {
                        m.tick += 1;
                        let t = m.tick;
                        m.used.insert(tag.clone(), t);
                        m.images.insert(tag, Image::from_rgba8(buf));
                        m.dims.insert(key, dims);
                        // Keep at most ~160 decoded thumbnails; release the least recently used.
                        let thumbs: Vec<(String, u64)> = m.images.keys().filter(|k| k.starts_with("t:")).map(|k| (k.clone(), *m.used.get(k).unwrap_or(&0))).collect();
                        if thumbs.len() > 160 {
                            let mut v = thumbs;
                            v.sort_by_key(|x| x.1);
                            for (k, _) in v.into_iter().take(40) {
                                m.images.remove(&k);
                                m.used.remove(&k);
                            }
                        }
                    }
                    Err(_) => {
                        m.failed.insert(key, ("can't show this image".into(), std::time::Instant::now()));
                    }
                }
            });
            refresh_later();
        });
    });
}

/// Logical size of an inline image: fit within 280×280, keeping the aspect ratio.
pub fn fit(w: i64, h: i64, max: f32) -> (f32, f32) {
    if w <= 0 || h <= 0 {
        return (max * 0.75, max * 0.56);
    }
    let (w, h) = (w as f32, h as f32);
    let s = (max / w).min(max / h);
    ((w * s).max(48.0), (h * s).max(48.0))
}

pub fn human_size(bytes: i64) -> String {
    match bytes {
        b if b <= 0 => String::new(),
        b if b < 1024 => format!("{b} B"),
        b if b < 1024 * 1024 => format!("{:.0} KB", b as f64 / 1024.0),
        b if b < 1024 * 1024 * 1024 => format!("{:.1} MB", b as f64 / 1048576.0),
        b => format!("{:.1} GB", b as f64 / 1073741824.0),
    }
}

pub fn duration(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}

pub fn domain(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    host.trim_start_matches("www.").to_string()
}

/// Opens a web link in the browser (http/https only).
pub fn open_link(url: &str) {
    // Facebook wraps outgoing links in l.facebook.com/l.php?u=<target>; unwrap them.
    let target = if url.contains("l.facebook.com/l.php") || url.contains("lm.facebook.com/l.php") {
        url.split("u=").nth(1).map(|u| u.split('&').next().unwrap_or(u)).map(percent_decode).unwrap_or_else(|| url.to_string())
    } else {
        url.to_string()
    };
    if target.starts_with("https://") || target.starts_with("http://") {
        let _ = open::that_detached(target);
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Asks where to save a downloaded file, then copies it there.
pub fn save_as(key: &str) -> Result<(), String> {
    let Some(src) = path(key) else { return Err("still downloading".into()) };
    let name = item(key).map(|i| i.name).filter(|n| !n.is_empty()).unwrap_or_else(|| {
        let ext = std::path::Path::new(&src).extension().and_then(|e| e.to_str()).unwrap_or("jpg");
        format!("photo.{ext}")
    });
    if let Some(dest) = rfd::FileDialog::new().set_file_name(&name).save_file() {
        std::fs::copy(&src, dest).map_err(|e| e.to_string())?;
    }
    Ok(())
}

const TLDS: &[&str] = &[
    "com", "org", "net", "pl", "io", "dev", "app", "co", "me", "gg", "tv", "edu", "gov", "de", "uk", "eu", "info",
    "ai", "xyz", "fm", "ly", "be", "us", "ca", "fr", "it", "es", "nl", "ch", "at", "se", "no", "cz", "sk", "ua", "ru",
];

/// Finds web links in message text: http(s)://…, www.…, and bare domains with a common TLD.
/// Returns (start, end, href) byte ranges into `text`.
pub fn find_links(text: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    for word in text.split_inclusive(char::is_whitespace) {
        let start = i;
        i += word.len();
        let w = word.trim_end();
        let w = w.trim_start_matches(['(', '"', '\'', '<', '[']);
        let lead = word.len() - word.trim_start_matches(['(', '"', '\'', '<', '[']).len();
        let w = w.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '"', '\'', '>', ']']);
        if w.is_empty() {
            continue;
        }
        let lower = w.to_ascii_lowercase();
        let href = if lower.starts_with("https://") || lower.starts_with("http://") {
            Some(w.to_string())
        } else if lower.starts_with("www.") && w.len() > 4 && w[4..].contains('.') {
            Some(format!("https://{w}"))
        } else {
            let host = lower.split(['/', '?', '#']).next().unwrap_or("");
            let parts: Vec<&str> = host.split('.').collect();
            let ok = parts.len() >= 2
                && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
                && TLDS.contains(parts.last().unwrap())
                && !w.contains('@');
            ok.then(|| format!("https://{w}"))
        };
        if let Some(h) = href {
            out.push((start + lead, start + lead + w.len(), h));
        }
    }
    out
}

/// Inserts invisible break points into very long unbroken runs (long URLs, long words) so
/// bubbles can wrap them instead of growing wider than the window.
pub fn breakable(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    let mut run = 0;
    for c in s.chars() {
        if c.is_whitespace() {
            run = 0;
        } else {
            run += 1;
            if run > 24 && (run % 16 == 0 || matches!(c, '/' | '?' | '&' | '=' | '-' | '_' | '.')) {
                out.push('\u{200B}');
            }
        }
        out.push(c);
    }
    out
}

fn md_escape(s: &str) -> String {
    let s = breakable(s);
    let s = s.as_str();
    let mut out = String::with_capacity(s.len() + 8);
    for line in s.split('\n').enumerate() {
        if line.0 > 0 {
            out.push_str("\\\n");
        }
        for c in line.1.chars() {
            if c.is_ascii_punctuation() {
                out.push('\\');
            }
            out.push(c);
        }
    }
    out
}

/// Message text as markdown with its links made clickable, plus the link targets.
pub fn linkify(text: &str) -> Option<(slint::StyledText, Vec<String>)> {
    let links = find_links(text);
    if links.is_empty() {
        return None;
    }
    let mut md = String::new();
    let mut pos = 0;
    let mut hrefs = Vec::new();
    for (a, b, href) in &links {
        md.push_str(&md_escape(&text[pos..*a]));
        let safe_href: String = href.chars().filter(|c| !c.is_whitespace() && *c != '<' && *c != '>').collect();
        md.push_str(&format!("[{}](<{}>)", md_escape(&text[*a..*b]), safe_href));
        hrefs.push(href.clone());
        pos = *b;
    }
    md.push_str(&md_escape(&text[pos..]));
    slint::StyledText::from_markdown(&md).ok().map(|st| (st, hrefs))
}

thread_local! {
    static PREVIEWS_ASKED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

/// Asks the core for a link's page preview, once per session.
pub fn request_preview(url: &str) {
    if PREVIEWS_ASKED.with(|p| p.borrow_mut().insert(url.to_string())) {
        core::fetch_preview(url);
    }
}

pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect::<String>().trim_end().to_string() + "…"
    }
}

/// Video links shown as playable videos: (source label, vertical by default).
/// Facebook wraps outgoing links in l.facebook.com/l.php?u=…; returns the real target.
pub fn unwrap_fb(url: &str) -> String {
    let low = url.to_ascii_lowercase();
    if low.contains("l.facebook.com/l.php") || low.contains("lm.facebook.com/l.php") {
        if let Some(u) = url.split("u=").nth(1) {
            return percent_decode(u.split('&').next().unwrap_or(u));
        }
    }
    url.to_string()
}

pub fn video_link(url: &str) -> Option<(&'static str, bool)> {
    let url = unwrap_fb(url);
    let u = url.to_ascii_lowercase();
    let host = u.split("://").nth(1).unwrap_or(&u).split('/').next().unwrap_or("").trim_start_matches("www.").trim_start_matches("m.").to_string();
    let path = u.split("://").nth(1).unwrap_or(&u).splitn(2, '/').nth(1).unwrap_or("").to_string();
    match host.as_str() {
        "youtube.com" | "music.youtube.com" => {
            if path.starts_with("shorts/") {
                Some(("YouTube Shorts", true))
            } else if path.starts_with("watch") || path.starts_with("live/") {
                Some(("YouTube", false))
            } else {
                None
            }
        }
        "youtu.be" => Some(("YouTube", false)),
        "facebook.com" | "web.facebook.com" => {
            if path.starts_with("reel/") || path.contains("/reel/") || path.starts_with("reels/") || path.starts_with("share/r/") {
                Some(("Facebook Reel", true))
            } else if path.starts_with("share/v/") {
                Some(("Facebook video", false))
            } else if path.contains("/videos/") || path.starts_with("watch") || path.starts_with("video") {
                Some(("Facebook video", false))
            } else {
                None
            }
        }
        "fb.watch" => Some(("Facebook video", false)),
        "tiktok.com" if path.contains("/video/") => Some(("TikTok", true)),
        "vm.tiktok.com" | "vt.tiktok.com" => Some(("TikTok", true)),
        _ => None,
    }
}

thread_local! {
    static VIDEOS_ASKED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

pub fn request_video_info(url: &str) {
    if VIDEOS_ASKED.with(|p| p.borrow_mut().insert(url.to_string())) {
        core::video_info(url);
    }
}

thread_local! {
    static PREFETCHED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

/// Resolves the stream of a video link that's on screen, once per session.
pub fn prefetch_stream(url: &str) {
    if PREFETCHED.with(|p| p.borrow_mut().insert(url.to_string())) {
        core::video_prefetch(url);
    }
}

/// Makes emoji fully qualified, so they draw as color emoji: characters that are text-style on
/// their own (❤ ☺ ✌ ♥ …) get U+FE0F; stray/duplicate variation selectors are dropped.
pub fn emoji_fix(s: &str) -> String {
    if s.is_ascii() {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().filter(|c| *c != '\u{FE0F}' && *c != '\u{FE0E}').collect();
    let mut out = String::with_capacity(s.len() + 4);
    for (i, &c) in chars.iter().enumerate() {
        out.push(c);
        if (c as u32) < 0xA9 {
            continue;
        }
        let next_is_tone = chars.get(i + 1).map_or(false, |n| ('\u{1F3FB}'..='\u{1F3FF}').contains(n));
        if next_is_tone {
            continue;
        }
        let mut q = String::new();
        q.push(c);
        q.push('\u{FE0F}');
        if emojis::get(&q).map_or(false, |e| e.as_str() == q) {
            out.push('\u{FE0F}');
        }
    }
    out
}

/// The form Messenger itself uses on the wire for a reaction (no variation selector).
pub fn emoji_wire(s: &str) -> String {
    s.chars().filter(|c| *c != '\u{FE0F}').collect()
}
