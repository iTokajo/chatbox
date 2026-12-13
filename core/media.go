package main

// Media: download references for attachments, and the download/cache export.
//
// A reference ("ref") is opaque to the app:
//   url:<cdn url>                      plain Facebook attachments (signed CDN link)
//   wa:<media type>:<base64 transport> encrypted attachments (key, hashes, direct path)
// URLs carry access tokens, so they are never logged.

/*
#include <stdlib.h>
*/
import "C"

import (
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"mime"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waArmadilloApplication"
	"go.mau.fi/whatsmeow/proto/waArmadilloXMA"
	"go.mau.fi/whatsmeow/proto/waConsumerApplication"
	"go.mau.fi/whatsmeow/proto/waMediaTransport"
	"google.golang.org/protobuf/proto"
)

const (
	mediaCacheCap   = 1 << 30 // 1 GB
	mediaMaxFile    = 512 << 20
	mediaConcurrent = 4
)

var (
	mediaSem      = make(chan struct{}, mediaConcurrent)
	mediaInflight sync.Map // cache path -> struct{}
	mediaEvictMu  sync.Mutex
)

// withURLRefs fills in download refs for a plain Facebook attachment.
func withURLRefs(a Attachment) Attachment {
	full := a.URL
	if full == "" || a.Kind == "image" || a.Kind == "gif" || a.Kind == "sticker" {
		// For images the "playable" URL is often empty; the preview URL is the image.
		full = cmpStr(a.URL, a.Preview)
	}
	if full != "" {
		a.Ref = "url:" + full
	}
	if a.Preview != "" {
		a.PreviewRef = "url:" + a.Preview
	}
	return a
}

func cmpStr(a, b string) string {
	if a != "" {
		return a
	}
	return b
}

type waTransport interface {
	GetIntegral() *waMediaTransport.WAMediaTransport
}

// waRef packs an encrypted attachment's transport (keys, hashes, direct path) into a ref.
// paths overrides the direct path by object ID (restored history gives fresh CDN paths).
func waRef(t *waMediaTransport.WAMediaTransport, mediaType whatsmeow.MediaType, paths map[string]string) (string, *waMediaTransport.WAMediaTransport_Ancillary) {
	if t == nil || t.GetIntegral() == nil {
		return "", nil
	}
	if p := paths[t.GetAncillary().GetObjectID()]; p != "" {
		t = proto.CloneOf(t)
		t.Integral.DirectPath = proto.String(p)
	}
	data, err := proto.Marshal(t.GetIntegral())
	if err != nil {
		return "", t.GetAncillary()
	}
	return "wa:" + string(mediaType) + ":" + base64.StdEncoding.EncodeToString(data), t.GetAncillary()
}

// videoThumbRef returns a ref for an encrypted video's thumbnail: the downloadable (encrypted)
// one, or the small inline JPEG written into the media cache.
func videoThumbRef(t *waMediaTransport.WAMediaTransport_Ancillary_Thumbnail, paths map[string]string) string {
	if t == nil {
		return ""
	}
	if d := t.GetDownloadableThumbnail(); d != nil && d.GetDirectPath() != "" {
		dp := d.GetDirectPath()
		if p := paths[d.GetObjectID()]; p != "" {
			dp = p
		}
		integral := &waMediaTransport.WAMediaTransport_Integral{
			FileSHA256: d.GetFileSHA256(), FileEncSHA256: d.GetFileEncSHA256(), MediaKey: d.GetMediaKey(),
			DirectPath: proto.String(dp), MediaKeyTimestamp: proto.Int64(d.GetMediaKeyTimestamp()),
		}
		if data, err := proto.Marshal(integral); err == nil {
			return "wa:" + string(whatsmeow.MediaImage) + ":" + base64.StdEncoding.EncodeToString(data)
		}
	}
	if jpg := t.GetJPEGThumbnail(); len(jpg) > 0 {
		if c := getCore(); c != nil {
			sum := sha256.Sum256(jpg)
			path := filepath.Join(c.mediaDir(), "thumb-"+hex.EncodeToString(sum[:12])+".jpg")
			if !isFile(path) {
				_ = os.MkdirAll(c.mediaDir(), 0o700)
				_ = os.WriteFile(path, jpg, 0o600)
			}
			return "file:" + path
		}
	}
	return ""
}

