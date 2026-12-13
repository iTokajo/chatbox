//! Profile and group pictures, kept on disk in their own folder so they show on the very first
//! frame after a restart. A file is named after its owner (contact or chat) and the picture's
//! identity (the CDN file name, not the signed URL, which changes every session), so a re-signed
//! URL never causes a re-download. Files older than a day are re-checked in the background;
//! files not used for 30 days are deleted.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

static DIR: OnceLock<PathBuf> = OnceLock::new();
const PX: u32 = 96;
const RECHECK: Duration = Duration::from_secs(24 * 3600);
const FORGET: Duration = Duration::from_secs(30 * 24 * 3600);

struct Entry {
    file: String,
    img: Image,
}

thread_local! {
    static AV: RefCell<HashMap<String, Entry>> = RefCell::new(HashMap::new());
    static ASKED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

fn safe(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).take(40).collect()
}

/// The picture's identity: the last path segment of the URL (without the signed query).
fn asset(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let mut name = path.rsplit('/').next().unwrap_or(path);
    if name.is_empty() || !url.starts_with("http") {
        name = url;
    }
    let mut h: u64 = 0xcbf29ce484222325;
    for b in name.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn file_name(owner: &str, url: &str) -> String {
    format!("{}-{}.img", safe(owner), asset(url))
}

fn decode(path: &Path) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    // Format from the bytes (the files have no image extension).
    let img = image::load_from_memory(&std::fs::read(path).ok()?).ok()?.thumbnail(PX, PX).to_rgba8();
    Some(SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height()))
}

/// Loads every saved picture (newest per owner), cleans up old ones. Call on the UI thread
/// before the first paint; decoding runs on a few threads.
pub fn init(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    let _ = DIR.set(dir.clone());
    let t0 = std::time::Instant::now();
    let now = SystemTime::now();
    let mut newest: HashMap<String, (SystemTime, String)> = HashMap::new();
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Ok(meta) = e.metadata() else { continue };
        let mtime = meta.modified().unwrap_or(now);
        if name.ends_with(".part") || now.duration_since(mtime).unwrap_or_default() > FORGET {
            let _ = std::fs::remove_file(e.path());
            continue;
        }
        let Some((owner, _)) = name.strip_suffix(".img").and_then(|n| n.rsplit_once('-')) else { continue };
        let owner = owner.to_string();
        match newest.get(&owner) {
            Some((t, old)) if *t >= mtime => {
                let _ = std::fs::remove_file(dir.join(&name));
                let _ = old;
            }
            Some((_, old)) => {
                let _ = std::fs::remove_file(dir.join(old));
                newest.insert(owner, (mtime, name));
            }
            None => {
                newest.insert(owner, (mtime, name));
            }
        }
    }
    let jobs: Vec<(String, String)> = newest.into_iter().map(|(o, (_, f))| (o, f)).collect();
    let chunks: Vec<Vec<(String, String)>> = jobs.chunks((jobs.len() / 4).max(1)).map(|c| c.to_vec()).collect();
    let decoded: Vec<(String, String, SharedPixelBuffer<Rgba8Pixel>)> = std::thread::scope(|s| {
        let hs: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                let dir = &dir;
                s.spawn(move || chunk.into_iter().filter_map(|(o, f)| decode(&dir.join(&f)).map(|b| (o, f, b))).collect::<Vec<_>>())
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });
    let n = decoded.len();
    AV.with(|av| {
        let mut av = av.borrow_mut();
        for (o, f, b) in decoded {
            av.insert(o, Entry { file: f, img: Image::from_rgba8(b) });
        }
    });
    eprintln!("avatars: {n} loaded from disk in {} ms", t0.elapsed().as_millis());
}

