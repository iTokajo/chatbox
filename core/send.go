package main

// Sending attachments, mirroring mautrix-meta's Matrix→Meta (plain chats, Mercury upload) and
// Matrix→WhatsApp (encrypted chats, whatsmeow upload + ConsumerApplication media) paths.

/*
#include <stdlib.h>
*/
import "C"

import (
	"bytes"
	"errors"
	"fmt"
	"image"
	_ "image/gif"
	_ "image/jpeg"
	_ "image/png"
	"mime"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"time"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waCommon"
	"go.mau.fi/whatsmeow/proto/waConsumerApplication"
	"go.mau.fi/whatsmeow/proto/waMediaTransport"
	"go.mau.fi/whatsmeow/proto/waMsgApplication"
	waTypes "go.mau.fi/whatsmeow/types"
	"google.golang.org/protobuf/proto"

	"go.mau.fi/mautrix-meta/pkg/messagix/httpclient"
	"go.mau.fi/mautrix-meta/pkg/messagix/methods"
	"go.mau.fi/mautrix-meta/pkg/messagix/socket"
	"go.mau.fi/mautrix-meta/pkg/messagix/table"
)

const maxUpload = 100 << 20

//export courier_send_file
func courier_send_file(threadID C.longlong, path *C.char, caption *C.char) C.int {
	c := getCore()
	if c == nil {
		lastError = "not started"
		return 1
	}
	if err := c.sendFile(int64(threadID), C.GoString(path), C.GoString(caption)); err != nil {
		lastError = err.Error()
		return 1
	}
	return 0
}

// videoMeta is what the app measured for a video it prepared (converted to MP4): the real size,
// the length, and a JPEG first frame. Zero values mean unknown.
type videoMeta struct {
	Width, Height int
	Seconds       float64
	Thumb         []byte
}

//export courier_send_video
func courier_send_video(threadID C.longlong, path, caption *C.char, width, height C.int, seconds C.double, thumbPath *C.char) C.int {
	c := getCore()
	if c == nil {
		lastError = "not started"
		return 1
	}
	meta := &videoMeta{Width: int(width), Height: int(height), Seconds: float64(seconds)}
	if tp := C.GoString(thumbPath); tp != "" {
		meta.Thumb, _ = os.ReadFile(tp)
	}
	if err := c.sendFileMeta(int64(threadID), C.GoString(path), C.GoString(caption), meta); err != nil {
		lastError = err.Error()
		return 1
	}
	return 0
}

var urlRe = regexp.MustCompile(`https?://\S+`)

// safeErr is an error's text without any URL in it (upload URLs carry tokens).
func safeErr(err error) string {
	if err == nil {
		return ""
	}
	t := urlRe.ReplaceAllString(err.Error(), "<url>")
	if len(t) > 200 {
		t = t[:200]
	}
	return t
}

// videoSeconds rounds a length up to whole seconds, like the reference client (nil if unknown).
func videoSeconds(s float64) *uint32 {
	if s <= 0 {
		return nil
	}
	n := uint32(s)
	if float64(n) < s {
		n++
	}
	return proto.Uint32(n)
}

func fileKind(mimeType string) string {
	switch {
	case mimeType == "image/gif":
		return "gif"
	case strings.HasPrefix(mimeType, "image/"):
		return "image"
	case strings.HasPrefix(mimeType, "video/"):
		return "video"
	case strings.HasPrefix(mimeType, "audio/"):
		return "audio"
	}
	return "file"
}

func (c *core) sendFile(threadID int64, path, caption string) error {
	return c.sendFileMeta(threadID, path, caption, nil)
}

func (c *core) sendFileMeta(threadID int64, path, caption string, meta *videoMeta) error {
	st, err := os.Stat(path)
	if err != nil {
		return errors.New("can't read the file")
	}
	if st.Size() > maxUpload {
		return fmt.Errorf("%s is too large (%.0f MB; the limit is 100 MB)", filepath.Base(path), float64(st.Size())/1048576)
	}
	data, err := os.ReadFile(path)
	if err != nil {
		return errors.New("can't read the file")
	}
	name := filepath.Base(path)
	mimeType := mime.TypeByExtension(strings.ToLower(filepath.Ext(name)))
	if mimeType == "" || mimeType == "application/octet-stream" {
		mimeType = http.DetectContentType(data)
	}
	mimeType = strings.Split(mimeType, ";")[0]
	kind := fileKind(mimeType)
	if tt, ok := c.threadKind(threadID); ok && tt.IsWhatsApp() {
		c.log.Info().Str("kind", kind).Str("mime", mimeType).Int("bytes", len(data)).Bool("prepared", meta != nil).Msg("send file: encrypted path")
		err = c.sendEncryptedFile(c.mapKey(threadID), tt, data, name, mimeType, kind, caption, meta)
	} else {
		c.log.Info().Str("kind", kind).Str("mime", mimeType).Int("bytes", len(data)).Bool("prepared", meta != nil).Msg("send file: plain path")
		err = c.sendPlainFile(threadID, data, name, mimeType, caption)
	}
	if err != nil {
		c.log.Err(err).Str("kind", kind).Msg("send file failed")
	}
	return err
}