// fbContent extracts display text and attachments from an encrypted Messenger message.
// ok is false for things that aren't chat messages (reactions, edits, receipts...).
func fbContent(msg any, paths map[string]string) (text string, atts []Attachment, ok bool) {
	text, atts, ok, kind := fbContentKind(msg, paths)
	countKind(kind, ok)
	return text, atts, ok
}

func fbContentKind(msg any, paths map[string]string) (text string, atts []Attachment, ok bool, kind string) {
	switch m := msg.(type) {
	case *waArmadilloApplication.Armadillo:
		return armadilloContent(m)
	case *waConsumerApplication.ConsumerApplication:
		return consumerContent(m, paths)
	}
	return "", nil, false, fmt.Sprintf("%T", msg)
}

func consumerContent(ca *waConsumerApplication.ConsumerApplication, paths map[string]string) (text string, atts []Attachment, ok bool, kind string) {
	content := ca.GetPayload().GetContent()
	if content == nil {
		return "", nil, false, "consumer:no-content" // revokes, receipts and other application data
	}
	kind = fmt.Sprintf("consumer:%T", content.GetContent())
	t, a, o := consumerMedia(content, paths)
	if o {
		return t, a, true, kind
	}
	switch {
	case content.GetReactionMessage() != nil, content.GetEditMessage() != nil, content.GetPollUpdateMessage() != nil:
		return "", nil, false, kind // not messages of their own
	case content.GetLocationMessage() != nil:
		loc := content.GetLocationMessage()
		return strings.TrimSpace("📍 " + loc.GetLocation().GetName() + " " + loc.GetAddress()), nil, true, kind
	case content.GetLiveLocationMessage() != nil:
		return "📍 Live location (open in Messenger to see it)", nil, true, kind
	case content.GetPollCreationMessage() != nil:
		return "📊 Poll: " + content.GetPollCreationMessage().GetName(), nil, true, kind
	case content.GetContactMessage() != nil, content.GetContactsArrayMessage() != nil:
		return "Unsupported message (shared contact)", nil, true, kind
	case content.GetViewOnceMessage() != nil:
		return "View-once photo or video (open in Messenger)", nil, true, kind
	case content.GetGroupInviteMessage() != nil:
		return "Unsupported message (group invite)", nil, true, kind
	}
	return "Unsupported message", nil, true, kind
}

// armadilloContent handles Messenger-specific encrypted content: shared links and posts (XMA),
// view-once media, screenshots and similar.
func armadilloContent(arm *waArmadilloApplication.Armadillo) (text string, atts []Attachment, ok bool, kind string) {
	content := arm.GetPayload().GetContent()
	if content == nil {
		return "", nil, false, "armadillo:no-content"
	}
	kind = fmt.Sprintf("armadillo:%T", content.GetContent())
	switch {
	case content.GetExtendedContentMessage() != nil:
		x := content.GetExtendedContentMessage()
		text = x.GetMessageText()
		link := ""
		for _, cta := range x.GetCtas() {
			for _, cand := range []string{cta.GetNativeURL(), cta.GetActionURL()} {
				if strings.HasPrefix(cand, "https://") || strings.HasPrefix(cand, "http://") {
					link = cand
					break
				}
			}
			if link != "" {
				break
			}
		}
		title := cmpStr(x.GetTitleText(), x.GetOverlayTitle())
		sub := cmpStr(x.GetSubtitleText(), x.GetOverlayDescription())
		mimeHint := ""
		switch tt := x.GetTargetType().String(); {
		case strings.Contains(tt, "SHORT") || strings.Contains(tt, "REEL"):
			mimeHint = "video/reel"
		case strings.Contains(tt, "VIDEO") || strings.Contains(tt, "WATCH"):
			mimeHint = "video/fb"
		}
		if link != "" {
			atts = append(atts, Attachment{Kind: "link", URL: link, Title: title, Filename: sub, Mime: mimeHint})
		} else if text == "" {
			text = "Unsupported message (shared post)"
			if title != "" {
				text = "Shared: " + title
			}
		}
		if x.GetTargetType() == waArmadilloXMA.ExtendedContentMessage_FB_STORY_REPLY {
			text = "↩ Replied to a story: " + text
		}
		return text, atts, true, kind + ":" + x.GetTargetType().String()
	case content.GetRavenMessage() != nil, content.GetRavenMessageMsgr() != nil:
		return "View-once photo or video (open in Messenger)", nil, true, kind
	case content.GetImageGalleryMessage() != nil:
		return "📷 Photos (open in Messenger to see all)", nil, true, kind
	case content.GetScreenshotAction() != nil:
		return "Took a screenshot", nil, true, kind
	case content.GetBumpExistingMessage() != nil:
		return "", nil, false, kind
	}
	return "Unsupported message", nil, true, kind
}

