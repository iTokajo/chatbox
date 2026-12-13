//! Native audio/video playback: ffmpeg decodes on a worker thread, cpal plays the audio, and video
//! frames are shown on the audio clock (wall clock when there's no audio). Modeled on Slint's
//! `examples/ffmpeg`.
use ffmpeg_next as ffmpeg;
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_VIDEO_W: u32 = 1920;
const MAX_VIDEO_H: u32 = 1080;
const AUDIO_AHEAD_S: f64 = 0.6;
const VIDEO_QUEUE: usize = 6;

pub enum Cmd {
    TogglePause,
    Seek(f64), // 0..1 of the duration
    Volume(f32),
    Stop,
}

pub enum Update {
    Frame(SharedPixelBuffer<Rgba8Pixel>),
    /// Waiting for data (show a spinner) or not.
    Buffering(bool),
    Progress { pos: f64, duration: f64, playing: bool },
    Ended,
    Failed(String),
}

#[derive(Clone)]
pub struct Handle {
    tx: Sender<Cmd>,
}

impl Handle {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {}
}

/// Starts playing a file. `video` = false plays only the audio track (voice messages).
pub fn play(path: String, video: bool, volume: f32, on_update: impl Fn(Update) + Send + 'static) -> Handle {
    play_streams(path, None, None, None, video, volume, on_update)
}

/// Plays a local file or network stream; `audio` is a separate audio stream (YouTube serves
/// video and audio apart above 360p); `user_agent` is sent with network requests.
pub fn play_streams(
    path: String,
    audio: Option<String>,
    user_agent: Option<String>,
    headers: Option<String>,
    video: bool,
    volume: f32,
    on_update: impl Fn(Update) + Send + 'static,
) -> Handle {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("player".into())
        .spawn(move || {
            if let Err(e) = run(&path, audio.as_deref(), user_agent.as_deref(), headers.as_deref(), video, volume, &rx, &on_update) {
                on_update(Update::Failed(e));
            }
        })
        .expect("spawn player");
    Handle { tx }
}

struct Audio {
    ring: Arc<Mutex<VecDeque<f32>>>, // interleaved stereo f32
    played: Arc<AtomicU64>,          // frames played since `base`
    rate: u32,
    base: f64, // media time of the first frame after the last (re)start
    base_set: bool, // base taken from the first audio frame's timestamp (streams rarely start at 0)
    volume: Arc<AtomicU32>,
    paused: Arc<AtomicBool>,
    _stream: cpal::Stream,
}

impl Audio {
    fn clock(&self) -> f64 {
        self.base + self.played.load(Ordering::Relaxed) as f64 / self.rate as f64
    }
    fn buffered_s(&self) -> f64 {
        self.ring.lock().unwrap().len() as f64 / 2.0 / self.rate as f64
    }
    fn reset(&mut self, base: f64) {
        self.ring.lock().unwrap().clear();
        self.played.store(0, Ordering::Relaxed);
        self.base = base;
        self.base_set = false;
    }
}

fn open_audio(volume: f32) -> Result<Audio, String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let host = cpal::default_host();
    let dev = host.default_output_device().ok_or("no audio output")?;
    let cfg = dev.default_output_config().map_err(|e| e.to_string())?;
    let rate = cfg.sample_rate().0;
    let channels = cfg.channels() as usize;
    let ring = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(rate as usize * 4)));
    let played = Arc::new(AtomicU64::new(0));
    let vol = Arc::new(AtomicU32::new(volume.to_bits()));
    let paused = Arc::new(AtomicBool::new(false));
    let (r, p, v, pz) = (ring.clone(), played.clone(), vol.clone(), paused.clone());
    let config: cpal::StreamConfig = cfg.clone().into();
    let err = |e| eprintln!("audio output error: {e}");
    let stream = match cfg.sample_format() {
        cpal::SampleFormat::F32 => dev.build_output_stream(
            &config,
            move |out: &mut [f32], _| fill(out, channels, &r, &p, &v, &pz),
            err,
            None,
        ),
        other => return Err(format!("unsupported audio format {other:?}")),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(Audio { ring, played, rate, base: 0.0, base_set: false, volume: vol, paused, _stream: stream })
}

