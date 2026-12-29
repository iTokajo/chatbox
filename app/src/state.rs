//! In-memory model of chats, contacts and messages, fed by core events.
use crate::core::{self, Attachment, Event};
use std::collections::HashMap;

#[derive(Default, Clone)]
pub struct Thread {
    pub id: String,
    pub name: String,
    pub snippet: String,
    pub ts: i64,
    pub unread: bool,
    pub e2ee: bool,
    pub group: bool,
    pub participants: Vec<String>,
    pub muted_until_ms: i64,
    /// Newest read watermark we know for this chat (ours, from any device).
    pub read_ts: i64,
    /// Chat picture URL (groups); 1:1 chats use the other person's profile picture.
    pub avatar: String,
}

impl Thread {
    pub fn is_muted(&self) -> bool {
        self.muted_until_ms == -1 || self.muted_until_ms > chrono::Utc::now().timestamp_millis()
    }
}

/// A desktop notification to show for an incoming message.
pub struct Notice {
    pub thread_id: String,
    pub title: String,
    pub body: String,
}

#[derive(Clone)]
pub struct Msg {
    /// Facebook's message id, or "otid:<id>" for our own message still waiting for Facebook.
    pub id: String,
    pub sender: String,
    /// Display text including attachment labels (snippets, notifications).
    pub text: String,
    /// The message's own text, without labels (bubbles render attachments themselves).
    pub raw: String,
    /// Reply: the message this one answers (id, sender id, snippet if Facebook sent one).
    pub reply_to: String,
    pub reply_sender: String,
    pub reply_text: String,
    pub ts: i64,
    pub from_me: bool,
    pub attachments: Vec<Attachment>,
}

impl Msg {
    /// Our own message shown before Facebook has it.
    pub fn is_pending(&self) -> bool {
        self.id.starts_with("otid:")
    }
}

/// Text shown for a message: its text, or a short label for its attachments.
pub fn display_text(text: &str, atts: &[Attachment]) -> String {
    let labels: Vec<String> = atts
        .iter()
        .map(|a| match a.kind.as_str() {
            "image" => "📷 Photo".to_string(),
            "gif" => "🎞 GIF".to_string(),
            "video" => "🎬 Video".to_string(),
            "audio" => "🎤 Voice message".to_string(),
            "sticker" => if a.title.is_empty() { "Sticker".to_string() } else { format!("Sticker: {}", a.title) },
            "link" => format!("🔗 {}", if a.title.is_empty() { &a.url } else { &a.title }),
            _ => format!("📎 {}", if a.filename.is_empty() { "File" } else { &a.filename }),
        })
        .collect();
    match (text.is_empty(), labels.is_empty()) {
        (true, true) => String::new(),
        (true, false) => labels.join("\n"),
        (false, true) => text.to_string(),
        (false, false) => format!("{text}\n{}", labels.join("\n")),
    }
}

pub enum Prefetch {
    Attachment(Attachment),
    Link(String),
}

#[derive(Default)]
pub struct State {
    pub self_id: String,
    pub self_name: String,
    pub status: String,
    pub threads: HashMap<String, Thread>,
    pub contacts: HashMap<String, String>,
    pub msgs: HashMap<String, Vec<Msg>>,
    pub current: Option<String>,
    history_requested: HashMap<String, String>,
    /// Messages older than this (app start) never notify; they are history being loaded.
    pub started_ms: i64,
    pub window_focused: bool,
    pub notices: Vec<Notice>,
    /// Encrypted history restore state, from the core's "history" events ("" until known).
    pub history_state: String,
    pub history_attempts: i64,
    pub history_error: String,
    /// Set when something worth caching changed; the event pump writes a snapshot and clears it.
    pub dirty: bool,
    /// Chats that got a "latest page" fetch this session (cached chats need one on first open).
    fresh_fetched: std::collections::HashSet<String>,
    /// Link previews fetched from pages: url -> (card, fetched at ms). Persisted for 7 days.
    pub previews: HashMap<String, (Attachment, i64)>,
    /// Links whose page gave no preview this session (not retried).
    pub preview_failed: std::collections::HashSet<String>,
    /// When an older page was last asked for (shows "Loading older messages…" for a while).
    pub loading_older: Option<std::time::Instant>,
    /// Videos from new unread messages to download ahead of time (drained by the event pump).
    pub prefetch: Vec<Prefetch>,
    /// Profile picture URLs by contact id.
    pub avatars: HashMap<String, String>,
    /// Reactions by message id: actor id -> emoji.
    pub reactions: HashMap<String, std::collections::BTreeMap<String, String>>,
    /// How far each other person has read each chat: thread -> person -> read-up-to time (ms).
    pub seen: HashMap<String, HashMap<String, i64>>,
    /// Result of the last read-position check (Some(false) = error: back off).
    pub reads_ok: Option<bool>,
    /// Pinned chats ("Pin chat"), in your order. Local only; saved in pins.json.
    pub pinned: Vec<String>,
}