var (
	kindMu     sync.Mutex
	kindCounts = map[string][2]int{} // kind -> [shown, skipped]
)

func countKind(kind string, shown bool) {
	kindMu.Lock()
	defer kindMu.Unlock()
	c := kindCounts[kind]
	if shown {
		c[0]++
	} else {
		c[1]++
	}
	kindCounts[kind] = c
}

// kindSummary is logged now and then: how many encrypted messages of each kind were shown/skipped.
func kindSummary() map[string]string {
	kindMu.Lock()
	defer kindMu.Unlock()
	out := map[string]string{}
	for k, c := range kindCounts {
		out[k] = fmt.Sprintf("shown=%d skipped=%d", c[0], c[1])
	}
	return out
}

func consumerMedia(content *waConsumerApplication.ConsumerApplication_Content, paths map[string]string) (text string, atts []Attachment, ok bool) {
	switch {
	case content.GetMessageText() != nil:
		return content.GetMessageText().GetText(), nil, true
	case content.GetExtendedTextMessage() != nil:
		et := content.GetExtendedTextMessage()
		if et.GetTitle() != "" || et.GetCanonicalURL() != "" {
			link := cmpStr(et.GetCanonicalURL(), et.GetMatchedText())
			atts = append(atts, Attachment{Kind: "link", URL: link, Title: et.GetTitle(), Filename: et.GetDescription()})
		}
		return et.GetText().GetText(), atts, true
	case content.GetImageMessage() != nil:
		img := content.GetImageMessage()
		a := Attachment{Kind: "image"}
		if tr, err := img.Decode(); err == nil {
			ref, anc := waRef(tr.GetIntegral().GetTransport(), whatsmeow.MediaImage, paths)
			a.Ref, a.PreviewRef = ref, ref
			a.Width, a.Height = int64(tr.GetAncillary().GetWidth()), int64(tr.GetAncillary().GetHeight())
			a.Mime, a.Size = anc.GetMimetype(), int64(anc.GetFileLength())
		}
		return img.GetCaption().GetText(), []Attachment{a}, true
	case content.GetVideoMessage() != nil:
		vid := content.GetVideoMessage()
		a := Attachment{Kind: "video"}
		if tr, err := vid.Decode(); err == nil {
			ref, anc := waRef(tr.GetIntegral().GetTransport(), whatsmeow.MediaVideo, paths)
			a.Ref = ref
			if tr.GetAncillary().GetGifPlayback() {
				a.Kind = "gif"
			}
			a.Width, a.Height = int64(tr.GetAncillary().GetWidth()), int64(tr.GetAncillary().GetHeight())
			a.Duration = int64(tr.GetAncillary().GetSeconds()) * 1000
			a.Mime, a.Size = anc.GetMimetype(), int64(anc.GetFileLength())
			a.PreviewRef = videoThumbRef(anc.GetThumbnail(), paths)
		}
		return vid.GetCaption().GetText(), []Attachment{a}, true
	case content.GetAudioMessage() != nil:
		a := Attachment{Kind: "audio", Filename: "Voice message"}
		if tr, err := content.GetAudioMessage().Decode(); err == nil {
			ref, anc := waRef(tr.GetIntegral().GetTransport(), whatsmeow.MediaAudio, paths)
			a.Ref = ref
			a.Duration = int64(tr.GetAncillary().GetSeconds()) * 1000
			a.Mime, a.Size = anc.GetMimetype(), int64(anc.GetFileLength())
		}
		return "", []Attachment{a}, true
	case content.GetStickerMessage() != nil:
		a := Attachment{Kind: "sticker"}
		if tr, err := content.GetStickerMessage().Decode(); err == nil && tr.GetAncillary().GetReceiverFetchID() == "" {
			ref, anc := waRef(tr.GetIntegral().GetTransport(), whatsmeow.MediaImage, paths)
			a.Ref, a.PreviewRef = ref, ref
			a.Mime = anc.GetMimetype()
		}
		return "", []Attachment{a}, true
	case content.GetDocumentMessage() != nil:
		doc := content.GetDocumentMessage()
		a := Attachment{Kind: "file", Filename: doc.GetFileName()}
		if tr, err := doc.Decode(); err == nil {
			ref, anc := waRef(tr.GetIntegral().GetTransport(), whatsmeow.MediaDocument, paths)
			a.Ref = ref
			a.Mime, a.Size = anc.GetMimetype(), int64(anc.GetFileLength())
		}
		return "", []Attachment{a}, true
	}
	return "", nil, false
}