func (c *core) sendPlainFile(threadID int64, data []byte, name, mimeType, caption string) error {
	resp, err := c.cli.GetHTTP().SendMercuryUploadRequest(c.ctx, threadID, &httpclient.MercuryUploadMedia{
		Filename: name, MimeType: mimeType, MediaData: data,
	})
	if err != nil {
		c.log.Warn().Str("why", safeErr(err)).Int("bytes", len(data)).Msg("send file: plain upload failed")
		return errors.New("upload failed")
	}
	id := resp.Payload.RealMetadata.GetFbId()
	if id == 0 {
		return errors.New("upload failed (no file id)")
	}
	task := &socket.SendMessageTask{
		ThreadId: threadID, Otid: methods.GenerateEpochID(),
		Source: table.MESSENGER_INBOX_IN_THREAD, InitiatingSource: table.FACEBOOK_INBOX,
		SendType: table.MEDIA, SyncGroup: 1, AttachmentFBIds: []int64{id}, Text: caption,
	}
	out, err := c.cli.ExecuteTasks(c.ctx, task)
	if err != nil {
		return err
	}
	if out != nil {
		c.emitTable(out, false)
		if len(out.LSMarkOptimisticMessageFailed) > 0 {
			return errors.New(cmpStr(out.LSMarkOptimisticMessageFailed[0].Message, "Facebook rejected the message"))
		}
	}
	return nil
}

func clamp400(w, h int) (int, int) {
	if w <= 0 || h <= 0 {
		return 0, 0
	}
	if w > h && w > 400 {
		return 400, h * 400 / w
	}
	if h > 400 {
		return w * 400 / h, 400
	}
	return w, h
}

// videoThumb extracts the first frame as JPEG with the ffmpeg command, if it's installed.
func videoThumb(data []byte) ([]byte, int, int) {
	bin, err := exec.LookPath("ffmpeg")
	if err != nil {
		for _, p := range []string{"/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"} {
			if _, e := os.Stat(p); e == nil {
				bin = p
				break
			}
		}
	}
	if bin == "" {
		return nil, 0, 0
	}
	dir, err := os.MkdirTemp("", "courier-thumb")
	if err != nil {
		return nil, 0, 0
	}
	defer os.RemoveAll(dir)
	in, out := filepath.Join(dir, "in"), filepath.Join(dir, "out.jpg")
	if os.WriteFile(in, data, 0o600) != nil {
		return nil, 0, 0
	}
	cmd := exec.Command(bin, "-loglevel", "error", "-y", "-i", in, "-frames:v", "1",
		"-vf", "scale='if(gt(iw,ih),min(960,iw),-2)':'if(gt(iw,ih),-2,min(960,ih))'", out)
	if cmd.Run() != nil {
		return nil, 0, 0
	}
	thumb, err := os.ReadFile(out)
	if err != nil {
		return nil, 0, 0
	}
	cfg, _, err := image.DecodeConfig(bytes.NewReader(thumb))
	if err != nil {
		return nil, 0, 0
	}
	return thumb, cfg.Width, cfg.Height
}