impl State {
    pub fn new() -> Self {
        State { started_ms: chrono::Utc::now().timestamp_millis(), window_focused: true, ..Default::default() }
    }

    /// Applies one event. Returns true if the open conversation's messages changed.
    pub fn apply(&mut self, ev: Event) -> bool {
        if !matches!(ev.kind.as_str(), "status" | "history" | "media") {
            self.dirty = true;
        }
        match ev.kind.as_str() {
            "self" => {
                self.self_id = ev.sender_id;
                self.self_name = ev.name;
            }
            "status" => self.status = ev.text,
            "connected" => self.status = "Connected".into(),
            "e2ee_connected" => self.status = "Connected (encrypted chats on)".into(),
            "disconnected" => self.status = "Reconnecting…".into(),
            "error" | "fatal" => self.status = ev.error,
            "contact" => {
                if !ev.avatar.is_empty() {
                    self.avatars.insert(ev.sender_id.clone(), ev.avatar);
                }
                if !ev.name.is_empty() {
                    self.contacts.insert(ev.sender_id, ev.name);
                }
            }
            "thread_image" => {
                if ev.avatar.starts_with("http") {
                    self.thread_mut(&ev.thread_id).avatar = ev.avatar;
                }
            }
            "reads_checked" => {
                self.reads_ok = Some(ev.error.is_empty());
                return false;
            }
            "reaction" => {
                let entry = self.reactions.entry(ev.msg_id).or_default();
                if ev.text.is_empty() {
                    entry.remove(&ev.sender_id);
                } else {
                    // Messenger sends e.g. a bare ❤ (text-style): store the color-emoji form, so it
                    // draws properly and counts together with ❤️ from others.
                    entry.insert(ev.sender_id, crate::media::emoji_fix(&ev.text));
                }
                return self.current.as_deref() == Some(ev.thread_id.as_str()) && false;
            }
            "participant" => {
                let t = self.thread_mut(&ev.thread_id);
                if !t.participants.contains(&ev.sender_id) {
                    t.participants.push(ev.sender_id);
                }
            }
            "thread" => {
                let open = self.current.as_deref() == Some(ev.thread_id.as_str());
                let focused = self.window_focused;
                let t = self.thread_mut(&ev.thread_id);
                // A relative "media_fallback" path can't be downloaded; never let it replace a real picture URL.
                if !ev.avatar.is_empty() && (ev.avatar.starts_with("http") || !t.avatar.starts_with("http")) {
                    t.avatar = ev.avatar.clone();
                }
                t.name = ev.name;
                // Encrypted chats come without a preview; keep the cached one until a message arrives.
                if !ev.text.is_empty() || t.snippet.is_empty() {
                    t.snippet = ev.text;
                }
                t.ts = t.ts.max(ev.ts_ms);
                t.read_ts = t.read_ts.max(ev.read_ts_ms);
                t.unread = ev.unread && !(open && focused) && t.read_ts + 999 < t.ts;
                t.e2ee = ev.e2ee;
                t.group = ev.group;
                t.muted_until_ms = ev.muted_until_ms;
            }
            "seen" => {
                if ev.sender_id.is_empty() || ev.sender_id == self.self_id {
                    return false;
                }
                // Encrypted receipts name the messages: use the newest of them; else the watermark.
                let mut ts = ev.ts_ms;
                if !ev.text.is_empty() {
                    let ids: Vec<&str> = ev.text.split(',').collect();
                    if let Some(t) = self.msgs.get(&ev.thread_id).and_then(|l| l.iter().filter(|m| ids.contains(&m.id.as_str())).map(|m| m.ts).max()) {
                        ts = ts.max(t);
                    }
                }
                let e = self.seen.entry(ev.thread_id.clone()).or_default().entry(ev.sender_id.clone()).or_insert(0);
                if ts <= *e {
                    return false;
                }
                *e = ts;
                self.dirty = true;
                if ev.name == "poll" {
                    eprintln!("reads check: a read position moved forward");
                }
                return self.current.as_deref() == Some(ev.thread_id.as_str());
            }
            "read" => {
                if let Some(t) = self.threads.get_mut(&ev.thread_id) {
                    t.read_ts = t.read_ts.max(ev.ts_ms);
                    // Encrypted message times are whole seconds; allow for that.
                    if t.read_ts + 999 >= t.ts {
                        t.unread = false;
                    }
                }
            }
            "message" => return self.add_message(ev),
            // A send Facebook didn't take: its pending bubble goes (the text goes back in the box).
            "message_removed" => {
                if let Some(list) = self.msgs.get_mut(&ev.thread_id) {
                    list.retain(|m| m.id != ev.msg_id);
                }
                return self.current.as_deref() == Some(ev.thread_id.as_str());
            }
            "video_info" => {
                match ev.attachments.into_iter().next() {
                    Some(card) if ev.error.is_empty() => {
                        self.previews.insert(ev.msg_id, (card, chrono::Utc::now().timestamp_millis()));
                    }
                    _ => {
                        self.preview_failed.insert(ev.msg_id);
                    }
                }
            }
            "preview" => {
                match ev.attachments.into_iter().next() {
                    Some(card) if ev.error.is_empty() => {
                        self.previews.insert(ev.msg_id, (card, chrono::Utc::now().timestamp_millis()));
                    }
                    _ => {
                        self.preview_failed.insert(ev.msg_id);
                    }
                }
            }
            "history" => {
                self.history_state = ev.state;
                self.history_attempts = ev.attempts;
                self.history_error = ev.error;
                if self.history_state == "restored" {
                    // Chats that were empty can now load their encrypted history.
                    self.history_requested.clear();
                    let empty = self.current.as_ref().map_or(false, |id| self.msgs.get(id).map_or(true, |m| m.is_empty()));
                    if empty {
                        self.request_older();
                    }
                }
            }
            _ => {}
        }
        false
    }

