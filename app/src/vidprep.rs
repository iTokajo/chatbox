//! Videos are made phone-safe before sending: an MP4 (H.264 yuv420p up to 1080p, AAC audio,
//! constant frame rate, index at the front) under the 100 MB limit. macOS screen recordings
//! (.mov, Retina-sized, variable frame rate, index at the end) didn't download in the Messenger
//! phone apps as sent.
//!
//! - Already safe (MP4, H.264, fits, index first): sent as is.
//! - Right codecs in the wrong box (.mov, or index at the end): copied into an MP4, no re-encode.
//! - Anything else: converted.
//!
//! Also measures what the message needs: size, length and a JPEG first frame.

use ffmpeg_next as ffmpeg;
use ffmpeg::{codec, encoder, format, frame, media, software, Dictionary, Packet, Rational};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Largest size sent (the upload limit is 100 MB; a little room for the container).
const BUDGET_BYTES: f64 = 95.0 * 1024.0 * 1024.0;
const AUDIO_BPS: usize = 128_000;
const FPS: i32 = 30;

/// A video ready to send, and where its temporary files are.
#[derive(Debug)]
pub struct Prepared {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub seconds: f64,
    pub thumb: Option<PathBuf>,
    /// What was done: "as-is", "remuxed" or "converted".
    #[allow(dead_code)]
    pub how: &'static str,
    dir: PathBuf,
}

impl Prepared {
    /// Removes the temporary files (the converted copy and the thumbnail).
    pub fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Is this a video file (by its name)?
pub fn is_video(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("mov" | "mp4" | "m4v" | "mkv" | "webm" | "avi" | "3gp" | "mpg" | "mpeg" | "wmv" | "flv" | "ts" | "mts")
    )
}

/// What the source looks like.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub mp4_name: bool,
    pub index_first: bool,
    pub h264: bool,
    pub yuv420p: bool,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub audio: Option<bool>, // None: no audio; Some(true): AAC; Some(false): other
    pub seconds: f64,
}

#[derive(Debug, PartialEq)]
pub enum Plan {
    AsIs,
    Remux,
    Convert,
}

/// Output size: fits in 1920×1080 (either way round), keeps the shape, even numbers.
pub fn fit(w: u32, h: u32, long: u32, short: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (w, h);
    }
    let (lw, sh) = if w >= h { (long, short) } else { (short, long) };
    let s = (lw as f64 / w as f64).min(sh as f64 / h as f64).min(1.0);
    let even = |v: f64| ((v.round() as u32) / 2 * 2).max(2);
    (even(w as f64 * s), even(h as f64 * s))
}

pub fn plan(p: &Probe) -> Plan {
    let fits = p.width % 2 == 0 && p.height % 2 == 0 && fit(p.width, p.height, 1920, 1080) == (p.width, p.height);
    let codecs_ok = p.h264 && p.yuv420p && fits && p.fps > 0.0 && p.fps <= 60.5 && p.audio != Some(false);
    if !codecs_ok {
        Plan::Convert
    } else if p.mp4_name && p.index_first {
        Plan::AsIs
    } else {
        Plan::Remux
    }
}

/// Video bitrate for this output size and length, or None if it can't fit the limit.
pub fn video_bitrate(w: u32, h: u32, seconds: f64, has_audio: bool) -> Option<usize> {
    let base: usize = if w * h > 1280 * 720 { 5_000_000 } else { 3_000_000 };
    if seconds <= 0.0 {
        return Some(base);
    }
    let audio = if has_audio { AUDIO_BPS as f64 } else { 0.0 };
    let budget = BUDGET_BYTES * 8.0 / seconds * 0.95 - audio;
    if budget < 250_000.0 {
        return None;
    }
    Some(base.min(budget as usize))
}

/// Is the MP4/MOV index (moov) before the media (mdat)?
fn index_first(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut pos = 0u64;
    let mut hdr = [0u8; 16];
    use std::io::Seek;
    while pos + 8 <= len {
        if f.seek(std::io::SeekFrom::Start(pos)).is_err() || f.read_exact(&mut hdr[..8]).is_err() {
            return false;
        }
        let mut size = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let kind: [u8; 4] = [hdr[4], hdr[5], hdr[6], hdr[7]];
        if size == 1 {
            if f.read_exact(&mut hdr[8..16]).is_err() {
                return false;
            }
            size = u64::from_be_bytes(hdr[8..16].try_into().unwrap());
        } else if size == 0 {
            size = len - pos;
        }
        match &kind {
            b"moov" => return true,
            b"mdat" => return false,
            _ => {}
        }
        if size < 8 {
            return false;
        }
        pos += size;
    }
    false
}