func (c *core) sendEncryptedFile(key int64, tt table.ThreadType, data []byte, name, mimeType, kind, caption string, meta *videoMeta) error {
	wa := c.e2ee
	if wa == nil || !wa.IsConnected() {
		return errors.New("encrypted chats are still connecting, try again in a moment")
	}
	mediaType := map[string]whatsmeow.MediaType{
		"image": whatsmeow.MediaImage, "gif": whatsmeow.MediaVideo, "video": whatsmeow.MediaVideo,
		"audio": whatsmeow.MediaAudio, "file": whatsmeow.MediaDocument,
	}[kind]
	up, err := wa.Upload(c.ctx, data, mediaType)
	if err != nil {
		c.log.Warn().Str("why", safeErr(err)).Int("bytes", len(data)).Msg("send file: encrypted upload failed")
		return errors.New("upload failed")
	}
	width, height := 0, 0
	if kind == "image" || kind == "gif" {
		if cfg, _, err := image.DecodeConfig(bytes.NewReader(data)); err == nil {
			width, height = cfg.Width, cfg.Height
		}
	}
	tw, th := clamp400(width, height)
	if tw == 0 && kind == "image" {
		tw, th = 400, 400
	}
	thumb := &waMediaTransport.WAMediaTransport_Ancillary_Thumbnail{ThumbnailWidth: proto.Uint32(uint32(tw)), ThumbnailHeight: proto.Uint32(uint32(th))}
	fileLength := proto.Uint64(uint64(len(data)))
	if kind == "video" {
		fileLength = nil
		td, w, h := []byte(nil), 0, 0
		if meta != nil && len(meta.Thumb) > 0 {
			if cfg, _, err := image.DecodeConfig(bytes.NewReader(meta.Thumb)); err == nil {
				td, w, h = meta.Thumb, cfg.Width, cfg.Height
			}
		}
		if td == nil {
			td, w, h = videoThumb(data)
		}
		if td != nil {
			width, height = w, h
			if tu, err := wa.Upload(c.ctx, td, whatsmeow.MediaImage); err == nil {
				thumb = &waMediaTransport.WAMediaTransport_Ancillary_Thumbnail{
					DownloadableThumbnail: &waMediaTransport.WAMediaTransport_Ancillary_Thumbnail_DownloadableThumbnail{
						FileSHA256: tu.FileSHA256, FileEncSHA256: tu.FileEncSHA256, DirectPath: &tu.DirectPath,
						MediaKey: tu.MediaKey, MediaKeyTimestamp: proto.Int64(time.Now().Unix()), ObjectID: &tu.ObjectID,
					},
					ThumbnailWidth: proto.Uint32(uint32(w)), ThumbnailHeight: proto.Uint32(uint32(h)),
				}
			}
		}
	}
	transport := &waMediaTransport.WAMediaTransport{
		Integral: &waMediaTransport.WAMediaTransport_Integral{
			FileSHA256: up.FileSHA256, MediaKey: up.MediaKey, FileEncSHA256: up.FileEncSHA256,
			DirectPath: &up.DirectPath, MediaKeyTimestamp: proto.Int64(time.Now().Unix()),
		},
		Ancillary: &waMediaTransport.WAMediaTransport_Ancillary{
			FileLength: fileLength, Mimetype: &mimeType, Thumbnail: thumb, ObjectID: &up.ObjectID,
		},
	}
	var capText *waCommon.MessageText
	if caption != "" {
		capText = &waCommon.MessageText{Text: proto.String(caption)}
	}
	var content waConsumerApplication.ConsumerApplication_Content_Content
	switch kind {
	case "image":
		m := &waConsumerApplication.ConsumerApplication_ImageMessage{Caption: capText}
		err = m.Set(&waMediaTransport.ImageTransport{
			Integral:  &waMediaTransport.ImageTransport_Integral{Transport: transport},
			Ancillary: &waMediaTransport.ImageTransport_Ancillary{Height: proto.Uint32(uint32(height)), Width: proto.Uint32(uint32(width))},
		})
		content = &waConsumerApplication.ConsumerApplication_Content_ImageMessage{ImageMessage: m}
	case "video", "gif":
		m := &waConsumerApplication.ConsumerApplication_VideoMessage{Caption: capText}
		var sidecar []byte
		if kind == "video" {
			sidecar = up.StreamingSidecar
		}
		err = m.Set(&waMediaTransport.VideoTransport{
			Integral: &waMediaTransport.VideoTransport_Integral{Transport: transport},
			Ancillary: videoAncillary(kind, width, height, meta, capText, sidecar),
		})
		content = &waConsumerApplication.ConsumerApplication_Content_VideoMessage{VideoMessage: m}
	case "audio":
		m := &waConsumerApplication.ConsumerApplication_AudioMessage{PTT: proto.Bool(false)}
		err = m.Set(&waMediaTransport.AudioTransport{
			Integral:  &waMediaTransport.AudioTransport_Integral{Transport: transport},
			Ancillary: &waMediaTransport.AudioTransport_Ancillary{},
		})
		content = &waConsumerApplication.ConsumerApplication_Content_AudioMessage{AudioMessage: m}
	default:
		m := &waConsumerApplication.ConsumerApplication_DocumentMessage{FileName: &name}
		err = m.Set(&waMediaTransport.DocumentTransport{
			Integral:  &waMediaTransport.DocumentTransport_Integral{Transport: transport},
			Ancillary: &waMediaTransport.DocumentTransport_Ancillary{},
		})
		content = &waConsumerApplication.ConsumerApplication_Content_DocumentMessage{DocumentMessage: m}
	}
	if err != nil {
		return errors.New("couldn't prepare the message")
	}
	msg := &waConsumerApplication.ConsumerApplication{
		Payload: &waConsumerApplication.ConsumerApplication_Payload{
			Payload: &waConsumerApplication.ConsumerApplication_Payload_Content{
				Content: &waConsumerApplication.ConsumerApplication_Content{Content: content},
			},
		},
	}
	id := fmt.Sprint(methods.GenerateEpochID())
	resp, err := wa.SendFBMessage(c.ctx, c.e2eeJID(key, tt), msg, &waMsgApplication.MessageApplication_Metadata{},
		whatsmeow.SendRequestExtra{ID: id})
	if err != nil {
		return err
	}
	// Show it right away, like live encrypted messages (own sends don't come back as events).
	text, atts, _ := fbContent(msg, nil)
	c.emit(Event{Type: "message", E2EE: true, ThreadID: fmt.Sprint(key), SenderID: fmt.Sprint(c.selfID),
		Text: text, Attachments: atts, TsMs: resp.Timestamp.UnixMilli(), FromMe: true, MsgID: id,
		Group: tt == table.ENCRYPTED_OVER_WA_GROUP})
	return nil
}

