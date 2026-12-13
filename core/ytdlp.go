package main

// Video links (YouTube, Facebook, TikTok): metadata for a video-style preview, and stream URLs
// for in-app playback, via oEmbed/og: tags and yt-dlp.
//
// yt-dlp is found in this order: $CHATBOX_YTDLP (or $COURIER_YTDLP), our own managed copy, a
// checksum-verified download of the official release into our data folder, and finally one on PATH.

/*
#include <stdlib.h>
*/
import "C"

import (
	"archive/zip"
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"time"
)

const ytdlpRelease = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/"

var (
	ytdlpMu   sync.Mutex
	ytdlpPath string
	ytdlpSem  = make(chan struct{}, 2)
)

func ytdlpAsset() (zipName, exe string) {
	switch {
	case runtime.GOOS == "darwin":
		return "yt-dlp_macos.zip", "yt-dlp_macos"
	case runtime.GOOS == "windows":
		return "yt-dlp_win.zip", "yt-dlp.exe"
	case runtime.GOOS == "linux" && runtime.GOARCH == "amd64":
		return "yt-dlp_linux.zip", "yt-dlp_linux"
	case runtime.GOOS == "linux" && runtime.GOARCH == "arm64":
		return "yt-dlp_linux_aarch64.zip", "yt-dlp_linux_aarch64"
	}
	return "", ""
}

func isFile(p string) bool {
	st, err := os.Stat(p)
	return err == nil && !st.IsDir()
}

// findYtdlp returns a usable yt-dlp, downloading the official build on first use if needed.
func (c *core) findYtdlp() (string, error) {
	ytdlpMu.Lock()
	defer ytdlpMu.Unlock()
	if ytdlpPath != "" && isFile(ytdlpPath) {
		return ytdlpPath, nil
	}
	zipName, exe := ytdlpAsset()
	home, _ := os.UserHomeDir()
	managed := filepath.Join(c.cfg.DataDir, "bin", "yt-dlp", exe)
	candidates := []string{os.Getenv("COURIER_YTDLP"), managed}
	_ = home
	for _, p := range candidates {
		if p != "" && isFile(p) {
			ytdlpPath = p
			return p, nil
		}
	}
	if zipName != "" {
		c.emit(Event{Type: "status", Text: "Downloading yt-dlp for video links (first use, about 35 MB)…"})
		if err := c.downloadYtdlp(zipName, filepath.Join(c.cfg.DataDir, "bin")); err == nil && isFile(managed) {
			c.emit(Event{Type: "status", Text: "Connected"})
			ytdlpPath = managed
			return managed, nil
		} else if err != nil {
			c.log.Warn().Err(err).Msg("yt-dlp download failed")
		}
	}
	name := "yt-dlp"
	if runtime.GOOS == "windows" {
		name = "yt-dlp.exe"
	}
	if p, err := exec.LookPath(name); err == nil {
		ytdlpPath = p
		return p, nil
	}
	for _, d := range []string{"/opt/homebrew/bin", "/usr/local/bin", filepath.Join(home, ".local/bin")} {
		if p := filepath.Join(d, name); isFile(p) {
			ytdlpPath = p
			return p, nil
		}
	}
	return "", errors.New("yt-dlp isn't available")
}

func fetchBytes(ctx context.Context, u string, limit int64) ([]byte, error) {
	req, _ := http.NewRequestWithContext(ctx, http.MethodGet, u, nil)
	resp, err := (&http.Client{Timeout: 5 * time.Minute}).Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != 200 {
		return nil, fmt.Errorf("http %d", resp.StatusCode)
	}
	return io.ReadAll(io.LimitReader(resp.Body, limit))
}