pub fn probe(path: &Path) -> Result<Probe, String> {
    ffmpeg::init().map_err(|e| e.to_string())?;
    // Keep the encoders' statistics out of the log.
    if matches!(ffmpeg::log::get_level(), Ok(ffmpeg::log::Level::Info)) {
        ffmpeg::log::set_level(ffmpeg::log::Level::Error);
    }
    let ictx = format::input(&path).map_err(|e| format!("can't open the video: {e}"))?;
    let v = ictx.streams().best(media::Type::Video).ok_or("no video in the file")?;
    let par = v.parameters();
    let dec = codec::context::Context::from_parameters(par.clone()).and_then(|c| c.decoder().video()).map_err(|e| e.to_string())?;
    let afr = v.avg_frame_rate();
    let fps = if afr.denominator() != 0 { afr.numerator() as f64 / afr.denominator() as f64 } else { 0.0 };
    let audio = ictx.streams().best(media::Type::Audio).map(|a| a.parameters().id() == codec::Id::AAC);
    let seconds = if ictx.duration() > 0 { ictx.duration() as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE) } else { 0.0 };
    let ext = path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
    Ok(Probe {
        mp4_name: ext == "mp4" || ext == "m4v",
        index_first: index_first(path),
        h264: par.id() == codec::Id::H264,
        yuv420p: dec.format() == format::Pixel::YUV420P,
        width: dec.width(),
        height: dec.height(),
        fps,
        audio,
        seconds,
    })
}