// videoAncillary is the video part of an encrypted media message. With the app's measurements it
// carries the real size and length (the reference client sends both); otherwise the thumbnail size.
func videoAncillary(kind string, width, height int, meta *videoMeta, capText *waCommon.MessageText, sidecar []byte) *waMediaTransport.VideoTransport_Ancillary {
	var seconds *uint32
	if meta != nil {
		if meta.Width > 0 && meta.Height > 0 {
			width, height = meta.Width, meta.Height
		}
		seconds = videoSeconds(meta.Seconds)
	}
	return &waMediaTransport.VideoTransport_Ancillary{
		Height: proto.Uint32(uint32(height)), Width: proto.Uint32(uint32(width)), Seconds: seconds, Caption: capText,
		GifPlayback: proto.Bool(kind == "gif"), Sidecar: sidecar, IsHd: proto.Bool(false),
	}
}

//export courier_send_reaction
func courier_send_reaction(threadID C.longlong, msgID, targetSender, emoji *C.char) C.int {
	c := getCore()
	if c == nil {
		lastError = "not started"
		return 1
	}
	if err := c.sendReaction(int64(threadID), C.GoString(msgID), C.GoString(targetSender), C.GoString(emoji)); err != nil {
		lastError = err.Error()
		return 1
	}
	return 0
}

// sendReaction reacts to a message; an empty emoji removes our reaction.
func (c *core) sendReaction(threadID int64, msgID, targetSender, emoji string) error {
	tt, _ := c.threadKind(threadID)
	if tt.IsWhatsApp() {
		key := c.mapKey(threadID)
		wa := c.e2ee
		if wa == nil || !wa.IsConnected() {
			return errors.New("encrypted chats are still connecting")
		}
		chat := c.e2eeJID(key, tt)
		mk := &waCommon.MessageKey{RemoteJID: proto.String(chat.String()), ID: proto.String(msgID)}
		if targetSender == fmt.Sprint(c.selfID) {
			mk.FromMe = proto.Bool(true)
		}
		if tt == table.ENCRYPTED_OVER_WA_GROUP && targetSender != "" {
			mk.Participant = proto.String(waTypes.NewJID(targetSender, waTypes.MessengerServer).String())
		}
		msg := &waConsumerApplication.ConsumerApplication{
			Payload: &waConsumerApplication.ConsumerApplication_Payload{
				Payload: &waConsumerApplication.ConsumerApplication_Payload_Content{
					Content: &waConsumerApplication.ConsumerApplication_Content{
						Content: &waConsumerApplication.ConsumerApplication_Content_ReactionMessage{
							ReactionMessage: &waConsumerApplication.ConsumerApplication_ReactionMessage{
								Key: mk, Text: proto.String(emoji), SenderTimestampMS: proto.Int64(time.Now().UnixMilli()),
							},
						},
					},
				},
			},
		}
		if _, err := wa.SendFBMessage(c.ctx, chat, msg, nil, whatsmeow.SendRequestExtra{ID: fmt.Sprint(methods.GenerateEpochID())}); err != nil {
			c.log.Err(err).Msg("reaction failed (encrypted)")
			return err
		}
		c.log.Info().Msg("reaction sent (encrypted)")
		c.emit(Event{Type: "reaction", E2EE: true, ThreadID: fmt.Sprint(key), MsgID: msgID, SenderID: fmt.Sprint(c.selfID), Text: emoji})
		return nil
	}
	_, err := c.cli.ExecuteTasks(c.ctx, &socket.SendReactionTask{
		ThreadKey: threadID, TimestampMs: time.Now().UnixMilli(), MessageID: msgID, ActorID: c.selfID,
		Reaction: emoji, SyncGroup: 1, SendAttribution: table.MESSENGER_INBOX_IN_THREAD,
	})
	if err != nil {
		c.log.Err(err).Msg("reaction failed (plain)")
		return err
	}
	c.log.Info().Msg("reaction sent (plain)")
	c.emit(Event{Type: "reaction", ThreadID: fmt.Sprint(threadID), MsgID: msgID, SenderID: fmt.Sprint(c.selfID), Text: emoji})
	return nil
}
