//! Small local cache (SQLite) so the chat list and recent messages show instantly at startup.
//!
//! Only a bounded snapshot is kept: the 150 most recent chats, their contacts, and the last 40
//! messages of each. No media bytes (the media cache has those), and never cookies, PINs or keys.
//! Writes happen on a dedicated thread; the UI only hands it snapshots.
use crate::core::Attachment;
use crate::state::{Msg, State, Thread};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};

const SCHEMA_VERSION: i64 = 2;
/// Bump whenever message decoding changes: cached messages in an older format are dropped
/// (the chat list is kept), so improved parsing shows up at once.
const FORMAT_VERSION: i64 = 3;
pub const MAX_CHATS: usize = 150;
pub const MAX_MSGS: usize = 40;

pub struct Snapshot {
    self_id: String,
    self_name: String,
    threads: Vec<Thread>,
    contacts: Vec<(String, String, String)>,
    msgs: Vec<(String, Vec<Msg>)>,
    previews: Vec<(String, String, i64)>, // url, card json, fetched ms
    seen: Vec<(String, String, i64)>,     // thread, person, read-up-to ms
    /// Told once this snapshot is on disk (the last one, at quit).
    pub ack: Option<mpsc::Sender<()>>,
}

const PREVIEW_TTL_MS: i64 = 7 * 24 * 3600 * 1000;

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    let version: i64 = conn
        .query_row("SELECT version FROM meta LIMIT 1", [], |r| r.get(0))
        .unwrap_or(0);
    if version != SCHEMA_VERSION {
        conn.execute_batch(
            "DROP TABLE IF EXISTS meta; DROP TABLE IF EXISTS self_info; DROP TABLE IF EXISTS threads;
             DROP TABLE IF EXISTS contacts; DROP TABLE IF EXISTS messages;
             CREATE TABLE meta (version INTEGER NOT NULL);
             CREATE TABLE self_info (id TEXT NOT NULL, name TEXT NOT NULL);
             CREATE TABLE threads (
                 id TEXT PRIMARY KEY, name TEXT NOT NULL, snippet TEXT NOT NULL, ts INTEGER NOT NULL,
                 unread INTEGER NOT NULL, grp INTEGER NOT NULL, e2ee INTEGER NOT NULL,
                 muted_until INTEGER NOT NULL, participants TEXT NOT NULL, avatar TEXT NOT NULL DEFAULT '');
             CREATE TABLE contacts (id TEXT PRIMARY KEY, name TEXT NOT NULL, avatar TEXT NOT NULL DEFAULT '');
             CREATE TABLE messages (
                 thread TEXT NOT NULL, id TEXT NOT NULL, sender TEXT NOT NULL, text TEXT NOT NULL,
                 raw TEXT NOT NULL, ts INTEGER NOT NULL, from_me INTEGER NOT NULL, atts TEXT NOT NULL,
                 reply_to TEXT NOT NULL DEFAULT '', reply_sender TEXT NOT NULL DEFAULT '', reply_text TEXT NOT NULL DEFAULT '');
             CREATE INDEX messages_thread ON messages(thread, ts);",
        )?;
        conn.execute("INSERT INTO meta (version) VALUES (?1)", [SCHEMA_VERSION])?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS format (version INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS previews (url TEXT PRIMARY KEY, card TEXT NOT NULL, fetched INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS seen (thread TEXT NOT NULL, person TEXT NOT NULL, ts INTEGER NOT NULL, PRIMARY KEY (thread, person));",
    )?;
    let format: i64 = conn.query_row("SELECT version FROM format LIMIT 1", [], |r| r.get(0)).unwrap_or(0);
    if format != FORMAT_VERSION {
        conn.execute_batch("DELETE FROM messages; DELETE FROM format;")?;
        conn.execute("INSERT INTO format (version) VALUES (?1)", [FORMAT_VERSION])?;
    }
    Ok(conn)
}

/// Loads the cache into a fresh State. Cached messages go straight into the model (not through
/// the live-event path), so they never notify and never count as fresh.
pub fn load(path: &Path, st: &mut State) -> Result<usize, String> {
    if !path.exists() {
        return Ok(0);
    }
    let conn = open(path).map_err(|e| e.to_string())?;
    let e = |e: rusqlite::Error| e.to_string();
    if let Ok((id, name)) = conn.query_row("SELECT id, name FROM self_info LIMIT 1", [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
        st.self_id = id;
        st.self_name = name;
    }
    let mut q = conn.prepare("SELECT id, name, avatar FROM contacts").map_err(e)?;
    for row in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).map_err(e)? {
        let (id, name, avatar) = row.map_err(e)?;
        if !avatar.is_empty() {
            st.avatars.insert(id.clone(), avatar);
        }
        st.contacts.insert(id, name);
    }
    let mut q = conn
        .prepare("SELECT id, name, snippet, ts, unread, grp, e2ee, muted_until, participants, avatar FROM threads")
        .map_err(e)?;
    let threads = q
        .query_map([], |r| {
            Ok(Thread {
                id: r.get(0)?,
                name: r.get(1)?,
                snippet: r.get(2)?,
                ts: r.get(3)?,
                unread: r.get::<_, i64>(4)? != 0,
                group: r.get::<_, i64>(5)? != 0,
                e2ee: r.get::<_, i64>(6)? != 0,
                muted_until_ms: r.get(7)?,
                participants: serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or_default(),
                read_ts: 0,
                avatar: r.get(9)?,
            })
        })
        .map_err(e)?;
    let mut n = 0;
    for t in threads {
        let t = t.map_err(e)?;
        st.threads.insert(t.id.clone(), t);
        n += 1;
    }
    let cutoff = chrono::Utc::now().timestamp_millis() - PREVIEW_TTL_MS;
    let mut q = conn.prepare("SELECT url, card, fetched FROM previews WHERE fetched > ?1").map_err(e)?;
    for row in q
        .query_map([cutoff], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
        .map_err(e)?
    {
        let (url, card, fetched) = row.map_err(e)?;
        if let Ok(card) = serde_json::from_str::<Attachment>(&card) {
            st.previews.insert(url, (card, fetched));
        }
    }
    let mut q = conn.prepare("SELECT thread, person, ts FROM seen").map_err(e)?;
    for row in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))).map_err(e)? {
        let (t, p, ts) = row.map_err(e)?;
        st.seen.entry(t).or_default().insert(p, ts);
    }
    let mut q = conn
        .prepare("SELECT thread, id, sender, text, raw, ts, from_me, atts, reply_to, reply_sender, reply_text FROM messages ORDER BY thread, ts")
        .map_err(e)?;
    let rows = q
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Msg {
                    id: r.get(1)?,
                    sender: r.get(2)?,
                    text: r.get(3)?,
                    raw: r.get(4)?,
                    ts: r.get(5)?,
                    from_me: r.get::<_, i64>(6)? != 0,
                    attachments: serde_json::from_str::<Vec<Attachment>>(&r.get::<_, String>(7)?).unwrap_or_default(),
                    reply_to: r.get(8)?,
                    reply_sender: r.get(9)?,
                    reply_text: r.get(10)?,
                },
            ))
        })
        .map_err(e)?;
    for row in rows {
        let (thread, m) = row.map_err(e)?;
        st.msgs.entry(thread).or_default().push(m);
    }
    Ok(n)
}