/// Makes the video phone-safe. `progress` gets 0.0–1.0 while converting; setting `cancel` stops.
pub fn prepare(src: &Path, progress: &mut dyn FnMut(f32), cancel: &AtomicBool) -> Result<Prepared, String> {
    let p = probe(src)?;
    let dir = std::env::temp_dir().join("courier-send").join(format!("{}-{}", std::process::id(), chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let stem = src.file_stem().and_then(|s| s.to_str()).filter(|s| !s.is_empty()).unwrap_or("video");
    let out = dir.join(format!("{stem}.mp4"));
    let how = plan(&p);
    let started = std::time::Instant::now();
    let result = match how {
        Plan::AsIs => Ok((src.to_path_buf(), p.width, p.height, "as-is")),
        Plan::Remux => remux(src, &out, cancel).map(|_| (out.clone(), p.width, p.height, "remuxed")),
        Plan::Convert => convert(src, &out, &p, progress, cancel).map(|(w, h)| (out.clone(), w, h, "converted")),
    };
    let (path, width, height, how) = match result {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
    };
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if size as f64 > 100.0 * 1024.0 * 1024.0 {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(format!("still too large after converting ({:.0} MB; the limit is 100 MB)", size as f64 / 1048576.0));
    }
    let thumb_path = dir.join("thumb.jpg");
    let thumb = first_frame_jpeg(&path, &thumb_path).ok().map(|_| thumb_path);
    eprintln!(
        "video: {how} {}x{} {:.0} fps {}→ {width}x{height}, {:.1} s, {:.1} MB, thumbnail {}, {} ms",
        p.width,
        p.height,
        p.fps,
        if p.h264 { "h264 " } else { "" },
        p.seconds,
        size as f64 / 1048576.0,
        thumb.is_some(),
        started.elapsed().as_millis()
    );
    progress(1.0);
    Ok(Prepared { path, width, height, seconds: p.seconds, thumb, how, dir })
}

fn err(e: ffmpeg::Error) -> String {
    e.to_string()
}

/// Copies H.264/AAC streams into an MP4 with the index first.
fn remux(src: &Path, out: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let mut ictx = format::input(&src).map_err(err)?;
    let mut octx = format::output_as(&out, "mp4").map_err(err)?;
    let mut map: Vec<Option<usize>> = vec![None; ictx.nb_streams() as usize];
    let vbest = ictx.streams().best(media::Type::Video).map(|s| s.index());
    let abest = ictx.streams().best(media::Type::Audio).map(|s| s.index());
    let mut n = 0;
    for ist in ictx.streams() {
        if Some(ist.index()) != vbest && Some(ist.index()) != abest {
            continue;
        }
        let mut ost = octx.add_stream(encoder::find(codec::Id::None)).map_err(err)?;
        ost.set_parameters(ist.parameters());
        unsafe {
            (*ost.parameters().as_mut_ptr()).codec_tag = 0;
        }
        map[ist.index()] = Some(n);
        n += 1;
    }
    let mut opts = Dictionary::new();
    opts.set("movflags", "+faststart");
    octx.write_header_with(opts).map_err(err)?;
    for (ist, mut pkt) in ictx.packets() {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let Some(o) = map[ist.index()] else { continue };
        let otb = octx.stream(o).unwrap().time_base();
        pkt.rescale_ts(ist.time_base(), otb);
        pkt.set_position(-1);
        pkt.set_stream(o);
        pkt.write_interleaved(&mut octx).map_err(err)?;
    }
    octx.write_trailer().map_err(err)
}

/// H.264 encoders to try, best first (whichever this ffmpeg has).
const H264_ENCODERS: [&str; 4] = ["libx264", "h264_videotoolbox", "h264_mf", "libopenh264"];

fn convert(src: &Path, out: &Path, p: &Probe, progress: &mut dyn FnMut(f32), cancel: &AtomicBool) -> Result<(u32, u32), String> {
    let mut ictx = format::input(&src).map_err(err)?;
    let mut octx = format::output_as(&out, "mp4").map_err(err)?;
    let global = octx.format().flags().contains(format::Flags::GLOBAL_HEADER);

    // Size and bitrate: 1080p while the length allows a good bitrate, else 720p.
    let (mut ow, mut oh) = fit(p.width, p.height, 1920, 1080);
    let has_audio = p.audio.is_some();
    let mut vbps = video_bitrate(ow, oh, p.seconds, has_audio).ok_or_else(|| format!("too long to send as a video ({:.0} min)", p.seconds / 60.0))?;
    if vbps < 1_500_000 && ow * oh > 1280 * 720 {
        (ow, oh) = fit(p.width, p.height, 1280, 720);
        vbps = video_bitrate(ow, oh, p.seconds, has_audio).unwrap_or(vbps);
    }

    // Video: decoder → fps/scale/yuv420p → H.264.
    let vist = ictx.streams().best(media::Type::Video).ok_or("no video")?;
    let (vidx, vtb) = (vist.index(), vist.time_base());
    let mut vdec = codec::context::Context::from_parameters(vist.parameters()).and_then(|c| c.decoder().video()).map_err(err)?;
    let sar = vdec.aspect_ratio();
    let sar = if sar.numerator() <= 0 || sar.denominator() <= 0 { Rational(1, 1) } else { sar };
    let pixfmt: ffmpeg::ffi::AVPixelFormat = vdec.format().into();
    let mut vgraph = ffmpeg::filter::Graph::new();
    let args = format!(
        "video_size={}x{}:pix_fmt={}:time_base={}/{}:pixel_aspect={}/{}",
        vdec.width(),
        vdec.height(),
        pixfmt as i32,
        vtb.numerator(),
        vtb.denominator(),
        sar.numerator(),
        sar.denominator()
    );
    vgraph.add(&ffmpeg::filter::find("buffer").ok_or("no buffer filter")?, "in", &args).map_err(err)?;
    vgraph.add(&ffmpeg::filter::find("buffersink").ok_or("no buffersink filter")?, "out", "").map_err(err)?;
    vgraph
        .output("in", 0)
        .and_then(|o| o.input("out", 0))
        .and_then(|o| o.parse(&format!("fps={FPS},scale={ow}:{oh}:flags=bicubic,setsar=1,format=yuv420p")))
        .map_err(err)?;
    vgraph.validate().map_err(err)?;
    let vtb_out = vgraph.get("out").unwrap().sink().time_base();

    let (venc_codec, venc_name) = H264_ENCODERS
        .iter()
        .find_map(|n| encoder::find_by_name(n).map(|c| (c, *n)))
        .ok_or("no H.264 encoder in this build")?;
    let mut vost = octx.add_stream(venc_codec).map_err(err)?;
    let vost_idx = vost.index();
    let mut venc = codec::context::Context::new_with_codec(venc_codec).encoder().video().map_err(err)?;
    venc.set_width(ow);
    venc.set_height(oh);
    venc.set_format(format::Pixel::YUV420P);
    venc.set_time_base(vtb_out);
    venc.set_frame_rate(Some(Rational(FPS, 1)));
    venc.set_aspect_ratio(Rational(1, 1));
    venc.set_bit_rate(vbps);
    venc.set_max_bit_rate(vbps * 3 / 2);
    venc.set_gop(FPS as u32 * 2);
    if global {
        venc.set_flags(codec::Flags::GLOBAL_HEADER);
    }
    let mut vopts = Dictionary::new();
    match venc_name {
        "libx264" => {
            vopts.set("preset", "veryfast");
            vopts.set("profile", "high");
        }
        "h264_videotoolbox" => {
            vopts.set("profile", "high");
        }
        _ => {}
    }
    let mut venc = venc.open_with(vopts).map_err(err)?;
    vost.set_parameters(&venc);
    unsafe {
        (*vost.parameters().as_mut_ptr()).codec_tag = 0;
    }

    // Audio: decoder → 48 kHz stereo float planar in 1024-sample frames → AAC.
    struct Audio {
        idx: usize,
        tb: Rational,
        dec: ffmpeg::decoder::Audio,
        graph: ffmpeg::filter::Graph,
        enc: ffmpeg::encoder::Audio,
        ost: usize,
    }
    let mut audio: Option<Audio> = None;
    if let Some(aist) = ictx.streams().best(media::Type::Audio) {
        let adec = codec::context::Context::from_parameters(aist.parameters()).and_then(|c| c.decoder().audio()).map_err(err)?;
        let acodec = encoder::find(codec::Id::AAC).ok_or("no AAC encoder in this build")?;
        let mut aost = octx.add_stream(acodec).map_err(err)?;
        let aost_idx = aost.index();
        let mut aenc = codec::context::Context::new_with_codec(acodec).encoder().audio().map_err(err)?;
        aenc.set_rate(48_000);
        aenc.set_channel_layout(ffmpeg::ChannelLayout::STEREO);
        aenc.set_format(format::Sample::F32(format::sample::Type::Planar));
        aenc.set_bit_rate(AUDIO_BPS);
        aenc.set_time_base(Rational(1, 48_000));
        if global {
            aenc.set_flags(codec::Flags::GLOBAL_HEADER);
        }
        let aenc = aenc.open_with(Dictionary::new()).map_err(err)?;
        aost.set_parameters(&aenc);
        unsafe {
            (*aost.parameters().as_mut_ptr()).codec_tag = 0;
        }
        let layout = if adec.channel_layout().is_empty() { ffmpeg::ChannelLayout::default(adec.channels() as i32) } else { adec.channel_layout() };
        let atb = aist.time_base();
        let mut graph = ffmpeg::filter::Graph::new();
        let args = format!(
            "time_base={}/{}:sample_rate={}:sample_fmt={}:channel_layout=0x{:x}",
            atb.numerator(),
            atb.denominator(),
            adec.rate(),
            adec.format().name(),
            layout.bits()
        );
        graph.add(&ffmpeg::filter::find("abuffer").ok_or("no abuffer filter")?, "in", &args).map_err(err)?;
        graph.add(&ffmpeg::filter::find("abuffersink").ok_or("no abuffersink filter")?, "out", "").map_err(err)?;
        graph
            .output("in", 0)
            .and_then(|o| o.input("out", 0))
            .and_then(|o| o.parse("aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo"))
            .map_err(err)?;
        graph.validate().map_err(err)?;
        graph.get("out").unwrap().sink().set_frame_size(aenc.frame_size());
        audio = Some(Audio { idx: aist.index(), tb: atb, dec: adec, graph, enc: aenc, ost: aost_idx });
    }

    let mut opts = Dictionary::new();
    opts.set("movflags", "+faststart");
    octx.write_header_with(opts).map_err(err)?;
    let vost_tb = octx.stream(vost_idx).unwrap().time_base();
    let aost_tb = audio.as_ref().map(|a| octx.stream(a.ost).unwrap().time_base());

    let mut last_pct = -1i32;
    let total = p.seconds.max(0.1);

    // Helpers that drain each stage into the file.
    fn drain_video(graph: &mut ffmpeg::filter::Graph, enc: &mut ffmpeg::encoder::Video, octx: &mut format::context::Output, ost: usize, enc_tb: Rational, ost_tb: Rational) -> Result<(), String> {
        let mut f = frame::Video::empty();
        while graph.get("out").unwrap().sink().frame(&mut f).is_ok() {
            f.set_kind(ffmpeg::picture::Type::None);
            enc.send_frame(&f).map_err(err)?;
            write_packets_v(enc, octx, ost, enc_tb, ost_tb)?;
        }
        Ok(())
    }
    fn write_packets_v(enc: &mut ffmpeg::encoder::Video, octx: &mut format::context::Output, ost: usize, enc_tb: Rational, ost_tb: Rational) -> Result<(), String> {
        let mut pkt = Packet::empty();
        while enc.receive_packet(&mut pkt).is_ok() {
            pkt.set_stream(ost);
            pkt.rescale_ts(enc_tb, ost_tb);
            pkt.write_interleaved(octx).map_err(err)?;
        }
        Ok(())
    }
    fn drain_audio(a: &mut Audio, octx: &mut format::context::Output, ost_tb: Rational) -> Result<(), String> {
        let mut f = frame::Audio::empty();
        while a.graph.get("out").unwrap().sink().frame(&mut f).is_ok() {
            a.enc.send_frame(&f).map_err(err)?;
            write_packets_a(a, octx, ost_tb)?;
        }
        Ok(())
    }
    fn write_packets_a(a: &mut Audio, octx: &mut format::context::Output, ost_tb: Rational) -> Result<(), String> {
        let mut pkt = Packet::empty();
        while a.enc.receive_packet(&mut pkt).is_ok() {
            pkt.set_stream(a.ost);
            pkt.rescale_ts(Rational(1, 48_000), ost_tb);
            pkt.write_interleaved(octx).map_err(err)?;
        }
        Ok(())
    }

    for (ist, pkt) in ictx.packets() {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        if ist.index() == vidx {
            vdec.send_packet(&pkt).map_err(err)?;
            let mut f = frame::Video::empty();
            while vdec.receive_frame(&mut f).is_ok() {
                let ts = f.timestamp();
                f.set_pts(ts);
                if let Some(ts) = ts {
                    let done = ts as f64 * vtb.numerator() as f64 / vtb.denominator() as f64 / total;
                    let pct = (done.clamp(0.0, 0.99) * 100.0) as i32;
                    if pct != last_pct {
                        last_pct = pct;
                        progress(pct as f32 / 100.0);
                    }
                }
                vgraph.get("in").unwrap().source().add(&f).map_err(err)?;
                drain_video(&mut vgraph, &mut venc, &mut octx, vost_idx, vtb_out, vost_tb)?;
            }
        } else if let Some(a) = audio.as_mut().filter(|a| a.idx == ist.index()) {
            a.dec.send_packet(&pkt).map_err(err)?;
            let mut f = frame::Audio::empty();
            while a.dec.receive_frame(&mut f).is_ok() {
                let ts = f.timestamp();
                f.set_pts(ts);
                a.graph.get("in").unwrap().source().add(&f).map_err(err)?;
                drain_audio(a, &mut octx, aost_tb.unwrap())?;
            }
        }
    }
    // Flush everything.
    vdec.send_eof().map_err(err)?;
    let mut f = frame::Video::empty();
    while vdec.receive_frame(&mut f).is_ok() {
        let ts = f.timestamp();
        f.set_pts(ts);
        vgraph.get("in").unwrap().source().add(&f).map_err(err)?;
    }
    vgraph.get("in").unwrap().source().flush().map_err(err)?;
    drain_video(&mut vgraph, &mut venc, &mut octx, vost_idx, vtb_out, vost_tb)?;
    venc.send_eof().map_err(err)?;
    write_packets_v(&mut venc, &mut octx, vost_idx, vtb_out, vost_tb)?;
    if let Some(a) = audio.as_mut() {
        let _ = a.tb;
        a.dec.send_eof().map_err(err)?;
        let mut f = frame::Audio::empty();
        while a.dec.receive_frame(&mut f).is_ok() {
            let ts = f.timestamp();
            f.set_pts(ts);
            a.graph.get("in").unwrap().source().add(&f).map_err(err)?;
        }
        a.graph.get("in").unwrap().source().flush().map_err(err)?;
        drain_audio(a, &mut octx, aost_tb.unwrap())?;
        a.enc.send_eof().map_err(err)?;
        write_packets_a(a, &mut octx, aost_tb.unwrap())?;
    }
    octx.write_trailer().map_err(err)?;
    Ok((ow, oh))
}

/// The first frame as a JPEG, at most 960 px on its long side.
fn first_frame_jpeg(video: &Path, out: &Path) -> Result<(), String> {
    let mut ictx = format::input(&video).map_err(err)?;
    let vist = ictx.streams().best(media::Type::Video).ok_or("no video")?;
    let idx = vist.index();
    let mut dec = codec::context::Context::from_parameters(vist.parameters()).and_then(|c| c.decoder().video()).map_err(err)?;
    let (tw, th) = fit(dec.width(), dec.height(), 960, 960);
    let mut got = frame::Video::empty();
    let mut have = false;
    for (s, pkt) in ictx.packets() {
        if s.index() != idx {
            continue;
        }
        let _ = dec.send_packet(&pkt);
        if dec.receive_frame(&mut got).is_ok() {
            have = true;
            break;
        }
    }
    if !have {
        let _ = dec.send_eof();
        have = dec.receive_frame(&mut got).is_ok();
    }
    if !have {
        return Err("no frame".into());
    }
    let mut sc = software::scaling::Context::get(got.format(), got.width(), got.height(), format::Pixel::RGB24, tw, th, software::scaling::Flags::BILINEAR).map_err(err)?;
    let mut rgb = frame::Video::empty();
    sc.run(&got, &mut rgb).map_err(err)?;
    let stride = rgb.stride(0);
    let data = rgb.data(0);
    let mut buf = Vec::with_capacity((tw * th * 3) as usize);
    for y in 0..th as usize {
        buf.extend_from_slice(&data[y * stride..y * stride + tw as usize * 3]);
    }
    let img = image::RgbImage::from_raw(tw, th, buf).ok_or("bad frame")?;
    let mut f = std::fs::File::create(out).map_err(|e| e.to_string())?;
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut f, 80).encode_image(&img).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(w: u32, h: u32) -> Probe {
        Probe { mp4_name: true, index_first: true, h264: true, yuv420p: true, width: w, height: h, fps: 30.0, audio: Some(true), seconds: 10.0 }
    }

    #[test]
    fn retina_screen_recording_is_fitted_to_1080p() {
        assert_eq!(fit(3456, 2234, 1920, 1080), (1670, 1080));
        assert_eq!(fit(2234, 3456, 1920, 1080), (1080, 1670));
        assert_eq!(fit(1280, 720, 1920, 1080), (1280, 720));
        assert_eq!(fit(1001, 601, 1920, 1080), (1000, 600));
    }

    #[test]
    fn phone_safe_mp4_goes_as_is() {
        assert_eq!(plan(&probe(1280, 720)), Plan::AsIs);
    }

    #[test]
    fn mov_or_index_at_the_end_is_only_remuxed() {
        let mut p = probe(1920, 1080);
        p.mp4_name = false;
        assert_eq!(plan(&p), Plan::Remux);
        let mut p = probe(1920, 1080);
        p.index_first = false;
        assert_eq!(plan(&p), Plan::Remux);
    }

    #[test]
    fn screen_recording_is_converted() {
        // What macOS screen recording makes: H.264 in .mov at Retina size, ~46 fps average.
        let p = Probe { mp4_name: false, index_first: false, h264: true, yuv420p: true, width: 3456, height: 2234, fps: 46.4, audio: None, seconds: 3.0 };
        assert_eq!(plan(&p), Plan::Convert);
        let mut p = probe(1280, 720);
        p.h264 = false; // HEVC
        assert_eq!(plan(&p), Plan::Convert);
        let mut p = probe(1280, 720);
        p.audio = Some(false); // not AAC
        assert_eq!(plan(&p), Plan::Convert);
        let mut p = probe(1280, 720);
        p.fps = 120.0;
        assert_eq!(plan(&p), Plan::Convert);
    }

    #[test]
    fn long_videos_get_a_lower_bitrate_or_are_refused() {
        assert_eq!(video_bitrate(1670, 1080, 60.0, false), Some(5_000_000));
        let ten_min = video_bitrate(1670, 1080, 600.0, true).unwrap();
        assert!(ten_min < 1_300_000 && ten_min > 1_000_000, "{ten_min}");
        assert_eq!(video_bitrate(1280, 720, 4.0 * 3600.0, true), None);
    }
}