    fn add_message(&mut self, mut ev: Event) -> bool {
        ev.text = crate::media::emoji_fix(&ev.text);
        let tid = ev.thread_id.clone();
        let is_open = self.current.as_deref() == Some(tid.as_str());
        let text = display_text(&ev.text, &ev.attachments);
        let msg = Msg {
            id: ev.msg_id, sender: ev.sender_id, text, raw: ev.text, ts: ev.ts_ms, from_me: ev.from_me, attachments: ev.attachments,
            reply_to: ev.reply_to, reply_sender: ev.reply_sender, reply_text: ev.reply_text,
        };
        let list = self.msgs.entry(tid.clone()).or_default();
        if !msg.id.is_empty() {
            if let Some(i) = list.iter().position(|m| m.id == msg.id) {
                // "sent" only names the bubble with Facebook's id; a copy from Facebook is better.
                if ev.name == "sent" {
                    return false;
                }
                // Times can change (the pending bubble's local time vs Facebook's): keep the list sorted.
                if list[i].ts == msg.ts {
                    list[i] = msg;
                } else {
                    list.remove(i);
                    let pos = list.partition_point(|m| m.ts <= msg.ts);
                    list.insert(pos, msg);
                }
                return is_open;
            }
            // Our own message arriving from Facebook takes the place of its pending bubble.
            if msg.from_me && !msg.is_pending() {
                let pending = if !ev.otid.is_empty() {
                    let id = format!("otid:{}", ev.otid);
                    list.iter().position(|m| m.id == id)
                } else {
                    // No offline threading id on it: the same text sent in the last two minutes.
                    list.iter().position(|m| m.is_pending() && m.raw == msg.raw && (m.ts - msg.ts).abs() < 120_000)
                };
                if let Some(i) = pending {
                    list.remove(i);
                }
            }
        }
        let pos = list.partition_point(|m| m.ts <= msg.ts);
        let is_newest = pos == list.len();
        let (ts, from_me, snippet, sender) = (msg.ts, msg.from_me, msg.text.clone(), msg.sender.clone());
        list.insert(pos, msg);
        if ev.e2ee {
            self.thread_mut(&tid).e2ee = true;
        }
        let focused = self.window_focused;
        let t = self.thread_mut(&tid);
        // Encrypted message times are whole seconds while the chat's activity time is exact, so
        // allow a second of slack when deciding whether this is the chat's newest message.
        if is_newest && (ts + 999 >= t.ts || t.snippet.is_empty()) {
            t.ts = t.ts.max(ts);
            t.snippet = if from_me { format!("You: {snippet}") } else { snippet.clone() };
            // Unread unless you're looking at it right now (open chat in the focused window).
            // Messages delivered while Courier was closed that were already read elsewhere stay read.
            if !from_me && !ev.initial {
                if is_open && focused {
                    unread_skip("open and focused");
                } else if ts <= t.read_ts + 999 {
                    unread_skip("already read elsewhere");
                } else {
                    t.unread = true;
                }
            }
        } else if !from_me && !ev.initial {
            unread_skip("older than the chat's newest message");
        }
        let (muted, group) = (t.is_muted(), t.group);
        if is_open && focused && !from_me && ts >= t.ts && ts > t.read_ts {
            t.read_ts = ts;
            core::mark_read(tid.parse().unwrap_or(0), ts);
        }
        // New incoming message you haven't seen: fetch its videos ahead of time, so they play at once.
        if !ev.initial && !from_me && !(is_open && self.window_focused) && ts >= self.started_ms - 120_000 {
            if let Some(m) = self.msgs.get(&tid).and_then(|l| l.iter().find(|m| m.ts == ts && m.sender == sender)) {
                for a in &m.attachments {
                    if matches!(a.kind.as_str(), "video" | "gif") && !a.r#ref.is_empty() && a.size <= 500 * 1024 * 1024 {
                        self.prefetch.push(Prefetch::Attachment(a.clone()));
                    }
                }
                let links = crate::media::find_links(&m.raw).into_iter().map(|l| l.2).chain(m.attachments.iter().filter(|a| a.kind == "link").map(|a| a.url.clone()));
                for l in links {
                    if crate::media::video_link(&l).is_some() {
                        self.prefetch.push(Prefetch::Link(crate::media::unwrap_fb(&l)));
                    }
                }
            }
        }
        let fresh = !ev.initial && self.started_ms > 0 && ts >= self.started_ms - 10_000;
        let seen = is_open && self.window_focused;
        if is_newest && fresh && !from_me && !muted && !seen {
            let chat = self.threads.get(&tid).map(|t| self.title(t)).unwrap_or_default();
            let who = self.contact_name(&sender);
            let (title, body) = if group { (chat, format!("{who}: {snippet}")) } else { (who, snippet) };
            self.notices.retain(|n| n.thread_id != tid); // one notification per chat per batch
            self.notices.push(Notice { thread_id: tid.clone(), title, body });
        }
        // Older pages being loaded shouldn't yank the view to the bottom.
        is_open && is_newest
    }

    /// Banner/dialog text for the encrypted-history PIN prompt.
    pub fn history_banner(&self) -> bool {
        matches!(self.history_state.as_str(), "pin_needed" | "wrong_pin" | "locked" | "error" | "restoring")
    }

    pub fn pin_error(&self) -> String {
        match self.history_state.as_str() {
            "wrong_pin" => format!("Wrong PIN, {} attempt{} left", self.history_attempts, if self.history_attempts == 1 { "" } else { "s" }),
            "locked" => "Too many attempts. Reset your PIN in the Messenger app.".into(),
            "unavailable" => "Restoring isn't available for this session right now.".into(),
            "error" => format!("Couldn't restore: {}", self.history_error),
            _ => String::new(),
        }
    }

    fn thread_mut(&mut self, id: &str) -> &mut Thread {
        self.threads.entry(id.to_string()).or_insert_with(|| Thread { id: id.to_string(), ..Default::default() })
    }

    /// Incoming messages newer than what you've read in this chat.
    pub fn unread_msgs(&self, id: &str) -> usize {
        let read = self.threads.get(id).map_or(0, |t| t.read_ts);
        self.messages(id).iter().rev().take_while(|m| m.ts > read + 999).filter(|m| !m.from_me).count()
    }

    /// Marks a chat read without opening it in the main window (chat-head mini chat).
    pub fn mark_chat_read(&mut self, id: &str) {
        let Some(t) = self.threads.get_mut(id) else { return };
        t.unread = false;
        let newest = self.msgs.get(id).and_then(|l| l.last()).map_or(t.ts, |m| m.ts.max(t.ts));
        if newest > t.read_ts {
            t.read_ts = newest;
            core::mark_read(id.parse().unwrap_or(0), newest);
        }
        self.dirty = true;
    }

    pub fn select(&mut self, id: &str) {
        self.current = Some(id.to_string());
        let Some(t) = self.threads.get_mut(id) else { return };
        t.unread = false;
        let num: i64 = id.parse().unwrap_or(0);
        if t.ts > t.read_ts {
            t.read_ts = t.ts;
            core::mark_read(num, t.ts);
        }
        self.dirty = true;
        if self.fresh_fetched.insert(id.to_string()) && self.msgs.get(id).map_or(false, |m| !m.is_empty()) {
            // Shown from the local cache: ask for the latest page so anything missed while closed appears.
            core::fetch_history(num, 0, "");
        } else if self.msgs.get(id).map_or(true, |m| m.len() < 20) {
            self.request_older();
        }
    }

    /// Asks Facebook for messages older than the oldest one we have in the open chat.
    pub fn request_older(&mut self) {
        let Some(id) = self.current.clone() else { return };
        let (ts, mid) = self
            .msgs
            .get(&id)
            .and_then(|m| m.first())
            .map(|m| (m.ts, m.id.clone()))
            .unwrap_or_default();
        if self.history_requested.get(&id) == Some(&mid) && !mid.is_empty() {
            return; // already asked for this page
        }
        self.history_requested.insert(id.clone(), mid.clone());
        self.loading_older = Some(std::time::Instant::now());
        core::fetch_history(id.parse().unwrap_or(0), ts, &mid);
    }

    pub fn current_thread_num(&self) -> Option<i64> {
        self.current.as_ref()?.parse().ok()
    }

    pub fn unread_count(&self) -> usize {
        self.threads.values().filter(|t| t.unread && !t.is_muted() && t.ts > 0).count()
    }

    /// Chat list order: pinned chats first (in your order), then the rest by latest activity.
    pub fn sorted_threads(&self) -> Vec<&Thread> {
        let mut pinned: Vec<&Thread> = self.pinned.iter().filter_map(|id| self.threads.get(id)).collect();
        let mut v: Vec<&Thread> = self.threads.values().filter(|t| t.ts > 0 && !self.pinned.contains(&t.id)).collect();
        v.sort_by(|a, b| b.ts.cmp(&a.ts));
        pinned.extend(v);
        pinned
    }

    pub fn is_pinned(&self, id: &str) -> bool {
        self.pinned.iter().any(|p| p == id)
    }

    pub fn messages(&self, id: &str) -> &[Msg] {
        self.msgs.get(id).map(|v| v.as_slice()).unwrap_or(&[])
    }

    pub fn contact_name(&self, id: &str) -> String {
        if id == self.self_id {
            return "You".into();
        }
        self.contacts.get(id).cloned().unwrap_or_else(|| id.to_string())
    }

    /// Display name: the thread's own name, else the other people in it, else its id.
    pub fn title(&self, t: &Thread) -> String {
        if !t.name.is_empty() {
            return t.name.clone();
        }
        if let Some(n) = self.contacts.get(&t.id) {
            return n.clone(); // one-to-one chats are keyed by the other person's id
        }
        let names: Vec<String> = t
            .participants
            .iter()
            .filter(|p| **p != self.self_id)
            .filter_map(|p| self.contacts.get(p).map(|n| n.split(' ').next().unwrap_or(n).to_string()))
            .take(4)
            .collect();
        if names.is_empty() {
            t.id.clone()
        } else {
            names.join(", ")
        }
    }
}