/// Builds a bounded snapshot of the state for the writer.
pub fn snapshot(st: &State) -> Snapshot {
    let threads: Vec<Thread> = st.sorted_threads().into_iter().take(MAX_CHATS).cloned().collect();
    let mut contacts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut msgs = Vec::with_capacity(threads.len());
    for t in &threads {
        for p in t.participants.iter().chain(std::iter::once(&t.id)) {
            if seen.insert(p.clone()) {
                if let Some(n) = st.contacts.get(p) {
                    contacts.push((p.clone(), n.clone(), st.avatars.get(p).cloned().unwrap_or_default()));
                }
            }
        }
        let list = st.messages(&t.id);
        let tail = &list[list.len().saturating_sub(MAX_MSGS)..];
        for m in tail {
            if seen.insert(m.sender.clone()) {
                if let Some(n) = st.contacts.get(&m.sender) {
                    contacts.push((m.sender.clone(), n.clone(), st.avatars.get(&m.sender).cloned().unwrap_or_default()));
                }
            }
        }
        // Bubbles still waiting for Facebook aren't cached: Facebook's copy replaces them.
        msgs.push((t.id.clone(), tail.iter().filter(|m| !m.is_pending()).cloned().collect()));
    }
    let cutoff = chrono::Utc::now().timestamp_millis() - PREVIEW_TTL_MS;
    let mut previews: Vec<(String, String, i64)> = st
        .previews
        .iter()
        .filter(|(_, (_, at))| *at > cutoff)
        .filter_map(|(u, (c, at))| serde_json::to_string(c).ok().map(|j| (u.clone(), j, *at)))
        .collect();
    previews.sort_by(|a, b| b.2.cmp(&a.2));
    previews.truncate(500);
    let seen = threads
        .iter()
        .flat_map(|t| st.seen.get(&t.id).into_iter().flat_map(move |m| m.iter().map(move |(p, ts)| (t.id.clone(), p.clone(), *ts))))
        .collect();
    Snapshot { self_id: st.self_id.clone(), self_name: st.self_name.clone(), threads, contacts, msgs, previews, seen, ack: None }
}