// downloadYtdlp fetches the official unpacked build and checks it against the release checksums.
func (c *core) downloadYtdlp(zipName, binDir string) error {
	sums, err := fetchBytes(c.ctx, ytdlpRelease+"SHA2-256SUMS", 1<<20)
	if err != nil {
		return err
	}
	var expected string
	for _, l := range strings.Split(string(sums), "\n") {
		f := strings.Fields(l)
		if len(f) == 2 && strings.TrimPrefix(f[1], "*") == zipName {
			expected = strings.ToLower(f[0])
		}
	}
	if expected == "" {
		return errors.New(zipName + " missing from release checksums")
	}
	data, err := fetchBytes(c.ctx, ytdlpRelease+zipName, 300<<20)
	if err != nil {
		return err
	}
	sum := sha256.Sum256(data)
	if hex.EncodeToString(sum[:]) != expected {
		return errors.New("checksum mismatch")
	}
	zr, err := zip.NewReader(bytes.NewReader(data), int64(len(data)))
	if err != nil {
		return err
	}
	tmp := filepath.Join(binDir, "yt-dlp.new")
	_ = os.RemoveAll(tmp)
	for _, f := range zr.File {
		name := filepath.Clean(f.Name)
		if strings.HasPrefix(name, "..") || filepath.IsAbs(name) {
			continue
		}
		dst := filepath.Join(tmp, name)
		if f.FileInfo().IsDir() {
			_ = os.MkdirAll(dst, 0o755)
			continue
		}
		_ = os.MkdirAll(filepath.Dir(dst), 0o755)
		rc, err := f.Open()
		if err != nil {
			return err
		}
		out, err := os.OpenFile(dst, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, f.Mode()|0o600)
		if err != nil {
			rc.Close()
			return err
		}
		_, err = io.Copy(out, rc)
		rc.Close()
		out.Close()
		if err != nil {
			return err
		}
	}
	dist := filepath.Join(binDir, "yt-dlp")
	_ = os.RemoveAll(dist)
	if err := os.Rename(tmp, dist); err != nil {
		return err
	}
	_, exe := ytdlpAsset()
	return os.Chmod(filepath.Join(dist, exe), 0o755)
}

var (
	denoMu    sync.Mutex
	denoPath  string
	denoTried bool
)

func denoAsset() string {
	switch {
	case runtime.GOOS == "darwin" && runtime.GOARCH == "arm64":
		return "deno-aarch64-apple-darwin.zip"
	case runtime.GOOS == "darwin":
		return "deno-x86_64-apple-darwin.zip"
	case runtime.GOOS == "windows" && runtime.GOARCH == "amd64":
		return "deno-x86_64-pc-windows-msvc.zip"
	case runtime.GOOS == "linux" && runtime.GOARCH == "amd64":
		return "deno-x86_64-unknown-linux-gnu.zip"
	case runtime.GOOS == "linux" && runtime.GOARCH == "arm64":
		return "deno-aarch64-unknown-linux-gnu.zip"
	}
	return ""
}

// findDeno returns the JavaScript runtime yt-dlp needs to solve YouTube's stream URL challenge
// (without it many YouTube streams answer 403): $CHATBOX_DENO (or $COURIER_DENO), our managed
// copy, PATH, else a checksum-verified download of the official release.
func (c *core) findDeno() string {
	denoMu.Lock()
	defer denoMu.Unlock()
	if denoPath != "" && isFile(denoPath) {
		return denoPath
	}
	exe := "deno"
	if runtime.GOOS == "windows" {
		exe = "deno.exe"
	}
	home, _ := os.UserHomeDir()
	managed := filepath.Join(c.cfg.DataDir, "bin", "deno", exe)
	cands := []string{os.Getenv("COURIER_DENO"), managed}
	cands = append(cands, "/opt/homebrew/bin/deno", "/usr/local/bin/deno", filepath.Join(home, ".deno/bin", exe))
	for _, p := range cands {
		if p != "" && isFile(p) {
			denoPath = p
			return p
		}
	}
	if p, err := exec.LookPath(exe); err == nil {
		denoPath = p
		return p
	}
	if denoTried {
		return ""
	}
	denoTried = true
	asset := denoAsset()
	if asset == "" {
		return ""
	}
	base := "https://github.com/denoland/deno/releases/latest/download/"
	sumTxt, err := fetchBytes(c.ctx, base+asset+".sha256sum", 4096)
	if err != nil {
		c.log.Warn().Err(err).Msg("deno checksum download failed")
		return ""
	}
	want := strings.ToLower(strings.Fields(string(sumTxt) + " x")[0])
	data, err := fetchBytes(c.ctx, base+asset, 200<<20)
	if err != nil {
		c.log.Warn().Err(err).Msg("deno download failed")
		return ""
	}
	sum := sha256.Sum256(data)
	if hex.EncodeToString(sum[:]) != want {
		c.log.Warn().Msg("deno checksum mismatch")
		return ""
	}
	zr, err := zip.NewReader(bytes.NewReader(data), int64(len(data)))
	if err != nil {
		return ""
	}
	for _, f := range zr.File {
		if filepath.Base(f.Name) != exe {
			continue
		}
		_ = os.MkdirAll(filepath.Dir(managed), 0o755)
		rc, err := f.Open()
		if err != nil {
			return ""
		}
		out, err := os.OpenFile(managed, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o755)
		if err == nil {
			_, err = io.Copy(out, rc)
			out.Close()
		}
		rc.Close()
		if err == nil {
			denoPath = managed
			return managed
		}
	}
	return ""
}