impl State {
    pub fn load_demo(&mut self) {
        let now = chrono::Utc::now().timestamp_millis();
        self.self_id = "1".into();
        self.self_name = "Demo User".into();
        self.status = "Demo mode (no network)".into();
        for (id, name) in [("2", "Alex Kowalski"), ("3", "Sam Nowak"), ("4", "Jordan Lee"), ("5", "Kim Park")] {
            self.contacts.insert(id.into(), name.into());
        }
        let threads = [
            ("2", "", false, false, 3),
            ("900", "Weekend trip", true, true, 40),
            ("3", "", false, true, 600),
            ("901", "", true, false, 3000),
        ];
        for (id, name, group, unread, mins) in threads {
            let t = self.thread_mut(id);
            t.name = name.into();
            t.group = group;
            t.unread = unread;
            t.e2ee = id == "3";
            t.ts = now - mins * 60_000;
            t.participants = vec!["1".into(), "2".into(), "4".into(), "5".into()];
        }
        let convo = [
            ("2", "hey, are we still on for tonight?", 30),
            ("1", "yes! 7pm at the usual place", 28),
            ("2", "perfect. I'll bring the board game we talked about last week, the long one with the map and all the little wooden pieces", 10),
            ("1", "😄 ok", 3),
            ("2", "look: https://www.example.com/some/really/long/path/that/never/ends/and/keeps/going/forever?with=query&parameters=that&are=also&very=long&and=annoying", 2),
        ];
        // A long history with images (from local files that load slowly), for scroll testing.
        if let Ok(dir) = std::env::var("COURIER_DEMO_IMAGES") {
            let count: i64 = std::env::var("COURIER_DEMO_COUNT").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
            for i in 0..count {
                let att = if i % 3 == 0 {
                    vec![Attachment { kind: "image".into(), r#ref: format!("file:{dir}/t{}.png", i % 6 + 1), preview_ref: format!("file:{dir}/t{}.png", i % 6 + 1), ..Default::default() }]
                } else {
                    vec![]
                };
                let text = if att.is_empty() { format!("older message number {i}") } else { String::new() };
                self.msgs.entry("2".into()).or_default().push(Msg {
                    id: format!("old{i}"), sender: if i % 2 == 0 { "2".into() } else { "1".into() }, text: text.clone(), raw: text,
                    reply_to: String::new(), reply_sender: String::new(), reply_text: String::new(),
                    ts: now - (count + 140 - i) * 60_000, from_me: i % 2 == 1, attachments: att,
                });
            }
        }
        for (i, (sender, text, mins)) in convo.iter().enumerate() {
            self.msgs.entry("2".into()).or_default().push(Msg {
                id: format!("m{i}"), sender: sender.to_string(), text: text.to_string(), raw: text.to_string(), reply_to: String::new(), reply_sender: String::new(), reply_text: String::new(),
                ts: now - mins * 60_000, from_me: *sender == "1", attachments: vec![],
            });
        }
        let group = [("4", "who's driving?", 50), ("5", "I can take 3 people", 45), ("5", "leaving at 9", 44), ("2", "count me in", 40)];
        for (i, (sender, text, mins)) in group.iter().enumerate() {
            self.msgs.entry("900".into()).or_default().push(Msg {
                id: format!("g{i}"), sender: sender.to_string(), text: text.to_string(), raw: text.to_string(), reply_to: String::new(), reply_sender: String::new(), reply_text: String::new(),
                ts: now - mins * 60_000, from_me: false, attachments: vec![],
            });
        }
        for (id, list) in &self.msgs {
            if let Some(last) = list.last() {
                let snippet = if last.from_me { format!("You: {}", last.text) } else { last.text.clone() };
                self.threads.get_mut(id).unwrap().snippet = snippet;
            }
        }
        self.threads.get_mut("3").unwrap().snippet = "see you tomorrow".into();
        self.threads.get_mut("901").unwrap().snippet = "Jordan: thanks!".into();
        self.current = Some("2".into());
        // A couple of reactions for layout checks.
        let r = self.reactions.entry("m1".into()).or_default();
        r.insert("2".into(), "❤️".into());
        r.insert("4".into(), "😆".into());
        r.insert("5".into(), "❤️".into());
        self.reactions.entry("m0".into()).or_default().insert("1".into(), "👍".into());
        // Demo photo near the end of the chat (for screenshots), when demo images are given.
        if let Ok(dir) = std::env::var("COURIER_DEMO_IMAGES") {
            let list = self.msgs.entry("2".into()).or_default();
            let t = list.last().map_or(now, |m| m.ts) + 500;
            list.push(Msg {
                id: "photo1".into(), sender: "2".into(), text: String::new(), raw: String::new(), ts: t, from_me: false,
                attachments: vec![Attachment { kind: "image".into(), r#ref: format!("file:{dir}/t1.png"), preview_ref: format!("file:{dir}/t1.png"), w: 800, h: 600, ..Default::default() }],
                reply_to: String::new(), reply_sender: String::new(), reply_text: String::new(),
            });
        }
        // Reply test: replies to the newest photo and to a text message.
        if std::env::var_os("COURIER_TEST_REPLY").is_some() {
            let list = self.msgs.entry("2".into()).or_default();
            let photo = list.iter().rev().find(|m| !m.attachments.is_empty()).map(|m| (m.id.clone(), m.sender.clone()));
            let last_ts = list.last().map_or(now, |m| m.ts);
            if let Some((id, sender)) = photo {
                list.push(Msg { id: "rp1".into(), sender: "2".into(), text: "remember this one?".into(), raw: "remember this one?".into(), ts: last_ts + 1000, from_me: false, attachments: vec![], reply_to: id, reply_sender: sender, reply_text: String::new() });
            }
            list.push(Msg { id: "rp2".into(), sender: "1".into(), text: "yes!".into(), raw: "yes!".into(), ts: last_ts + 2000, from_me: true, attachments: vec![], reply_to: "m0".into(), reply_sender: "2".into(), reply_text: String::new() });
        }
        // Hover-icon alignment test: 1, 2 and 5 line bubbles on both sides, and a photo.
        if std::env::var_os("COURIER_TEST_LINES").is_some() {
            let list = self.msgs.entry("2".into()).or_default();
            let t0 = list.last().map_or(now, |m| m.ts) + 1000;
            let long2 = "this one is long enough to wrap onto a second line in the bubble at this width, surely it is now";
            let long5 = "a much longer message that goes on and on so that it wraps over several lines; it keeps going with more words, more clauses, and more filler text until the bubble is about five lines tall, which is what this alignment test needs to check the icons against";
            let items: [(&str, &str, &str); 5] = [("t1", "1", "one line"), ("t2", "1", long2), ("t5", "1", long5), ("t6", "2", long2), ("t7", "2", long5)];
            for (k, (id, who, text)) in items.iter().enumerate() {
                list.push(Msg { id: id.to_string(), sender: who.to_string(), text: text.to_string(), raw: text.to_string(), ts: t0 + k as i64 * 1000, from_me: *who == "1", attachments: vec![], reply_to: String::new(), reply_sender: String::new(), reply_text: String::new() });
            }
            if let Ok(dir) = std::env::var("COURIER_DEMO_IMAGES") {
                list.push(Msg { id: "t8".into(), sender: "2".into(), text: String::new(), raw: String::new(), ts: t0 + 9000, from_me: false, attachments: vec![Attachment { kind: "image".into(), r#ref: format!("file:{dir}/t1.png"), preview_ref: format!("file:{dir}/t1.png"), w: 400, h: 300, ..Default::default() }], reply_to: String::new(), reply_sender: String::new(), reply_text: String::new() });
            }
        }
        // Emoji normalising test: bare text-style heart etc., as Messenger sends them.
        if std::env::var_os("COURIER_TEST_EMOJI_NORM").is_some() {
            let r = self.reactions.entry("m2".into()).or_default();
            for (who, e) in [("2", "\u{2764}"), ("4", "\u{2764}\u{FE0F}"), ("5", "\u{263A}"), ("6", "\u{270C}"), ("7", "\u{2665}"), ("8", "\u{1F44D}\u{1F3FD}")] {
                r.insert(who.into(), crate::media::emoji_fix(e));
            }
            if let Some(m) = self.msgs.get_mut("2").and_then(|l| l.last_mut()) {
                m.text = crate::media::emoji_fix("hearts \u{2764} \u{2764}\u{FE0F} \u{263A} \u{270C} \u{2665} \u{1F44D}\u{1F3FD} \u{2764}\u{FE0F}\u{200D}\u{1F525}");
                m.raw = m.text.clone();
            }
        }
        self.self_id = "1".into();
        // Read heads: Alex read up to your last message; two group members read everything.
        if let Some(t) = self.msgs.get("2").and_then(|l| l.iter().rev().find(|m| m.from_me)).map(|m| m.ts) {
            self.seen.entry("2".into()).or_default().insert("2".into(), t);
        }
        for p in ["4", "5"] {
            self.seen.entry("900".into()).or_default().insert(p.into(), now);
        }
    }
}

pub fn short_time(ts_ms: i64) -> String {
    use chrono::{Local, TimeZone};
    let Some(t) = Local.timestamp_millis_opt(ts_ms).single() else { return String::new() };
    let now = Local::now();
    if t.date_naive() == now.date_naive() {
        t.format("%H:%M").to_string()
    } else if (now - t).num_days() < 7 {
        t.format("%a").to_string()
    } else {
        t.format("%d.%m").to_string()
    }
}

impl State {
    /// Picture URL for a chat: its own picture (groups), else the other person's.
    /// Whose picture a chat shows (contact id, or "t<chat id>" for a chat's own picture) and its URL.
    pub fn chat_avatar_owner(&self, t: &Thread) -> (String, String) {
        if !t.group {
            if let Some(a) = self.avatars.get(&t.id) {
                return (t.id.clone(), a.clone());
            }
            if let Some(p) = t.participants.iter().find(|p| **p != self.self_id) {
                if let Some(a) = self.avatars.get(p) {
                    return (p.clone(), a.clone());
                }
            }
        }
        (format!("t{}", t.id), t.avatar.clone())
    }

    pub fn chat_avatar(&self, t: &Thread) -> String {
        if !t.group {
            if let Some(a) = self.avatars.get(&t.id) {
                return a.clone();
            }
            if let Some(p) = t.participants.iter().find(|p| **p != self.self_id) {
                if let Some(a) = self.avatars.get(p) {
                    return a.clone();
                }
            }
        }
        t.avatar.clone()
    }

    /// First line of a message (for reply quotes), looked up among loaded messages.
    pub fn snippet_of(&self, thread: &str, id: &str) -> Option<String> {
        self.msgs.get(thread)?.iter().find(|m| m.id == id).map(|m| m.text.lines().next().unwrap_or("").to_string())
    }
}

/// Logs (counts only) why an incoming message didn't count as unread.
fn unread_skip(reason: &'static str) {
    use std::sync::Mutex;
    static COUNTS: Mutex<Vec<(&'static str, u32)>> = Mutex::new(Vec::new());
    let mut c = COUNTS.lock().unwrap();
    match c.iter_mut().find(|(r, _)| *r == reason) {
        Some(e) => e.1 += 1,
        None => c.push((reason, 1)),
    }
    let n = c.iter().find(|(r, _)| *r == reason).map_or(0, |e| e.1);
    eprintln!("unread: message not counted ({reason}), {n} so far");
}

#[cfg(test)]
mod pending_tests {
    use super::*;

    fn mine(id: &str, otid: &str, text: &str, ts: i64) -> Event {
        Event { kind: "message".into(), thread_id: "7".into(), sender_id: "1".into(), text: text.into(), ts_ms: ts, from_me: true, msg_id: id.into(), otid: otid.into(), ..Default::default() }
    }
    fn ids(st: &State) -> Vec<&str> {
        st.messages("7").iter().map(|m| m.id.as_str()).collect()
    }
    fn three_pending() -> State {
        let mut st = State::new();
        for (i, o) in ["11", "12", "13"].iter().enumerate() {
            st.apply(mine(&format!("otid:{o}"), o, &format!("m{i}"), 1000 + 3000 * i as i64));
        }
        st
    }

    #[test]
    fn quick_sends_show_at_once_in_order() {
        assert_eq!(ids(&three_pending()), ["otid:11", "otid:12", "otid:13"]);
    }

    #[test]
    fn late_and_out_of_order_echoes_replace_their_bubbles() {
        let mut st = three_pending();
        // Facebook's copies (server times a little later): the third first, the middle one last.
        st.apply(mine("mid.c", "13", "m2", 7050));
        st.apply(mine("mid.a", "11", "m0", 1040));
        assert_eq!(ids(&st), ["mid.a", "otid:12", "mid.c"]);
        st.apply(mine("mid.b", "12", "m1", 4080));
        assert_eq!(ids(&st), ["mid.a", "mid.b", "mid.c"]);
        // The same copy again (a later fetch) changes nothing.
        st.apply(mine("mid.b", "12", "m1", 4080));
        assert_eq!(ids(&st), ["mid.a", "mid.b", "mid.c"]);
    }

    #[test]
    fn sent_ack_names_the_bubble_but_never_overwrites_facebooks_copy() {
        let mut st = three_pending();
        let mut ack = mine("mid.a", "11", "m0", 1000);
        ack.name = "sent".into();
        st.apply(ack);
        assert_eq!(ids(&st), ["mid.a", "otid:12", "otid:13"]);
        st.apply(mine("mid.a", "11", "m0 with preview", 1040));
        let mut ack = mine("mid.a", "11", "m0", 1000);
        ack.name = "sent".into();
        st.apply(ack);
        assert_eq!(st.messages("7")[0].raw, "m0 with preview");
        assert_eq!(st.messages("7")[0].ts, 1040);
    }

    #[test]
    fn echo_without_otid_matches_same_text() {
        let mut st = three_pending();
        st.apply(mine("mid.b", "", "m1", 4100));
        assert_eq!(ids(&st), ["otid:11", "mid.b", "otid:13"]);
    }

    #[test]
    fn rejected_send_removes_only_its_bubble() {
        let mut st = three_pending();
        st.apply(Event { kind: "message_removed".into(), thread_id: "7".into(), msg_id: "otid:12".into(), ..Default::default() });
        assert_eq!(ids(&st), ["otid:11", "otid:13"]);
    }
}