fn write(conn: &mut Connection, s: &Snapshot) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    tx.execute_batch("DELETE FROM self_info; DELETE FROM threads; DELETE FROM contacts; DELETE FROM messages; DELETE FROM previews; DELETE FROM seen;")?;
    tx.execute("INSERT INTO self_info (id, name) VALUES (?1, ?2)", params![s.self_id, s.self_name])?;
    {
        let mut ins = tx.prepare(
            "INSERT INTO threads (id, name, snippet, ts, unread, grp, e2ee, muted_until, participants, avatar)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        for t in &s.threads {
            ins.execute(params![
                t.id, t.name, t.snippet, t.ts, t.unread as i64, t.group as i64, t.e2ee as i64,
                t.muted_until_ms, serde_json::to_string(&t.participants).unwrap_or_default(), t.avatar
            ])?;
        }
        let mut ins = tx.prepare("INSERT OR REPLACE INTO contacts (id, name, avatar) VALUES (?1, ?2, ?3)")?;
        for (id, name, avatar) in &s.contacts {
            ins.execute(params![id, name, avatar])?;
        }
        let mut ins = tx.prepare(
            "INSERT INTO messages (thread, id, sender, text, raw, ts, from_me, atts, reply_to, reply_sender, reply_text) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        for (thread, list) in &s.msgs {
            for m in list {
                ins.execute(params![
                    thread, m.id, m.sender, m.text, m.raw, m.ts, m.from_me as i64,
                    serde_json::to_string(&m.attachments).unwrap_or_else(|_| "[]".into()),
                    m.reply_to, m.reply_sender, m.reply_text
                ])?;
            }
        }
        let mut ins = tx.prepare("INSERT OR REPLACE INTO seen (thread, person, ts) VALUES (?1, ?2, ?3)")?;
        for (t, p, ts) in &s.seen {
            ins.execute(params![t, p, ts])?;
        }
        let mut ins = tx.prepare("INSERT OR REPLACE INTO previews (url, card, fetched) VALUES (?1, ?2, ?3)")?;
        for (u, c, at) in &s.previews {
            ins.execute(params![u, c, at])?;
        }
    }
    tx.commit()
}

/// Starts the writer thread; send it snapshots. Dropping the sender flushes and stops it.
pub fn start_writer(path: PathBuf) -> Sender<Snapshot> {
    let (tx, rx) = mpsc::channel::<Snapshot>();
    std::thread::spawn(move || {
        let mut conn = match open(&path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("cache: can't open: {e}");
                return;
            }
        };
        while let Ok(mut snap) = rx.recv() {
            // Only the newest pending snapshot matters.
            while let Ok(newer) = rx.try_recv() {
                snap = newer;
            }
            if let Err(e) = write(&mut conn, &snap) {
                eprintln!("cache: write failed: {e}");
            }
            if let Some(ack) = snap.ack.take() {
                let _ = ack.send(());
            }
        }
    });
    tx
}