fn fill(out: &mut [f32], channels: usize, ring: &Mutex<VecDeque<f32>>, played: &AtomicU64, vol: &AtomicU32, paused: &AtomicBool) {
    if paused.load(Ordering::Relaxed) {
        out.fill(0.0);
        return;
    }
    let volume = f32::from_bits(vol.load(Ordering::Relaxed));
    let mut ring = ring.lock().unwrap();
    let mut frames = 0u64;
    for frame in out.chunks_mut(channels) {
        if ring.len() < 2 {
            frame.fill(0.0);
            continue;
        }
        let (l, r) = (ring.pop_front().unwrap() * volume, ring.pop_front().unwrap() * volume);
        frames += 1;
        match channels {
            1 => frame[0] = (l + r) * 0.5,
            _ => {
                frame[0] = l;
                frame[1] = r;
                for x in frame.iter_mut().skip(2) {
                    *x = 0.0;
                }
            }
        }
    }
    played.fetch_add(frames, Ordering::Relaxed);
}

fn open_input(src: &str, user_agent: Option<&str>, headers: Option<&str>) -> Result<ffmpeg::format::context::Input, String> {
    if src.starts_with("http://") || src.starts_with("https://") {
        let mut d = ffmpeg::Dictionary::new();
        if let Some(ua) = user_agent.filter(|u| !u.is_empty()) {
            d.set("user_agent", ua);
        }
        // Everything else yt-dlp says the stream needs (Accept, Referer, Origin...).
        if let Some(h) = headers.filter(|h| !h.is_empty()) {
            d.set("headers", h);
        }
        d.set("reconnect", "1");
        d.set("reconnect_streamed", "1");
        d.set("reconnect_delay_max", "5");
        d.set("multiple_requests", "1");
        // Start quickly: don't read much before playing.
        d.set("probesize", "1000000");
        d.set("analyzeduration", "1000000");
        ffmpeg::format::input_with_dictionary(&src, d).map_err(|e| format!("can't open stream: {e}"))
    } else {
        ffmpeg::format::input(&src).map_err(|e| format!("can't open: {e}"))
    }
}