/// The picture for an owner (contact id, or "t<thread id>" for a chat picture). Shows the saved
/// one at once; fetches a new one only when the picture itself changed, or re-checks daily.
pub fn get(owner: &str, url: &str) -> Option<Image> {
    if owner.is_empty() {
        return None;
    }
    let Some(dir) = DIR.get() else { return None };
    let current = AV.with(|av| av.borrow().get(owner).map(|e| (e.file.clone(), e.img.clone())));
    if url.is_empty() {
        return current.map(|c| c.1);
    }
    // Facebook-relative "media_fallback" paths answer 400 even with the session: don't ask. The
    // real picture URL arrives when the chat is opened, and is then kept on disk.
    if !url.starts_with("http") {
        return current.map(|c| c.1);
    }
    let want = file_name(owner, url);
    let path = dir.join(&want);
    match &current {
        Some((file, img)) if *file == want => {
            let stale = std::fs::metadata(&path).and_then(|m| m.modified()).map_or(true, |t| SystemTime::now().duration_since(t).unwrap_or_default() > RECHECK);
            if stale {
                fetch(owner, url, &want, true);
            }
            return Some(img.clone());
        }
        _ => {}
    }
    if path.exists() {
        if let Some(b) = decode(&path) {
            let img = Image::from_rgba8(b);
            AV.with(|av| av.borrow_mut().insert(owner.to_string(), Entry { file: want, img: img.clone() }));
            return Some(img);
        }
    }
    fetch(owner, url, &want, false);
    current.map(|c| c.1)
}

fn fetch(owner: &str, url: &str, file: &str, refresh: bool) {
    // Once per URL: an expired URL from the cache may fail; the fresh one for the same picture
    // (same file) must still get its turn.
    let first = ASKED.with(|a| a.borrow_mut().insert(url.to_string()));
    if first {
        let ok = crate::core::download_avatar(&format!("av:{owner}"), &format!("url:{url}"), file, refresh);
        if !ok {
            // Core not started yet (first paint from the cache): ask again on a later refresh.
            ASKED.with(|a| a.borrow_mut().remove(url));
        }
    }
}

/// A download finished (key "av:<owner>"). Returns true if it was an avatar.
pub fn on_downloaded(key: &str, path: &str, error: &str) -> bool {
    let Some(owner) = key.strip_prefix("av:") else { return false };
    if !error.is_empty() || path.is_empty() {
        return true;
    }
    let p = Path::new(path);
    let file = p.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
    if let Some(b) = decode(p) {
        let old = AV.with(|av| av.borrow_mut().insert(owner.to_string(), Entry { file: file.clone(), img: Image::from_rgba8(b) }));
        if let (Some(old), Some(dir)) = (old, DIR.get()) {
            if old.file != file {
                let _ = std::fs::remove_file(dir.join(old.file));
            }
        }
    }
    true
}

/// One-time move of pictures from the old media cache (files named by a hash of "url:<url>"),
/// using the URLs saved in the chat cache, so nothing needs re-downloading.
pub fn migrate(st: &crate::state::State, media_dir: &Path) {
    use sha2::{Digest, Sha256};
    let Some(dir) = DIR.get() else { return };
    let pairs = st
        .avatars
        .iter()
        .map(|(o, u)| (o.clone(), u.clone()))
        .chain(st.threads.values().filter(|t| !t.avatar.is_empty()).map(|t| (format!("t{}", t.id), t.avatar.clone())));
    let mut n = 0;
    for (owner, url) in pairs {
        if AV.with(|av| av.borrow().contains_key(&owner)) {
            continue;
        }
        let sum = Sha256::digest(format!("url:{url}").as_bytes());
        let hex: String = sum[..16].iter().map(|b| format!("{b:02x}")).collect();
        let old = media_dir.join(format!("{hex}.jpg"));
        if !old.exists() {
            continue;
        }
        let file = file_name(&owner, &url);
        let new = dir.join(&file);
        if std::fs::copy(&old, &new).is_ok() {
            if let Some(b) = decode(&new) {
                AV.with(|av| av.borrow_mut().insert(owner, Entry { file, img: Image::from_rgba8(b) }));
                n += 1;
            }
        }
    }
    if n > 0 {
        eprintln!("avatars: {n} moved over from the media cache");
    }
}