type mediaRequest struct {
	Key     string `json:"key"` // echoed back so the app can match the answer
	Ref     string `json:"ref"`
	Mime    string `json:"mime"`    // hint for the file extension
	Name    string `json:"name"`    // original file name, if any (for the extension)
	Dir     string `json:"dir"`     // "videos": big video files, kept only ~30 min after last use; "avatars": pictures, file named by the app
	Refresh bool   `json:"refresh"` // avatars: re-fetch an existing file, replace it only if the picture changed
}

//export courier_download_media
func courier_download_media(reqJSON *C.char) C.int {
	c := getCore()
	if c == nil {
		return 1
	}
	var req mediaRequest
	if err := json.Unmarshal([]byte(C.GoString(reqJSON)), &req); err != nil || req.Ref == "" {
		return 1
	}
	go c.downloadMedia(req)
	return 0
}

func (c *core) mediaDir() string { return filepath.Join(c.cfg.DataDir, "media") }

func mediaExt(mimeType, name string) string {
	if ext := filepath.Ext(name); ext != "" && len(ext) <= 6 {
		return strings.ToLower(ext)
	}
	switch strings.Split(mimeType, ";")[0] {
	case "image/jpeg":
		return ".jpg"
	case "image/png":
		return ".png"
	case "image/gif":
		return ".gif"
	case "image/webp":
		return ".webp"
	case "video/mp4":
		return ".mp4"
	case "audio/ogg", "audio/ogg; codecs=opus":
		return ".ogg"
	case "audio/mpeg":
		return ".mp3"
	case "audio/mp4":
		return ".m4a"
	case "application/pdf":
		return ".pdf"
	}
	if exts, _ := mime.ExtensionsByType(mimeType); len(exts) > 0 {
		return exts[0]
	}
	return ".bin"
}

