//! Safe wrapper around the Go protocol core's C interface.
use serde::{Deserialize, Serialize};
use std::ffi::{c_char, c_int, CStr, CString};

extern "C" {
    fn courier_start(cfg: *const c_char) -> c_int;
    fn courier_last_error() -> *mut c_char;
    fn courier_next_event(timeout_ms: c_int) -> *mut c_char;
    fn courier_free(p: *mut c_char);
    fn courier_stop();
    fn courier_send_text(thread_id: i64, text: *const c_char) -> c_int;
    fn courier_mark_read(thread_id: i64, ts_ms: i64) -> c_int;
    fn courier_refresh_reads(thread_id: i64) -> c_int;
    fn courier_video_for_send(link: *const c_char, force: c_int) -> c_int;
    fn courier_fetch_history(thread_id: i64, ref_ts_ms: i64, ref_msg_id: *const c_char) -> c_int;
    fn courier_restore_history(pin: *const c_char) -> c_int;
    fn courier_download_media(req_json: *const c_char) -> c_int;
    fn courier_fetch_preview(url: *const c_char) -> c_int;
    fn courier_video_info(url: *const c_char) -> c_int;
    fn courier_video_stream(url: *const c_char, alt: c_int) -> c_int;
    fn courier_video_prefetch(url: *const c_char) -> c_int;
    fn courier_cached_video(url: *const c_char) -> *mut c_char;
    fn courier_video_download(url: *const c_char, force: c_int) -> c_int;
    fn courier_send_file(thread_id: i64, path: *const c_char, caption: *const c_char) -> c_int;
    fn courier_send_video(thread_id: i64, path: *const c_char, caption: *const c_char, width: c_int, height: c_int, seconds: f64, thumb: *const c_char) -> c_int;
    fn courier_send_text_reply(thread_id: i64, text: *const c_char, reply_id: *const c_char, reply_sender: *const c_char) -> c_int;
    fn courier_send_reaction(thread_id: i64, msg_id: *const c_char, target_sender: *const c_char, emoji: *const c_char) -> c_int;
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct Event {
    #[serde(rename = "type")]
    pub kind: String,
    pub thread_id: String,
    pub name: String,
    pub sender_id: String,
    pub text: String,
    pub ts_ms: i64,
    pub from_me: bool,
    pub e2ee: bool,
    pub initial: bool,
    pub error: String,
    pub msg_id: String,
    /// Our own sends: the offline threading id that ties the bubble shown at once ("otid:<id>") to
    /// the message Facebook stores.
    pub otid: String,
    pub unread: bool,
    pub group: bool,
    pub muted_until_ms: i64,
    pub attachments: Vec<Attachment>,
    /// For "history" events: pin_needed, wrong_pin, locked, unavailable, no_backup, restored, error.
    pub state: String,
    pub attempts: i64,
    /// For "thread" events: Facebook's read watermark for the chat.
    pub read_ts_ms: i64,
    /// Profile or chat picture URL ("contact", "thread", "thread_image" events).
    pub avatar: String,
    /// Replies: the message this one answers.
    pub reply_to: String,
    pub reply_sender: String,
    pub reply_text: String,
}

#[derive(Debug, Deserialize, Serialize, Default, Clone)]
#[serde(default)]
pub struct Attachment {
    pub kind: String,
    pub preview: String,
    pub url: String,
    pub mime: String,
    pub filename: String,
    pub title: String,
    pub w: i64,
    pub h: i64,
    pub size: i64,
    pub duration_ms: i64,
    #[serde(rename = "ref")]
    pub r#ref: String,
    pub preview_ref: String,
}

fn take(p: *mut c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    unsafe { courier_free(p) };
    Some(s)
}

pub fn start(config_json: &str) -> Result<(), String> {
    let c = CString::new(config_json).map_err(|e| e.to_string())?;
    if unsafe { courier_start(c.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(take(unsafe { courier_last_error() }).unwrap_or_default())
    }
}

/// Waits up to `timeout_ms` for the next event from the core.
pub fn next_event(timeout_ms: i32) -> Option<Event> {
    let raw = take(unsafe { courier_next_event(timeout_ms) })?;
    serde_json::from_str(&raw).ok()
}

pub fn stop() {
    unsafe { courier_stop() }
}

/// Sends a text message. Blocks until Facebook acknowledges it, so call it off the UI thread.
pub fn send_text(thread_id: i64, text: &str) -> Result<(), String> {
    let c = CString::new(text).map_err(|e| e.to_string())?;
    if unsafe { courier_send_text(thread_id, c.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(take(unsafe { courier_last_error() }).unwrap_or_default())
    }
}

/// Asks Facebook again for other people's read positions in this chat ("seen" events, then a
/// "reads_checked" event).
pub fn refresh_reads(thread_id: i64) -> bool {
    unsafe { courier_refresh_reads(thread_id) == 0 }
}

pub fn mark_read(thread_id: i64, ts_ms: i64) {
    unsafe { courier_mark_read(thread_id, ts_ms) };
}

/// Requests older messages; they arrive later as normal message events.
pub fn fetch_history(thread_id: i64, ref_ts_ms: i64, ref_msg_id: &str) {
    let c = CString::new(ref_msg_id).unwrap_or_default();
    unsafe { courier_fetch_history(thread_id, ref_ts_ms, c.as_ptr()) };
}

/// Starts restoring encrypted history with the Messenger secure-storage PIN. The result arrives
/// later as a "history" event. The PIN is wiped from this process's buffers once handed over.
pub fn restore_history(pin: String) {
    let mut bytes = pin.into_bytes();
    bytes.retain(|b| b.is_ascii_digit());
    let c = CString::new(std::mem::take(&mut bytes)).unwrap_or_default();
    unsafe { courier_restore_history(c.as_ptr()) };
    // Overwrite the C string's buffer before freeing it.
    let raw = c.into_raw();
    unsafe {
        let len = CStr::from_ptr(raw).to_bytes().len();
        std::ptr::write_bytes(raw, 0, len);
        drop(CString::from_raw(raw));
    }
}

/// Starts downloading an attachment into the media cache. The result arrives as a "media" event
/// (msg_id = key, text = file path, or error).
pub fn download_media(key: &str, r#ref: &str, mime: &str, name: &str) {
    download_media_to(key, r#ref, mime, name, "");
}

/// Like download_media; dir "videos" keeps the file in the short-lived video cache (~30 min).
pub fn download_media_to(key: &str, r#ref: &str, mime: &str, name: &str, dir: &str) {
    let req = serde_json::json!({ "key": key, "ref": r#ref, "mime": mime, "name": name, "dir": dir }).to_string();
    if let Ok(c) = CString::new(req) {
        unsafe { courier_download_media(c.as_ptr()) };
    }
}

/// Downloads a profile/chat picture into the avatars folder under the given file name. With
/// refresh, an existing file is re-fetched and replaced only if the picture changed.
/// Returns false if the core isn't running yet (try again later).
pub fn download_avatar(key: &str, r#ref: &str, file: &str, refresh: bool) -> bool {
    let req = serde_json::json!({ "key": key, "ref": r#ref, "mime": "image/jpeg", "name": file, "dir": "avatars", "refresh": refresh }).to_string();
    match CString::new(req) {
        Ok(c) => unsafe { courier_download_media(c.as_ptr()) == 0 },
        Err(_) => false,
    }
}

/// Fetches a page's title/description/image for a link card. Arrives as a "preview" event
/// (msg_id = url, attachments[0] = the card, or error).
pub fn fetch_preview(url: &str) {
    if let Ok(c) = CString::new(url) {
        unsafe { courier_fetch_preview(c.as_ptr()) };
    }
}

/// Uploads and sends one file (blocking; call off the UI thread). Videos are made phone-safe
/// first (see vidprep).
pub fn send_file(thread_id: i64, path: &str, caption: &str) -> Result<(), String> {
    send_file_with(&[thread_id], path, caption, &mut |_| {}, &std::sync::atomic::AtomicBool::new(false)).into_iter().next().unwrap_or(Ok(()))
}

/// Sends one file to each chat (a video is converted once). `progress` gets 0.0–1.0 while a
/// video is converted; `cancel` stops the conversion. One result per chat.
pub fn send_file_with(thread_ids: &[i64], path: &str, caption: &str, progress: &mut dyn FnMut(f32), cancel: &std::sync::atomic::AtomicBool) -> Vec<Result<(), String>> {
    if !crate::vidprep::is_video(std::path::Path::new(path)) {
        return thread_ids.iter().map(|t| send_file_raw(*t, path, caption)).collect();
    }
    match crate::vidprep::prepare(std::path::Path::new(path), progress, cancel) {
        Ok(v) => {
            let out = thread_ids.iter().map(|t| send_video_raw(*t, &v, caption)).collect();
            v.cleanup();
            out
        }
        Err(e) if e == "cancelled" => thread_ids.iter().map(|_| Err(e.clone())).collect(),
        Err(e) if e.starts_with("too long") || e.starts_with("still too large") => thread_ids.iter().map(|_| Err(e.clone())).collect(),
        Err(e) => {
            // Couldn't read or convert it: send the file as it is, as before.
            eprintln!("video: couldn't prepare it ({e}), sending the original");
            thread_ids.iter().map(|t| send_file_raw(*t, path, caption)).collect()
        }
    }
}

fn send_video_raw(thread_id: i64, v: &crate::vidprep::Prepared, caption: &str) -> Result<(), String> {
    let p = CString::new(v.path.to_string_lossy().as_ref()).map_err(|e| e.to_string())?;
    let c = CString::new(caption).map_err(|e| e.to_string())?;
    let t = CString::new(v.thumb.as_ref().map(|t| t.to_string_lossy().into_owned()).unwrap_or_default()).unwrap_or_default();
    if unsafe { courier_send_video(thread_id, p.as_ptr(), c.as_ptr(), v.width as c_int, v.height as c_int, v.seconds, t.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(take(unsafe { courier_last_error() }).unwrap_or_default())
    }
}

fn send_file_raw(thread_id: i64, path: &str, caption: &str) -> Result<(), String> {
    let p = CString::new(path).map_err(|e| e.to_string())?;
    let c = CString::new(caption).map_err(|e| e.to_string())?;
    if unsafe { courier_send_file(thread_id, p.as_ptr(), c.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(take(unsafe { courier_last_error() }).unwrap_or_default())
    }
}

/// Sends a text message as a reply to another message (blocking).
pub fn send_text_reply(thread_id: i64, text: &str, reply_id: &str, reply_sender: &str) -> Result<(), String> {
    let (t, r, s) = (CString::new(text).map_err(|e| e.to_string())?, CString::new(reply_id).unwrap_or_default(), CString::new(reply_sender).unwrap_or_default());
    if unsafe { courier_send_text_reply(thread_id, t.as_ptr(), r.as_ptr(), s.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(take(unsafe { courier_last_error() }).unwrap_or_default())
    }
}

/// Reacts to a message (empty emoji removes our reaction). Blocking.
pub fn send_reaction(thread_id: i64, msg_id: &str, target_sender: &str, emoji: &str) -> Result<(), String> {
    let (m, s, e) = (CString::new(msg_id).unwrap_or_default(), CString::new(target_sender).unwrap_or_default(), CString::new(emoji).unwrap_or_default());
    if unsafe { courier_send_reaction(thread_id, m.as_ptr(), s.as_ptr(), e.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(take(unsafe { courier_last_error() }).unwrap_or_default())
    }
}

/// Asks for a video link's thumbnail/title/duration ("video_info" event, msg_id = url).
pub fn video_info(url: &str) {
    if let Ok(c) = CString::new(url) {
        unsafe { courier_video_info(c.as_ptr()) };
    }
}

/// Asks yt-dlp for a video link's stream ("video_stream" event: text = video URL, name = separate
/// audio URL if any, sender_id = HTTP user agent, or error).
pub fn video_stream(url: &str, alt: bool) {
    if let Ok(c) = CString::new(url) {
        unsafe { courier_video_stream(c.as_ptr(), alt as c_int) };
    }
}

/// Resolves a video link's stream in the background and keeps it until it expires, so a later
/// click starts at once.
pub fn video_prefetch(url: &str) {
    if let Ok(c) = CString::new(url) {
        unsafe { courier_video_prefetch(c.as_ptr()) };
    }
}

/// A fully downloaded file for a video link, if cached (also counts as use).
pub fn cached_video(url: &str) -> Option<String> {
    let c = CString::new(url).ok()?;
    take(unsafe { courier_cached_video(c.as_ptr()) }).filter(|p| !p.is_empty())
}

/// Downloads a video link into the video cache ("video_cached" event when done). Without force,
/// long (>30 min) or large (>500 MB) videos are skipped.
pub fn video_download(url: &str, force: bool) {
    if let Ok(c) = CString::new(url) {
        unsafe { courier_video_download(c.as_ptr(), force as c_int) };
    }
}

/// Prepares a video link as a sendable mp4 (≤720p H.264, ≤100 MB, ≤3 min unless force). Arrives
/// as a "send_video" event (msg_id = link, text = path, or error "too_long"/"too_large"/…).
pub fn video_for_send(link: &str, force: bool) -> bool {
    match CString::new(link) {
        Ok(c) => unsafe { courier_video_for_send(c.as_ptr(), force as c_int) == 0 },
        Err(_) => false,
    }
}