type ytInfo struct {
	Title      string            `json:"title"`
	Thumbnail  string            `json:"thumbnail"`
	Duration   float64           `json:"duration"`
	Width      int64             `json:"width"`
	Height     int64             `json:"height"`
	URL        string            `json:"url"`
	Headers    map[string]string `json:"http_headers"`
	Extractor  string            `json:"extractor_key"`
	Requested  []ytFormat        `json:"requested_formats"`
	WebpageURL string            `json:"webpage_url"`
}

type ytFormat struct {
	URL     string            `json:"url"`
	VCodec  string            `json:"vcodec"`
	ACodec  string            `json:"acodec"`
	Width   int64             `json:"width"`
	Height  int64             `json:"height"`
	Headers map[string]string `json:"http_headers"`
}

func (c *core) runYtdlp(ctx context.Context, link string, withFormat bool) (*ytInfo, error) {
	return c.runYtdlpAlt(ctx, link, withFormat, false)
}

func (c *core) runYtdlpAlt(ctx context.Context, link string, withFormat, alt bool) (*ytInfo, error) {
	bin, err := c.findYtdlp()
	if err != nil {
		return nil, err
	}
	select {
	case ytdlpSem <- struct{}{}:
	case <-ctx.Done():
		return nil, ctx.Err()
	}
	defer func() { <-ytdlpSem }()
	args := []string{"--no-warnings", "--no-playlist", "--no-update", "-j"}
	if deno := c.findDeno(); deno != "" {
		args = append(args, "--js-runtimes", "deno:"+deno)
	}
	low := strings.ToLower(link)
	youtube := strings.Contains(low, "youtube.com") || strings.Contains(low, "youtu.be")
	// YouTube: muxed HLS from the Safari/TV clients starts in ~1 s and seeks in ~2 s without a PO
	// token (measured), while the default video-only HLS took ~37 s to seek. The default stays as
	// the second try.
	switch {
	case withFormat && youtube && !alt:
		args = append(args, "--extractor-args", "youtube:player_client=web_safari,tv,web_embedded",
			"-f", "b[protocol^=m3u8][height<=1080]/bv*[height<=1080]+ba/b")
	case withFormat:
		args = append(args, "-f", "bv*[height<=1080][vcodec!=none]+ba/b[height<=1080]/b")
	default:
		args = append(args, "--skip-download")
	}
	args = append(args, "--", link)
	cctx, cancel := context.WithTimeout(ctx, 40*time.Second)
	defer cancel()
	cmd := exec.CommandContext(cctx, bin, args...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	out, err := cmd.Output()
	if err != nil {
		msg := strings.TrimSpace(stderr.String())
		if i := strings.LastIndex(msg, "ERROR:"); i >= 0 {
			msg = msg[i:]
		}
		if len(msg) > 200 {
			msg = msg[:200]
		}
		return nil, errors.New(cmpStr(msg, err.Error()))
	}
	var info ytInfo
	if err := json.Unmarshal(out, &info); err != nil {
		return nil, err
	}
	return &info, nil
}

// oEmbed for YouTube and TikTok: fast title + thumbnail without starting yt-dlp.
func oembed(ctx context.Context, link string) (title, thumb string, w, h int64) {
	var endpoint string
	low := strings.ToLower(link)
	switch {
	case strings.Contains(low, "youtube.com") || strings.Contains(low, "youtu.be"):
		endpoint = "https://www.youtube.com/oembed?format=json&url=" + url.QueryEscape(link)
	case strings.Contains(low, "tiktok.com"):
		endpoint = "https://www.tiktok.com/oembed?url=" + url.QueryEscape(link)
	default:
		return
	}
	cctx, cancel := context.WithTimeout(ctx, 6*time.Second)
	defer cancel()
	req, _ := http.NewRequestWithContext(cctx, http.MethodGet, endpoint, nil)
	req.Header.Set("User-Agent", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
	resp, err := previewHTTP.Do(req)
	if err != nil {
		return
	}
	defer resp.Body.Close()
	var o struct {
		Title  string `json:"title"`
		Thumb  string `json:"thumbnail_url"`
		TW     int64  `json:"thumbnail_width"`
		TH     int64  `json:"thumbnail_height"`
		Author string `json:"author_name"`
	}
	if json.NewDecoder(io.LimitReader(resp.Body, 256<<10)).Decode(&o) != nil {
		return
	}
	return o.Title, o.Thumb, o.TW, o.TH
}

//export courier_video_info
func courier_video_info(link *C.char) C.int {
	c := getCore()
	if c == nil {
		return 1
	}
	l := C.GoString(link)
	go c.videoInfo(l)
	return 0
}

// videoInfo emits {type: "video_info", msg_id: link, attachments: [video card]} (possibly twice:
// quick oEmbed/og data first, then yt-dlp's with the duration).
func (c *core) videoInfo(link string) {
	att := Attachment{Kind: "video", URL: link}
	if t, th, w, h := oembed(c.ctx, link); t != "" || th != "" {
		att.Title, att.Preview, att.Width, att.Height = t, th, w, h
	} else if p, err := getPreview(c.ctx, link); err == nil {
		att.Title, att.Preview = p.Title, p.Preview
	}
	if att.Preview != "" {
		att.PreviewRef = "url:" + att.Preview
		c.emit(Event{Type: "video_info", MsgID: link, Attachments: []Attachment{att}})
	}
	info, err := c.runYtdlp(c.ctx, link, false)
	if err != nil {
		c.log.Debug().Str("error", redactURLs(err.Error())).Msg("video info: yt-dlp failed")
		if att.Preview == "" {
			c.emit(Event{Type: "video_info", MsgID: link, Error: "no preview"})
		}
		return
	}
	att.Title = cmpStr(att.Title, info.Title)
	if att.Preview == "" && info.Thumbnail != "" {
		att.Preview, att.PreviewRef = info.Thumbnail, "url:"+info.Thumbnail
	}
	att.Duration = int64(info.Duration * 1000)
	if info.Width > 0 && info.Height > 0 {
		att.Width, att.Height = info.Width, info.Height
	}
	c.emit(Event{Type: "video_info", MsgID: link, Attachments: []Attachment{att}})
}

func headerBlock(h map[string]string) string {
	var b strings.Builder
	for k, v := range h {
		if strings.EqualFold(k, "User-Agent") || strings.ContainsAny(k+v, "\r\n") {
			continue
		}
		b.WriteString(k + ": " + v + "\r\n")
	}
	return b.String()
}

type cachedStream struct {
	ev      Event
	expires time.Time
}

var (
	streamMu    sync.Mutex
	streamCache = map[string]cachedStream{} // url|alt -> resolved stream
	streamBusy  = map[string]chan struct{}{}
)

// streamExpiry reads YouTube's expire= parameter; other sites get a conservative hour.
func streamExpiry(u string) time.Time {
	if pu, err := url.Parse(u); err == nil {
		if e := pu.Query().Get("expire"); e != "" {
			var secs int64
			if _, err := fmt.Sscan(e, &secs); err == nil && secs > 0 {
				return time.Unix(secs, 0).Add(-10 * time.Minute)
			}
		}
	}
	return time.Now().Add(time.Hour)
}

//export courier_video_prefetch
func courier_video_prefetch(link *C.char) C.int {
	c := getCore()
	if c == nil {
		return 1
	}
	l := C.GoString(link)
	go c.resolveStream(l, false)
	return 0
}

//export courier_video_stream
func courier_video_stream(link *C.char, alt C.int) C.int {
	c := getCore()
	if c == nil {
		return 1
	}
	l := C.GoString(link)
	useAlt := alt != 0
	go func() {
		t0 := time.Now()
		ev := c.resolveStream(l, useAlt)
		c.log.Info().Int64("ms", time.Since(t0).Milliseconds()).Bool("alt", useAlt).Bool("ok", ev.Error == "").Msg("video stream resolved")
		c.emit(ev)
	}()
	return 0
}

// resolveStream returns the stream for a link, from the cache (filled by prefetch) if still valid.
// Concurrent requests for the same link wait for the first one.
func (c *core) resolveStream(l string, useAlt bool) Event {
	key := fmt.Sprintf("%s|%v", l, useAlt)
	for {
		streamMu.Lock()
		if cs, ok := streamCache[key]; ok && time.Now().Before(cs.expires) {
			streamMu.Unlock()
			return cs.ev
		}
		if wait, busy := streamBusy[key]; busy {
			streamMu.Unlock()
			<-wait
			continue
		}
		done := make(chan struct{})
		streamBusy[key] = done
		streamMu.Unlock()
		ev := c.extractStream(l, useAlt)
		streamMu.Lock()
		if ev.Error == "" {
			streamCache[key] = cachedStream{ev: ev, expires: streamExpiry(ev.Text)}
		}
		delete(streamBusy, key)
		close(done)
		streamMu.Unlock()
		return ev
	}
}

func (c *core) extractStream(l string, useAlt bool) Event {
	{
		info, err := c.runYtdlpAlt(c.ctx, l, true, useAlt)
		if err != nil {
			c.log.Info().Str("error", redactURLs(err.Error())).Msg("video stream: yt-dlp failed")
			return Event{Type: "video_stream", MsgID: l, Error: "can't play this link here"}
		}
		// Either one muxed URL, or separate video + audio.
		ev := Event{Type: "video_stream", MsgID: l}
		ua, hdr := "", ""
		if len(info.Requested) >= 2 {
			for _, f := range info.Requested {
				if f.VCodec != "" && f.VCodec != "none" && ev.Text == "" {
					ev.Text = f.URL
					ua, hdr = f.Headers["User-Agent"], headerBlock(f.Headers)
				} else if f.ACodec != "" && f.ACodec != "none" && ev.Name == "" {
					ev.Name = f.URL
				}
			}
		}
		if ev.Text == "" {
			ev.Text = info.URL
			ua, hdr = info.Headers["User-Agent"], headerBlock(info.Headers)
		}
		ev.ReplyText = hdr // extra HTTP headers yt-dlp says the stream needs (CRLF-joined)
		if useAlt {
			ev.Attempts = 1
		}
		ev.SenderID = ua // passed to the player as its HTTP user agent
		if ev.Text == "" {
			ev.Error = "no playable stream"
		}
		return ev
	}
}

// ---- Video cache: prefetched / watched videos, kept ~30 min after last use ----

func (c *core) videoDir() string { return filepath.Join(c.cfg.DataDir, "videos") }

func videoTTL() time.Duration {
	if v := os.Getenv("COURIER_VIDEO_TTL_SEC"); v != "" {
		var n int64
		if _, err := fmt.Sscan(v, &n); err == nil && n > 0 {
			return time.Duration(n) * time.Second
		}
	}
	return 30 * time.Minute
}

func linkVideoBase(link string) string {
	sum := sha256.Sum256([]byte("link:" + link))
	return "link-" + hex.EncodeToString(sum[:12])
}

// cachedLinkVideo returns a fully downloaded file for a video link, if there is one.
func (c *core) cachedLinkVideo(link string) string {
	base := linkVideoBase(link)
	for _, ext := range []string{".mp4", ".mkv", ".webm"} {
		p := filepath.Join(c.videoDir(), base+ext)
		if isFile(p) {
			now := time.Now()
			_ = os.Chtimes(p, now, now) // counts as use for the 30-minute expiry
			return p
		}
	}
	return ""
}

//export courier_cached_video
func courier_cached_video(link *C.char) *C.char {
	c := getCore()
	if c == nil {
		return C.CString("")
	}
	return C.CString(c.cachedLinkVideo(C.GoString(link)))
}

var videoDLSem = make(chan struct{}, 1) // one background download at a time

//export courier_video_download
func courier_video_download(link *C.char, force C.int) C.int {
	c := getCore()
	if c == nil {
		return 1
	}
	l := C.GoString(link)
	go c.downloadLinkVideo(l, force != 0)
	return 0
}

// downloadLinkVideo saves a video link (YouTube, Facebook, TikTok…) into the video cache with
// yt-dlp. Without force (prefetch), videos over 30 min or 500 MB are skipped.
func (c *core) downloadLinkVideo(link string, force bool) {
	if p := c.cachedLinkVideo(link); p != "" {
		c.emit(Event{Type: "video_cached", MsgID: link, Text: p})
		return
	}
	select {
	case videoDLSem <- struct{}{}:
	case <-c.ctx.Done():
		return
	}
	defer func() { <-videoDLSem }()
	if p := c.cachedLinkVideo(link); p != "" {
		c.emit(Event{Type: "video_cached", MsgID: link, Text: p})
		return
	}
	bin, err := c.findYtdlp()
	if err != nil {
		return
	}
	_ = os.MkdirAll(c.videoDir(), 0o700)
	out := filepath.Join(c.videoDir(), linkVideoBase(link)+".%(ext)s")
	args := []string{"--no-warnings", "--no-playlist", "--no-update", "--no-part", "--no-mtime",
		"-f", "bv*[height<=1080]+ba/b[height<=1080]/b", "--merge-output-format", "mp4", "-o", out}
	if deno := c.findDeno(); deno != "" {
		args = append(args, "--js-runtimes", "deno:"+deno)
	}
	if !force {
		args = append(args, "--match-filter", "duration<=1800", "--max-filesize", "500M")
	}
	args = append(args, "--", link)
	t0 := time.Now()
	cctx, cancel := context.WithTimeout(c.ctx, 30*time.Minute)
	defer cancel()
	cmd := exec.CommandContext(cctx, bin, args...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		c.log.Info().Str("error", redactURLs(strings.TrimSpace(lastLine(stderr.String())))).Msg("video download failed")
		return
	}
	if p := c.cachedLinkVideo(link); p != "" {
		c.log.Info().Int64("ms", time.Since(t0).Milliseconds()).Bool("prefetch", !force).Msg("video link cached")
		c.emit(Event{Type: "video_cached", MsgID: link, Text: p})
	} else {
		c.log.Info().Bool("prefetch", !force).Msg("video link skipped (too long or too large)")
	}
}

func lastLine(s string) string {
	lines := strings.Split(strings.TrimSpace(s), "\n")
	if len(lines) == 0 {
		return ""
	}
	l := lines[len(lines)-1]
	if len(l) > 200 {
		l = l[:200]
	}
	return l
}

// sweepVideos deletes cached videos (and leftover partial downloads) not used for the TTL.
func (c *core) sweepVideos() {
	entries, err := os.ReadDir(c.videoDir())
	if err != nil {
		return
	}
	ttl := videoTTL()
	n := 0
	for _, e := range entries {
		info, err := e.Info()
		if err != nil || e.IsDir() {
			continue
		}
		last := info.ModTime()
		if at := fileAccessTime(info); at.After(last) {
			last = at
		}
		if time.Since(last) > ttl {
			if os.Remove(filepath.Join(c.videoDir(), e.Name())) == nil {
				n++
			}
		}
	}
	if n > 0 {
		c.log.Info().Int("files", n).Msg("video cache: expired files removed")
	}
}

func (c *core) startVideoSweeper() {
	go func() {
		c.sweepVideos()
		every := 5 * time.Minute
		if t := videoTTL(); t < every {
			every = t / 2
		}
		for {
			select {
			case <-c.ctx.Done():
				return
			case <-time.After(every):
				c.sweepVideos()
			}
		}
	}()
}

// findTool finds ffmpeg/ffprobe (PATH, then the usual Homebrew places).
func findTool(name string) string {
	if p, err := exec.LookPath(name); err == nil {
		return p
	}
	for _, d := range []string{"/opt/homebrew/bin/", "/usr/local/bin/"} {
		if _, err := os.Stat(d + name); err == nil {
			return d + name
		}
	}
	return ""
}

// probeVideo returns the video codec, audio codec and duration (s) of a file.
func probeVideo(path string) (vcodec, acodec string, dur float64) {
	bin := findTool("ffprobe")
	if bin == "" {
		return
	}
	out, err := exec.Command(bin, "-v", "error", "-show_entries", "stream=codec_type,codec_name:format=duration", "-of", "json", path).Output()
	if err != nil {
		return
	}
	var r struct {
		Streams []struct {
			Type string `json:"codec_type"`
			Name string `json:"codec_name"`
		} `json:"streams"`
		Format struct {
			Duration string `json:"duration"`
		} `json:"format"`
	}
	if json.Unmarshal(out, &r) != nil {
		return
	}
	for _, s := range r.Streams {
		if s.Type == "video" && vcodec == "" {
			vcodec = s.Name
		} else if s.Type == "audio" && acodec == "" {
			acodec = s.Name
		}
	}
	fmt.Sscan(r.Format.Duration, &dur)
	return
}

// courier_video_for_send prepares a video link as a sendable video file: ≤720p H.264/AAC mp4, at
// most 100 MB, at most 3 minutes unless force. Reuses the prefetched copy when there is one.
// Result: a "send_video" event (msg_id = link, text = path, or error "too_long" / "too_large" /
// a message).
//
//export courier_video_for_send
func courier_video_for_send(link *C.char, force C.int) C.int {
	c := getCore()
	if c == nil {
		return 1
	}
	go c.videoForSend(C.GoString(link), force != 0)
	return 0
}

const sendVideoMax = 100 << 20

func (c *core) videoForSend(link string, force bool) {
	reply := func(path, errText string) {
		c.emit(Event{Type: "send_video", MsgID: link, Text: path, Error: errText})
	}
	_ = os.MkdirAll(c.videoDir(), 0o700)
	out := filepath.Join(c.videoDir(), linkVideoBase(link)+"-send.mp4")
	if st, err := os.Stat(out); err == nil && st.Size() > 0 {
		now := time.Now()
		_ = os.Chtimes(out, now, now)
		reply(out, "")
		return
	}
	// Prefetched (or watched) copy: use it if it fits, re-encoding only if phones may not play it.
	src := c.cachedLinkVideo(link)
	if src == "" {
		bin, err := c.findYtdlp()
		if err != nil {
			reply("", "video tool missing")
			return
		}
		tmp := filepath.Join(c.videoDir(), linkVideoBase(link)+"-dl.%(ext)s")
		args := []string{"--no-warnings", "--no-playlist", "--no-update", "--no-part", "--no-mtime",
			"-f", "bv*[height<=720][vcodec^=avc1]+ba[acodec^=mp4a]/b[height<=720][vcodec^=avc1]/bv*[height<=720]+ba/b[height<=720]/b",
			"--merge-output-format", "mp4", "--max-filesize", "100M", "-o", tmp}
		if deno := c.findDeno(); deno != "" {
			args = append(args, "--js-runtimes", "deno:"+deno)
		}
		if !force {
			args = append(args, "--match-filter", "duration<=180")
		}
		args = append(args, "--", link)
		cctx, cancel := context.WithTimeout(c.ctx, 10*time.Minute)
		defer cancel()
		cmd := exec.CommandContext(cctx, bin, args...)
		var stderr bytes.Buffer
		cmd.Stderr = &stderr
		if err := cmd.Run(); err != nil {
			c.log.Info().Str("error", redactURLs(strings.TrimSpace(lastLine(stderr.String())))).Msg("video for send: download failed")
			reply("", "download failed")
			return
		}
		matches, _ := filepath.Glob(filepath.Join(c.videoDir(), linkVideoBase(link)+"-dl.*"))
		if len(matches) == 0 {
			// yt-dlp skipped it: over 3 minutes or over 100 MB.
			if force {
				reply("", "too_large")
			} else {
				reply("", "too_long")
			}
			return
		}
		src = matches[0]
		defer os.Remove(src)
	}
	vc, ac, dur := probeVideo(src)
	if !force && dur > 180 {
		reply("", "too_long")
		return
	}
	if vc == "h264" && (ac == "aac" || ac == "") {
		if err := copyFile(src, out); err != nil {
			reply("", "could not prepare the file")
			return
		}
	} else {
		ff := findTool("ffmpeg")
		if ff == "" {
			reply("", "ffmpeg missing")
			return
		}
		t0 := time.Now()
		cmd := exec.CommandContext(c.ctx, ff, "-v", "error", "-y", "-i", src, "-vf", "scale=-2:'min(720,ih)'",
			"-c:v", "libx264", "-preset", "veryfast", "-crf", "23", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "128k",
			"-movflags", "+faststart", out)
		if err := cmd.Run(); err != nil {
			_ = os.Remove(out)
			reply("", "could not convert the video")
			return
		}
		c.log.Info().Str("from", vc).Int64("ms", time.Since(t0).Milliseconds()).Msg("video for send: converted to H.264")
	}
	if st, err := os.Stat(out); err != nil || st.Size() > sendVideoMax {
		_ = os.Remove(out)
		reply("", "too_large")
		return
	}
	reply(out, "")
}

func copyFile(src, dst string) error {
	data, err := os.ReadFile(src)
	if err != nil {
		return err
	}
	return os.WriteFile(dst, data, 0o600)
}