func (c *core) downloadMedia(req mediaRequest) {
	sum := sha256.Sum256([]byte(req.Ref))
	dir := c.mediaDir()
	if req.Dir == "videos" {
		dir = c.videoDir()
	}
	path := filepath.Join(dir, hex.EncodeToString(sum[:16])+mediaExt(req.Mime, req.Name))
	if req.Dir == "avatars" {
		dir = filepath.Join(c.cfg.DataDir, "avatars")
		path = filepath.Join(dir, filepath.Base(req.Name))
	}
	reply := func(err error) {
		if err != nil {
			c.emit(Event{Type: "media", MsgID: req.Key, Error: err.Error()})
		} else {
			c.emit(Event{Type: "media", MsgID: req.Key, Text: path})
		}
	}
	if st, err := os.Stat(path); err == nil && st.Size() > 0 && !req.Refresh {
		reply(nil)
		return
	}
	if _, busy := mediaInflight.LoadOrStore(path, struct{}{}); busy {
		// Someone else is fetching the same file; wait for it via the semaphore order, then check.
		mediaSem <- struct{}{}
		<-mediaSem
		if _, err := os.Stat(path); err == nil {
			reply(nil)
			return
		}
	} else {
		defer mediaInflight.Delete(path)
	}
	select {
	case mediaSem <- struct{}{}:
	case <-c.ctx.Done():
		return
	}
	defer func() { <-mediaSem }()

	if err := os.MkdirAll(dir, 0o700); err != nil {
		reply(err)
		return
	}
	data, err := c.fetchRef(c.ctx, req)
	if err != nil {
		c.log.Warn().Str("ref_type", strings.SplitN(req.Ref, ":", 2)[0]).Str("error", redactURLs(err.Error())).Msg("media download failed")
		reply(errors.New(friendlyMediaError(err)))
		return
	}
	if req.Refresh {
		// Daily re-check: same picture → just mark it checked; different → replace it.
		if old, err := os.ReadFile(path); err == nil && sha256.Sum256(old) == sha256.Sum256(data) {
			now := time.Now()
			_ = os.Chtimes(path, now, now)
			reply(nil)
			return
		}
	}
	tmp := path + ".part"
	if err := os.WriteFile(tmp, data, 0o600); err != nil {
		reply(err)
		return
	}
	if err := os.Rename(tmp, path); err != nil {
		reply(err)
		return
	}
	reply(nil)
	if req.Dir == "videos" {
		c.emit(Event{Type: "video_cached", MsgID: req.Key, Text: path})
	} else if req.Dir != "avatars" {
		go c.evictMedia()
	}
}

func (c *core) fetchRef(ctx context.Context, req mediaRequest) ([]byte, error) {
	switch {
	case strings.HasPrefix(req.Ref, "url:/messaging/lightspeed/media_fallback/"):
		return c.fbFallbackGet(ctx, strings.TrimPrefix(req.Ref, "url:"))
	case strings.HasPrefix(req.Ref, "url:"):
		return httpGet(ctx, strings.TrimPrefix(req.Ref, "url:"), req.Mime)
	case strings.HasPrefix(req.Ref, "wa:"):
		parts := strings.SplitN(req.Ref, ":", 3)
		if len(parts) != 3 {
			return nil, errors.New("bad reference")
		}
		raw, err := base64.StdEncoding.DecodeString(parts[2])
		if err != nil {
			return nil, err
		}
		var integral waMediaTransport.WAMediaTransport_Integral
		if err := proto.Unmarshal(raw, &integral); err != nil {
			return nil, err
		}
		// Media for encrypted chats can be asked for (from the cache) before the encrypted
		// connection is up; wait for it rather than failing.
		if !c.waitForE2EE(60 * time.Second) {
			return nil, errors.New("encrypted chats aren't connected")
		}
		return c.e2ee.DownloadFB(ctx, &integral, whatsmeow.MediaType(parts[1]))
	}
	return nil, errors.New("unknown reference")
}

func friendlyMediaError(err error) string {
	switch {
	case errors.Is(err, errForbidden):
		return "link expired"
	case errors.Is(err, whatsmeow.ErrMediaDownloadFailedWith404), errors.Is(err, whatsmeow.ErrMediaDownloadFailedWith410):
		return "no longer available"
	}
	return "download failed"
}

// redactURLs strips query strings (signed tokens) from anything that looks like a URL.
func redactURLs(s string) string {
	fields := strings.Fields(s)
	for i, f := range fields {
		if strings.Contains(f, "://") {
			if q := strings.IndexAny(f, "?#"); q >= 0 {
				fields[i] = f[:q] + "?<redacted>"
			}
		}
	}
	return strings.Join(fields, " ")
}