fn run(path: &str, audio_src: Option<&str>, user_agent: Option<&str>, headers: Option<&str>, want_video: bool, volume: f32, rx: &Receiver<Cmd>, on_update: &dyn Fn(Update)) -> Result<(), String> {
    ffmpeg::init().map_err(|e| e.to_string())?;
    let t0 = Instant::now();
    let mut ictx = open_input(path, user_agent, headers)?;
    eprintln!("player: input opened in {} ms", t0.elapsed().as_millis());
    // Separate audio stream, if given.
    let mut actx = match audio_src {
        Some(a) => Some(open_input(a, user_agent, headers)?),
        None => None,
    };
    let duration = if ictx.duration() > 0 { ictx.duration() as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE) } else { 0.0 };

    let vinfo = if want_video {
        ictx.streams().best(ffmpeg::media::Type::Video).map(|s| (s.index(), s.time_base(), s.parameters()))
    } else {
        None
    };
    let ainfo = match actx.as_ref() {
        Some(a) => a.streams().best(ffmpeg::media::Type::Audio).map(|s| (s.index(), s.time_base(), s.parameters())),
        None => ictx.streams().best(ffmpeg::media::Type::Audio).map(|s| (s.index(), s.time_base(), s.parameters())),
    };
    if vinfo.is_none() && ainfo.is_none() {
        return Err("nothing to play".into());
    }

    let mut vdec = match &vinfo {
        Some((_, _, par)) => Some(
            ffmpeg::codec::context::Context::from_parameters(par.clone())
                .and_then(|c| c.decoder().video())
                .map_err(|e| format!("video decoder: {e}"))?,
        ),
        None => None,
    };
    let mut adec = match &ainfo {
        Some((_, _, par)) => ffmpeg::codec::context::Context::from_parameters(par.clone())
            .and_then(|c| c.decoder().audio())
            .ok(),
        None => None,
    };
    let mut audio = if adec.is_some() { open_audio(volume).ok() } else { None };
    if audio.is_none() {
        adec = None;
    }

    // Video scaler, fitted within MAX_VIDEO_W×MAX_VIDEO_H.
    // The scaler is built from the first decoded frame (and rebuilt if the format changes): with
    // HLS and quick probing the decoder's size/format can still be unknown when the input opens,
    // and a scaler made from those silently rejects every frame (audio-only playback).
    let mut scaler: Option<(ffmpeg::software::scaling::Context, ffmpeg::format::Pixel, u32, u32)> = None;
    let (mut out_w, mut out_h) = (0u32, 0u32);
    let mut resampler = match (&adec, &audio) {
        (Some(d), Some(a)) => {
            let layout = if d.channel_layout().is_empty() { ffmpeg::ChannelLayout::default(d.channels() as i32) } else { d.channel_layout() };
            Some(
                ffmpeg::software::resampling::Context::get(
                    d.format(),
                    layout,
                    d.rate(),
                    ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Packed),
                    ffmpeg::ChannelLayout::STEREO,
                    a.rate,
                )
                .map_err(|e| format!("resampler: {e}"))?,
            )
        }
        _ => None,
    };

    let vidx = vinfo.as_ref().map(|v| v.0);
    let vtb = vinfo.as_ref().map(|v| f64::from(v.1)).unwrap_or(0.0);
    let aidx = ainfo.as_ref().map(|a| a.0);
    let atb = ainfo.as_ref().map(|a| f64::from(a.1)).unwrap_or(0.0);

    let mut frames: VecDeque<(f64, SharedPixelBuffer<Rgba8Pixel>)> = VecDeque::new();
    let mut paused = false;
    let mut eof = false;
    let (mut eof_v, mut eof_a) = (false, false);
    let mut skip_before = 0.0f64; // drop decoded frames before this time (after a seek)
    // Start (and resume after a seek) only once the first video frame is decoded, so audio never
    // runs ahead alone; give up waiting after a few seconds and play what there is.
    let mut waiting_av = vdec.is_some();
    let mut wait_started = Instant::now();
    if waiting_av {
        if let Some(a) = &audio {
            a.paused.store(true, Ordering::Relaxed);
        }
        on_update(Update::Buffering(true));
    }
    let mut buffering = waiting_av;
    let mut stall_since: Option<Instant> = None;
    let t_open = Instant::now();
    let mut first_frame_logged = false;
    let mut seek_at: Option<Instant> = None;
    // Wall clock for files without audio.
    let mut wall_start = Instant::now();
    let mut wall_base = 0.0f64;
    let mut paused_at = 0.0f64;
    let mut last_progress = Instant::now() - Duration::from_secs(1);

    let clock = |audio: &Option<Audio>, wall_start: Instant, wall_base: f64| -> f64 {
        match audio {
            Some(a) => a.clock(),
            None => wall_base + wall_start.elapsed().as_secs_f64(),
        }
    };

    loop {
        // Commands
        loop {
            match rx.try_recv() {
                Ok(Cmd::Stop) | Err(TryRecvError::Disconnected) => return Ok(()),
                Ok(Cmd::TogglePause) => {
                    paused = !paused;
                    if let Some(a) = &audio {
                        a.paused.store(paused, Ordering::Relaxed);
                    }
                    if paused {
                        paused_at = clock(&audio, wall_start, wall_base);
                    } else {
                        wall_base = paused_at;
                        wall_start = Instant::now();
                    }
                    on_update(Update::Progress { pos: paused_at.max(0.0), duration, playing: !paused });
                }
                Ok(Cmd::Volume(v)) => {
                    if let Some(a) = &audio {
                        a.volume.store(v.to_bits(), Ordering::Relaxed);
                    }
                }
                Ok(Cmd::Seek(f)) => {
                    let target = (f.clamp(0.0, 1.0) * duration).max(0.0);
                    let ts = (target * f64::from(ffmpeg::ffi::AV_TIME_BASE)) as i64;
                    if let Some(a) = actx.as_mut() {
                        let _ = a.seek(ts, ..ts);
                    }
                    eof_v = false;
                    eof_a = false;
                    if ictx.seek(ts, ..ts).is_ok() {
                        if let Some(d) = vdec.as_mut() {
                            d.flush();
                        }
                        if let Some(d) = adec.as_mut() {
                            d.flush();
                        }
                        frames.clear();
                        if let Some(a) = audio.as_mut() {
                            a.reset(target);
                        }
                        wall_base = target;
                        wall_start = Instant::now();
                        paused_at = target;
                        skip_before = target;
                        eof = false;
                        seek_at = Some(Instant::now());
                        if vdec.is_some() {
                            waiting_av = true;
                            wait_started = Instant::now();
                            if let Some(a) = &audio {
                                a.paused.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if paused {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }

        // Decode until there's enough buffered.
        let need_audio = audio.as_ref().map_or(false, |a| a.buffered_s() < AUDIO_AHEAD_S);
        let need_video = vdec.is_some() && frames.len() < VIDEO_QUEUE;
        if !eof && (need_audio || need_video) {
            let mut packet = ffmpeg::Packet::empty();
            // With a separate audio input, read from it when audio runs low.
            let from_audio = actx.is_some() && !eof_a && (need_audio || eof_v);
            let read = if from_audio { packet.read(actx.as_mut().unwrap()) } else if eof_v { Err(ffmpeg::Error::Eof) } else { packet.read(&mut ictx) };
            match read {
                Ok(()) => {
                    let si = packet.stream();
                    let is_video = !from_audio && Some(si) == vidx;
                    let is_audio = if actx.is_some() { from_audio && Some(si) == aidx } else { Some(si) == aidx };
                    if is_video {
                        let d = vdec.as_mut().unwrap();
                        if d.send_packet(&packet).is_ok() {
                            let mut f = ffmpeg::frame::Video::empty();
                            while d.receive_frame(&mut f).is_ok() {
                                let pts = f.timestamp().or(f.pts()).unwrap_or(0) as f64 * vtb;
                                if pts + 0.05 < skip_before {
                                    continue;
                                }
                                let (fmt, fw, fh) = (f.format(), f.width(), f.height());
                                if fw == 0 || fh == 0 {
                                    continue;
                                }
                                if scaler.as_ref().map_or(true, |(_, pf, pw, ph)| *pf != fmt || *pw != fw || *ph != fh) {
                                    let sc = (MAX_VIDEO_W as f64 / fw as f64).min(MAX_VIDEO_H as f64 / fh as f64).min(1.0);
                                    out_w = ((fw as f64 * sc) as u32).max(2) & !1;
                                    out_h = ((fh as f64 * sc) as u32).max(2) & !1;
                                    match ffmpeg::software::scaling::Context::get(fmt, fw, fh, ffmpeg::format::Pixel::RGBA, out_w, out_h, ffmpeg::software::scaling::Flags::BILINEAR) {
                                        Ok(ctx) => scaler = Some((ctx, fmt, fw, fh)),
                                        Err(e) => {
                                            eprintln!("player: scaler for {fmt:?} {fw}x{fh} failed: {e}");
                                            continue;
                                        }
                                    }
                                }
                                let mut rgba = ffmpeg::frame::Video::empty();
                                if scaler.as_mut().unwrap().0.run(&f, &mut rgba).is_ok() {
                                    frames.push_back((pts, to_buffer(&rgba, out_w, out_h)));
                                    if let Some(t) = seek_at.take() {
                                        eprintln!("player: first frame after seek in {} ms", t.elapsed().as_millis());
                                    }
                                    if !first_frame_logged {
                                        first_frame_logged = true;
                                        eprintln!("player: first video frame decoded {} ms after open", t_open.elapsed().as_millis());
                                    }
                                }
                            }
                        }
                    } else if is_audio && adec.is_some() {
                        let d = adec.as_mut().unwrap();
                        if d.send_packet(&packet).is_ok() {
                            let mut f = ffmpeg::frame::Audio::empty();
                            while d.receive_frame(&mut f).is_ok() {
                                let pts = f.timestamp().or(f.pts()).unwrap_or(0) as f64 * atb;
                                if pts + 0.05 < skip_before {
                                    continue;
                                }
                                let mut out = ffmpeg::frame::Audio::empty();
                                if resampler.as_mut().unwrap().run(&f, &mut out).is_ok() && out.samples() > 0 {
                                    let n = out.samples() * 2;
                                    let bytes = out.data(0);
                                    let samples = unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const f32, n.min(bytes.len() / 4)) };
                                    let a = audio.as_mut().unwrap();
                                    if !a.base_set {
                                        // The clock starts at the stream's own time, not 0, so video
                                        // frames (same timeline) line up with it.
                                        let filled = a.ring.lock().unwrap().is_empty();
                                        if filled {
                                            a.base = pts;
                                            a.played.store(0, Ordering::Relaxed);
                                        }
                                        a.base_set = true;
                                    }
                                    a.ring.lock().unwrap().extend(samples.iter().copied());
                                }
                            }
                        }
                    }
                }
                Err(ffmpeg::Error::Eof) => {
                    if from_audio {
                        eof_a = true;
                    } else {
                        eof_v = true;
                    }
                    eof = eof_v && (actx.is_none() || eof_a);
                }
                Err(_) => {}
            }
            if need_audio || frames.is_empty() {
                continue;
            }
        }

        if waiting_av {
            let audio_ready = audio.as_ref().map_or(true, |a| a.base_set);
            if (!frames.is_empty() && audio_ready) || wait_started.elapsed() > Duration::from_secs(5) || eof {
                waiting_av = false;
                if let Some(a) = audio.as_mut() {
                    // Align the audio clock with the first frame if audio started earlier.
                    if let Some((p, _)) = frames.front() {
                        if !a.base_set || (a.base - p).abs() > 1.0 {
                            a.base = *p;
                        }
                    }
                    a.paused.store(paused, Ordering::Relaxed);
                }
                wall_base = frames.front().map_or(wall_base, |f| f.0);
                wall_start = Instant::now();
                if buffering {
                    buffering = false;
                    on_update(Update::Buffering(false));
                }
            } else {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
        }
        // Stalls: video expected but nothing decoded for a while.
        if vdec.is_some() && frames.is_empty() && !eof {
            let since = *stall_since.get_or_insert_with(Instant::now);
            if !buffering && since.elapsed() > Duration::from_millis(400) {
                buffering = true;
                on_update(Update::Buffering(true));
            }
        } else {
            stall_since = None;
            if buffering {
                buffering = false;
                on_update(Update::Buffering(false));
            }
        }
        let audio_drained = audio.as_ref().map_or(true, |a| a.ring.lock().unwrap().is_empty());
        // At the end the audio clock stops; let any remaining frames run out on their own.
        let now = if eof && audio_drained && audio.is_some() {
            frames.front().map_or(duration, |f| f.0)
        } else {
            clock(&audio, wall_start, wall_base)
        };
        // Present the video frame that's due; drop late ones.
        while frames.len() > 1 && frames[1].0 <= now {
            frames.pop_front();
        }
        if let Some((pts, _)) = frames.front() {
            if *pts <= now + 0.005 {
                let (_, buf) = frames.pop_front().unwrap();
                on_update(Update::Frame(buf));
            }
        }
        if last_progress.elapsed() >= Duration::from_millis(200) {
            last_progress = Instant::now();
            on_update(Update::Progress { pos: now.max(0.0).min(duration.max(now)), duration, playing: true });
        }
        let audio_done = audio.as_ref().map_or(true, |a| a.ring.lock().unwrap().is_empty());
        if eof && frames.is_empty() && audio_done {
            on_update(Update::Progress { pos: duration, duration, playing: false });
            on_update(Update::Ended);
            // Wait for a seek (replay) or stop.
            match rx.recv() {
                Ok(Cmd::Seek(f)) => {
                    let target = f.clamp(0.0, 1.0) * duration;
                    let ts = (target * f64::from(ffmpeg::ffi::AV_TIME_BASE)) as i64;
                    let _ = ictx.seek(ts, ..ts);
                    if let Some(a) = actx.as_mut() {
                        let _ = a.seek(ts, ..ts);
                    }
                    eof_v = false;
                    eof_a = false;
                    if let Some(d) = vdec.as_mut() {
                        d.flush();
                    }
                    if let Some(d) = adec.as_mut() {
                        d.flush();
                    }
                    if let Some(a) = audio.as_mut() {
                        a.reset(target);
                        a.paused.store(false, Ordering::Relaxed);
                    }
                    wall_base = target;
                    wall_start = Instant::now();
                    skip_before = target;
                    eof = false;
                    paused = false;
                }
                Ok(Cmd::TogglePause) => {
                    let _ = ictx.seek(0, ..0);
                    if let Some(a) = actx.as_mut() {
                        let _ = a.seek(0, ..0);
                    }
                    eof_v = false;
                    eof_a = false;
                    if let Some(d) = vdec.as_mut() {
                        d.flush();
                    }
                    if let Some(d) = adec.as_mut() {
                        d.flush();
                    }
                    if let Some(a) = audio.as_mut() {
                        a.reset(0.0);
                    }
                    wall_base = 0.0;
                    wall_start = Instant::now();
                    skip_before = 0.0;
                    eof = false;
                }
                _ => return Ok(()),
            }
            continue;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn to_buffer(frame: &ffmpeg::frame::Video, w: u32, h: u32) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let stride = frame.stride(0);
    let data = frame.data(0);
    let dst = buf.make_mut_bytes();
    let row = w as usize * 4;
    for y in 0..h as usize {
        let s = y * stride;
        dst[y * row..(y + 1) * row].copy_from_slice(&data[s..s + row]);
    }
    buf
}

pub fn fmt_time(s: f64) -> String {
    let s = s.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// Decodes the first video frame of a file, scaled to fit `max` px (for thumbnails).
pub fn first_frame(path: &str, max: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    ffmpeg::init().ok()?;
    let mut ictx = ffmpeg::format::input(&path).ok()?;
    let (idx, par) = ictx.streams().best(ffmpeg::media::Type::Video).map(|s| (s.index(), s.parameters()))?;
    let mut dec = ffmpeg::codec::context::Context::from_parameters(par).ok()?.decoder().video().ok()?;
    let mut f = ffmpeg::frame::Video::empty();
    for (stream, packet) in ictx.packets() {
        if stream.index() != idx || dec.send_packet(&packet).is_err() {
            continue;
        }
        if dec.receive_frame(&mut f).is_ok() && f.width() > 0 {
            let (w, h) = (f.width(), f.height());
            let sc = (max as f64 / w as f64).min(max as f64 / h as f64).min(1.0);
            let (ow, oh) = (((w as f64 * sc) as u32).max(2) & !1, ((h as f64 * sc) as u32).max(2) & !1);
            let mut sws = ffmpeg::software::scaling::Context::get(f.format(), w, h, ffmpeg::format::Pixel::RGBA, ow, oh, ffmpeg::software::scaling::Flags::BILINEAR).ok()?;
            let mut rgba = ffmpeg::frame::Video::empty();
            sws.run(&f, &mut rgba).ok()?;
            return Some(to_buffer(&rgba, ow, oh));
        }
    }
    None
}