// evictMedia keeps the cache under its cap by deleting the least recently written files.
func (c *core) evictMedia() {
	mediaEvictMu.Lock()
	defer mediaEvictMu.Unlock()
	entries, err := os.ReadDir(c.mediaDir())
	if err != nil {
		return
	}
	type f struct {
		path string
		size int64
		mod  int64
	}
	var files []f
	var total int64
	for _, e := range entries {
		info, err := e.Info()
		if err != nil || e.IsDir() || strings.HasSuffix(e.Name(), ".part") {
			continue
		}
		files = append(files, f{filepath.Join(c.mediaDir(), e.Name()), info.Size(), info.ModTime().UnixNano()})
		total += info.Size()
	}
	if total <= mediaCacheCap {
		return
	}
	sort.Slice(files, func(i, j int) bool { return files[i].mod < files[j].mod })
	for _, f := range files {
		if total <= mediaCacheCap*9/10 {
			break
		}
		if os.Remove(f.path) == nil {
			total -= f.size
		}
	}
}

var (
	errForbidden = errors.New("forbidden")
	// Same address guard as link previews (og:image URLs come from arbitrary pages).
	mediaHTTP = &http.Client{Timeout: 5 * time.Minute, Transport: previewHTTP.Transport}
)

// httpGet downloads a Facebook CDN file (signed URL; no cookies needed) the way a browser would.
func httpGet(ctx context.Context, url, mimeType string) ([]byte, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return nil, errors.New("bad url")
	}
	req.Header.Set("Accept", "*/*")
	if strings.HasPrefix(mimeType, "image/") {
		req.Header.Set("Accept", "image/avif,image/webp,*/*")
	}
	req.Header.Set("Sec-Fetch-Mode", "no-cors")
	req.Header.Set("Sec-Fetch-Site", "cross-site")
	req.Header.Set("User-Agent", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
	resp, err := mediaHTTP.Do(req)
	if err != nil {
		return nil, errors.New("network error")
	}
	defer resp.Body.Close()
	switch {
	case resp.StatusCode == 403:
		return nil, errForbidden
	case resp.StatusCode < 200 || resp.StatusCode >= 300:
		return nil, errors.New("http " + resp.Status)
	case resp.ContentLength > mediaMaxFile:
		return nil, errors.New("file too large")
	}
	return io.ReadAll(io.LimitReader(resp.Body, mediaMaxFile))
}

// fbFallbackGet fetches a group picture given as a facebook.com-relative "media_fallback" path.
// It needs the session, so the cookies go to www.facebook.com only, and are dropped on any
// redirect that leaves facebook.com (e.g. to the CDN).
func (c *core) fbFallbackGet(ctx context.Context, path string) ([]byte, error) {
	if c.cli == nil || !strings.HasPrefix(path, "/messaging/lightspeed/media_fallback/") {
		return nil, errors.New("bad url")
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, "https://www.facebook.com"+path, nil)
	if err != nil {
		return nil, errors.New("bad url")
	}
	req.Header.Set("Accept", "image/avif,image/webp,*/*")
	req.Header.Set("User-Agent", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
	req.Header.Set("Cookie", c.cli.GetCookies().String())
	client := &http.Client{
		Transport: mediaHTTP.Transport,
		Timeout:   30 * time.Second,
		CheckRedirect: func(r *http.Request, via []*http.Request) error {
			if len(via) > 3 {
				return errors.New("too many redirects")
			}
			if r.URL.Hostname() != "www.facebook.com" {
				r.Header.Del("Cookie")
			}
			return nil
		},
	}
	resp, err := client.Do(req)
	if err != nil {
		c.log.Warn().Str("error", redactURLs(err.Error())).Msg("group picture fetch failed")
		return nil, errors.New("network error")
	}
	defer resp.Body.Close()
	c.log.Debug().Int("status", resp.StatusCode).Str("type", resp.Header.Get("Content-Type")).Str("final_host", resp.Request.URL.Hostname()).Msg("group picture fetch")
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, errors.New("http " + resp.Status)
	}
	if ct := resp.Header.Get("Content-Type"); !strings.HasPrefix(ct, "image/") {
		return nil, errors.New("not an image")
	}
	return io.ReadAll(io.LimitReader(resp.Body, 5<<20))
}
