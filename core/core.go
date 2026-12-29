// Package main is Courier Native's protocol core: a thin wrapper around
// mautrix-meta's messagix library, compiled as a C static library
// (go build -buildmode=c-archive) and linked into the Rust app.
//
// The C interface is deliberately tiny and JSON-based:
//
//	courier_start(config_json)  -> 0 on success, else error string via courier_last_error
//	courier_next_event(timeout_ms) -> malloc'd JSON event or NULL on timeout
//	courier_free(ptr)
//	courier_stop()
package main

/*
#include <stdlib.h>
*/
import "C"

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"sync"
	"time"
	"unsafe"

	_ "github.com/mattn/go-sqlite3"
	"github.com/rs/zerolog"
	globallog "github.com/rs/zerolog/log"
	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waCommon"
	"go.mau.fi/whatsmeow/proto/waConsumerApplication"
	"go.mau.fi/whatsmeow/proto/waMsgApplication"
	"go.mau.fi/whatsmeow/store"
	"go.mau.fi/whatsmeow/store/sqlstore"
	waTypes "go.mau.fi/whatsmeow/types"
	"go.mau.fi/whatsmeow/types/events"
	waLog "go.mau.fi/whatsmeow/util/log"
	"google.golang.org/protobuf/proto"

	"go.mau.fi/mautrix-meta/pkg/messagix"
	"go.mau.fi/mautrix-meta/pkg/messagix/cookies"
	"go.mau.fi/mautrix-meta/pkg/messagix/methods"
	"go.mau.fi/mautrix-meta/pkg/messagix/socket"
	"go.mau.fi/mautrix-meta/pkg/messagix/table"
	"go.mau.fi/mautrix-meta/pkg/messagix/types"
)

type Config struct {
	// Path to a JSON file {"c_user": "...", "xs": "...", "datr": "...", "sb": "..."}.
	CookiesFile string `json:"cookies_file"`
	// Directory for the log, the E2EE key store and saved state.
	DataDir string `json:"data_dir"`
	// Register this app as a linked device and receive encrypted chats.
	E2EE bool `json:"e2ee"`
}

type Event struct {
	Type     string `json:"type"`
	ThreadID string `json:"thread_id,omitempty"`
	Name     string `json:"name,omitempty"`
	SenderID string `json:"sender_id,omitempty"`
	Text     string `json:"text,omitempty"`
	TsMs     int64  `json:"ts_ms,omitempty"`
	FromMe   bool   `json:"from_me,omitempty"`
	E2EE     bool   `json:"e2ee,omitempty"`
	MsgID    string `json:"msg_id,omitempty"`
	// Our own sends: the offline threading id Chatbox picked, which ties the bubble shown at once
	// ("otid:<id>") to the message Facebook stores.
	Otid    string `json:"otid,omitempty"`
	Unread  bool   `json:"unread,omitempty"`
	Group   bool   `json:"group,omitempty"`
	Initial bool   `json:"initial,omitempty"`
	Error   string `json:"error,omitempty"`
	MutedMs int64  `json:"muted_until_ms,omitempty"` // -1 = muted forever

	Attachments []Attachment `json:"attachments,omitempty"`
	// For "history" events.
	State    string `json:"state,omitempty"`
	Attempts int    `json:"attempts,omitempty"`
	ReadTsMs int64  `json:"read_ts_ms,omitempty"`
	Avatar   string `json:"avatar,omitempty"` // profile/thread picture URL (signed CDN link)
	// Replies: the message this one answers (id, sender, and a text snippet when known).
	ReplyTo     string `json:"reply_to,omitempty"`
	ReplySender string `json:"reply_sender,omitempty"`
	ReplyText   string `json:"reply_text,omitempty"`
}

// Attachment describes media on a message. URLs are signed CDN links that expire.
type Attachment struct {
	Kind     string `json:"kind"` // image, gif, video, audio, file, sticker, link
	Preview  string `json:"preview,omitempty"`
	URL      string `json:"url,omitempty"`
	Mime     string `json:"mime,omitempty"`
	Filename string `json:"filename,omitempty"`
	Title    string `json:"title,omitempty"`
	Width    int64  `json:"w,omitempty"`
	Height   int64  `json:"h,omitempty"`
	Size     int64  `json:"size,omitempty"`
	Duration int64  `json:"duration_ms,omitempty"`
	// Opaque download references for courier_download_media: the full file, and a smaller preview.
	Ref        string `json:"ref,omitempty"`
	PreviewRef string `json:"preview_ref,omitempty"`
}

func kindOf(t table.AttachmentType) string {
	switch t {
	case table.AttachmentTypeImage, table.AttachmentTypeEphemeralImage:
		return "image"
	case table.AttachmentTypeAnimatedImage:
		return "gif"
	case table.AttachmentTypeVideo, table.AttachmentTypeEphemeralVideo:
		return "video"
	case table.AttachmentTypeAudio, table.AttachmentTypeSoundBite:
		return "audio"
	case table.AttachmentTypeSticker, table.AttachmentTypeSelfieSticker, table.AttachmentTypeThirdPartySticker:
		return "sticker"
	case table.AttachmentTypeXMA:
		return "link"
	}
	return "file"
}

type core struct {
	cfg    Config
	log    zerolog.Logger
	cli    *messagix.Client
	e2ee   *whatsmeow.Client
	store  *sqlstore.Container
	selfID int64
	events chan Event
	cancel context.CancelFunc
	ctx    context.Context

	threadTypes sync.Map // int64 -> table.ThreadType
	// Encrypted chats have a Facebook thread key and a separate WhatsApp-side key (the chat JID's user part).
	// E2EE messages arrive under the WhatsApp key, so encrypted threads are shown under that key too.
	waKeys sync.Map // fb thread key (int64) -> wa thread key (int64)
	fbKeys sync.Map // wa thread key (int64) -> fb thread key (int64), for marking encrypted chats read on Facebook
	// Chats known to be end-to-end encrypted (sticky: a later plain thread record for the same key
	// must not turn an encrypted chat back into a plain one). key -> ENCRYPTED_OVER_WA_ONE_TO_ONE/GROUP.
	e2eeKinds sync.Map

	// Encrypted messages received but not yet marked read, per chat.
	unreadLock sync.Mutex
	unreadE2EE map[string][]pendingRead

	// Encrypted history (secure backup), see history.go.
	threadTs sync.Map // wa thread key (int64) -> last activity ms, for encrypted chats
	hist     histState

	// Plain chats: Facebook only tells this web session that "something changed" and Chatbox then
	// re-reads the chat list, which carries just the newest message per chat (and messagix does it at
	// most every 30 s). To show every message, a chat whose activity moves on gets its latest page
	// fetched, as when you open it. See refreshLatest.
	plainActivity sync.Map // plain thread key (int64) -> last activity ms seen
	refreshing    sync.Map // plain thread key (int64) -> struct{}, a fetch is queued or running
	watched       sync.Map // plain thread key (int64) -> time.Time: chats you sent to or are reading
	fetchedAt     sync.Map // plain thread key (int64) -> time.Time of the last latest-messages fetch
}

type pendingRead struct {
	id     waTypes.MessageID
	sender waTypes.JID
	ts     time.Time
}

var kindLogOnce sync.Once

var (
	mu        sync.Mutex
	current   *core
	lastError string
)

func (c *core) emit(e Event) {
	select {
	case c.events <- e:
	default:
		c.log.Warn().Str("type", e.Type).Msg("event queue full, dropping event")
	}
}

func (c *core) emitTable(tbl *table.LSTable, initial bool) {
	// Diagnostics: which tables arrived and which thread types (no content).
	{
		rv := reflect.ValueOf(tbl).Elem()
		tables := map[string]int{}
		for i := 0; i < rv.NumField(); i++ {
			if f := rv.Field(i); f.Kind() == reflect.Slice && f.Len() > 0 {
				tables[rv.Type().Field(i).Name] = f.Len()
			}
		}
		types := map[string]int{}
		for _, t := range tbl.LSDeleteThenInsertThread {
			k := fmt.Sprintf("type%d", t.ThreadType)
			if t.LastActivityTimestampMs == 0 {
				k += "_zero_ts"
			}
			types[k]++
		}
		c.log.Debug().Bool("initial", initial).Interface("tables", tables).Interface("thread_types", types).Msg("diag table")
	}
	for _, t := range tbl.LSDeleteThenInsertThread {
		c.threadTypes.Store(t.ThreadKey, t.ThreadType)
		c.emit(Event{
			Type: "thread", ThreadID: fmt.Sprint(t.ThreadKey), Name: t.ThreadName, Text: t.Snippet,
			TsMs: t.LastActivityTimestampMs, Initial: initial, E2EE: t.ThreadType.IsWhatsApp() || c.isEncrypted(c.mapKey(t.ThreadKey)),
			Group: !t.ThreadType.IsOneToOne(), Unread: t.LastReadWatermarkTimestampMs < t.LastActivityTimestampMs && t.SnippetSenderContactId != c.selfID,
			ReadTsMs: t.LastReadWatermarkTimestampMs,
			MutedMs:  t.MuteExpireTimeMs,
			Avatar:   cmpStr(t.ThreadPictureUrl, t.ThreadPictureUrlFallback),
		})
	}
	c.followPlainActivity(tbl, initial)
	for _, t := range tbl.LSSetThreadImageURL {
		c.emit(Event{Type: "thread_image", ThreadID: fmt.Sprint(c.mapKey(t.ThreadKey)), Avatar: cmpStr(t.ImageURL, t.ImageFallbackURL)})
	}
	for _, m := range tbl.LSUpdateThreadAuthorityAndMappingWithOTIDFromJID {
		if m.ThreadJID != 0 {
			c.waKeys.Store(m.ThreadKey, m.ThreadJID)
			c.fbKeys.Store(m.ThreadJID, m.ThreadKey)
		}
	}
	for _, h := range tbl.LSVerifyHybridThreadExists {
		if h.ThreadJID == 0 {
			continue
		}
		c.waKeys.Store(h.ThreadKey, h.ThreadJID)
		c.fbKeys.Store(h.ThreadJID, h.ThreadKey)
		kind := table.ENCRYPTED_OVER_WA_ONE_TO_ONE
		if h.IsGroupThread || h.ThreadType == table.ENCRYPTED_OVER_WA_GROUP || (!h.ThreadType.IsOneToOne() && h.ThreadType != 0) {
			kind = table.ENCRYPTED_OVER_WA_GROUP
		}
		c.markEncrypted(h.ThreadJID, kind)
	}
	// Encrypted (and hybrid) chats come as LSUpdateOrInsertThread rather than LSDeleteThenInsertThread.
	for _, t := range tbl.LSDeleteThenInsertThread {
		if t.LastReadWatermarkTimestampMs < t.LastActivityTimestampMs {
			c.log.Debug().Int64("type", int64(t.ThreadType)).Bool("watermark_zero", t.LastReadWatermarkTimestampMs == 0).
				Int64("behind_s", (t.LastActivityTimestampMs-t.LastReadWatermarkTimestampMs)/1000).
				Int64("unread_count", t.UnreadMessageCount).Bool("last_from_me", t.SnippetSenderContactId == c.selfID).Msg("unread diag: plain thread record")
		}
	}
	for _, t := range tbl.LSUpdateOrInsertThread {
		if t.LastReadWatermarkTimestampMs < t.LastActivityTimestampMs {
			c.log.Debug().Int64("type", int64(t.ThreadType)).Bool("watermark_zero", t.LastReadWatermarkTimestampMs == 0).
				Int64("behind_s", (t.LastActivityTimestampMs-t.LastReadWatermarkTimestampMs)/1000).
				Bool("last_from_me", t.SnippetSenderContactId == c.selfID).Msg("unread diag: encrypted thread record")
		}
	}
	for _, t := range tbl.LSUpdateOrInsertThread {
		key := c.mapKey(t.ThreadKey)
		c.threadTypes.Store(key, t.ThreadType)
		if t.ThreadType.IsWhatsApp() {
			c.markEncrypted(key, t.ThreadType)
		}
		if c.isEncrypted(key) {
			c.threadTs.Store(key, t.LastActivityTimestampMs)
		}
		c.emit(Event{
			Type: "thread", ThreadID: fmt.Sprint(key), Name: t.ThreadName, Text: t.Snippet,
			TsMs: t.LastActivityTimestampMs, Initial: initial, E2EE: t.ThreadType.IsWhatsApp() || c.isEncrypted(c.mapKey(t.ThreadKey)),
			Group: !t.ThreadType.IsOneToOne(), Unread: t.LastReadWatermarkTimestampMs < t.LastActivityTimestampMs && t.SnippetSenderContactId != c.selfID,
			ReadTsMs: t.LastReadWatermarkTimestampMs,
			MutedMs:  t.MuteExpireTimeMs,
			// Group pictures of encrypted chats only come in these records.
			Avatar: cmpStr(t.ThreadPictureUrl, t.ThreadPictureUrlFallback),
		})
	}
	for _, p := range tbl.LSAddParticipantIdToGroupThread {
		c.emit(Event{Type: "participant", ThreadID: fmt.Sprint(c.mapKey(p.ThreadKey)), SenderID: fmt.Sprint(p.ContactId), Name: p.Nickname, Initial: initial})
		if p.ContactId == c.selfID && p.ReadWatermarkTimestampMs > 0 {
			c.emitRead(fmt.Sprint(c.mapKey(p.ThreadKey)), p.ReadWatermarkTimestampMs, "participant-watermark")
		} else if p.ReadWatermarkTimestampMs > 0 {
			c.emit(Event{Type: "seen", ThreadID: fmt.Sprint(c.mapKey(p.ThreadKey)), SenderID: fmt.Sprint(p.ContactId), TsMs: p.ReadWatermarkTimestampMs, Initial: initial})
		}
	}
	for _, r := range tbl.LSUpsertReaction {
		c.emit(Event{Type: "reaction", ThreadID: fmt.Sprint(c.mapKey(r.ThreadKey)), MsgID: r.MessageId, SenderID: fmt.Sprint(r.ActorId), Text: r.Reaction, TsMs: r.TimestampMs})
	}
	for _, r := range tbl.LSDeleteReaction {
		c.emit(Event{Type: "reaction", ThreadID: fmt.Sprint(c.mapKey(r.ThreadKey)), MsgID: r.MessageId, SenderID: fmt.Sprint(r.ActorId), Text: ""})
	}
	// Chats read elsewhere (phone, facebook.com).
	for _, r := range tbl.LSMarkThreadRead {
		c.emitRead(fmt.Sprint(c.mapKey(r.ThreadKey)), r.LastReadWatermarkTimestampMs, "mark-thread-read")
	}
	for _, r := range tbl.LSMarkThreadReadV2 {
		c.emitRead(fmt.Sprint(c.mapKey(r.ThreadKey)), r.LastReadWatermarkTimestampMs, "mark-thread-read-v2")
	}
	for _, r := range tbl.LSUpdateReadReceipt {
		if r.ContactId == c.selfID {
			c.emitRead(fmt.Sprint(c.mapKey(r.ThreadKey)), r.ReadWatermarkTimestampMs, "read-receipt")
		} else if r.ReadWatermarkTimestampMs > 0 {
			// Someone else read the chat up to this point (drives the little read heads).
			c.log.Debug().Str("source", "plain-read-receipt").Msg("seen update")
			c.emit(Event{Type: "seen", ThreadID: fmt.Sprint(c.mapKey(r.ThreadKey)), SenderID: fmt.Sprint(r.ContactId), TsMs: r.ReadWatermarkTimestampMs})
		}
	}
	for _, ct := range tbl.LSVerifyContactRowExists {
		c.emit(Event{Type: "contact", SenderID: fmt.Sprint(ct.ContactId), Name: ct.Name, Initial: initial, Avatar: ct.ProfilePictureUrl})
	}
	for _, ct := range tbl.LSDeleteThenInsertContact {
		c.emit(Event{Type: "contact", SenderID: fmt.Sprint(ct.Id), Name: ct.Name, Initial: initial, Avatar: ct.ProfilePictureUrl})
	}
	upserts, inserts := tbl.WrapMessages()
	seen := map[string]bool{}
	for _, u := range upserts {
		for _, m := range u.Messages {
			seen[m.MessageId] = true
			c.emitMessage(m, initial)
		}
	}
	for _, m := range inserts {
		seen[m.MessageId] = true
		c.emitMessage(m, initial)
	}
	// Upserts without a message range are dropped by WrapMessages; keep their text at least.
	for _, m := range tbl.LSUpsertMessage {
		if !seen[m.MessageId] {
			c.emitMessage(&table.WrappedMessage{LSInsertMessage: m.ToInsert()}, initial)
		}
	}
}

func (c *core) emitMessage(m *table.WrappedMessage, initial bool) {
	var atts []Attachment
	for _, a := range m.BlobAttachments {
		atts = append(atts, withURLRefs(Attachment{Kind: kindOf(a.AttachmentType), Preview: a.PreviewUrl, URL: a.PlayableUrl,
			Mime: a.AttachmentMimeType, Filename: a.Filename, Width: a.PreviewWidth, Height: a.PreviewHeight,
			Size: a.Filesize, Duration: a.PlayableDurationMs}))
	}
	for _, a := range m.Attachments {
		atts = append(atts, withURLRefs(Attachment{Kind: kindOf(a.AttachmentType), Preview: a.PreviewUrl, URL: a.PlayableUrl,
			Mime: a.PlayableUrlMimeType, Filename: a.Filename, Width: a.PreviewWidth, Height: a.PreviewHeight}))
	}
	for _, a := range m.Stickers {
		atts = append(atts, withURLRefs(Attachment{Kind: "sticker", Preview: a.PreviewUrl, URL: a.PlayableUrl, Title: a.AccessibilitySummaryText}))
	}
	for _, a := range m.XMAAttachments {
		// For links, URL is the page to open; only the preview image is downloaded.
		// Shared links carry the page address in the attachment's call-to-action (often wrapped in
		// facebook.com/l.php), not in ActionUrl; the message text is then empty.
		link := a.ActionUrl
		if link == "" && a.CTA != nil {
			link = cmpStr(a.CTA.ActionUrl, a.CTA.NativeUrl)
		}
		att := Attachment{Kind: "link", Preview: a.PreviewUrl, URL: link, Title: a.TitleText, Filename: a.SubtitleText}
		if a.PreviewUrl != "" {
			att.PreviewRef = "url:" + a.PreviewUrl
		}
		atts = append(atts, att)
	}
	if m.StickerId != 0 && len(m.Stickers) == 0 {
		atts = append(atts, Attachment{Kind: "sticker"})
	}
	c.emit(Event{
		Type: "message", ThreadID: fmt.Sprint(m.ThreadKey), SenderID: fmt.Sprint(m.SenderId),
		Text: m.Text, TsMs: m.TimestampMs, FromMe: m.SenderId == c.selfID, Initial: initial, MsgID: m.MessageId,
		Otid:        m.OfflineThreadingId,
		Attachments: atts,
		ReplyTo:     m.ReplySourceId, ReplyText: cmpStr(m.ReplyMessageText, m.ReplySnippet), ReplySender: nonZero(m.ReplyToUserId),
	})
}

func nonZero(v int64) string {
	if v == 0 {
		return ""
	}
	return fmt.Sprint(v)
}

func (c *core) onMetaEvent(ctx context.Context, raw any) {
	switch evt := raw.(type) {
	case *table.LSTable:
		c.emitTable(evt, false)
	case *messagix.ConnectedEvent:
		c.emit(Event{Type: "connected"})
		go c.loadMoreThreads(ctx, 1, 5)   // regular inbox, beyond the first page
		go c.loadMoreThreads(ctx, 95, 20) // encrypted (end-to-end) chats live in their own list
		if c.cfg.E2EE && c.e2ee == nil {
			go func() {
				if err := c.connectE2EE(ctx); err != nil {
					c.log.Err(err).Msg("E2EE connect failed")
					c.emit(Event{Type: "error", Error: "encrypted chats: " + err.Error()})
				}
			}()
		}
	case *messagix.ReconnectedEvent:
		c.emit(Event{Type: "connected"})
	case *messagix.TransientDisconnectEvent:
		c.emit(Event{Type: "disconnected", Error: errString(evt.Err)})
	case *messagix.PermanentErrorEvent:
		c.emit(Event{Type: "fatal", Error: errString(evt.Err)})
	}
}

// loadMoreThreads pages through a thread list (sync group) like the web client does when you scroll.
func (c *core) loadMoreThreads(ctx context.Context, syncGroup int64, maxPages int) {
	log := c.log.With().Int64("sync_group", syncGroup).Logger()
	if err := c.cli.WaitForInitialThreadRange(ctx, syncGroup); err != nil {
		log.Err(err).Msg("thread list not ready")
		return
	}
	if syncGroup == 95 {
		// The first page of the encrypted list is requested at connect, but that reply is not passed
		// on as an event, so ask for it again and use the answer directly.
		tbl, err := c.cli.ExecuteTasks(ctx, &socket.FetchThreadsTask{
			ParentThreadKey: -1, ReferenceThreadKey: 0, ReferenceActivityTimestamp: 9999999999999,
			AdditionalPagesToFetch: 0, SyncGroup: 95,
		})
		if err != nil {
			log.Err(err).Msg("fetching encrypted thread list failed")
		} else if tbl != nil {
			c.cli.PostHandlePublishResponse(tbl)
			log.Error().Int("threads", len(tbl.LSDeleteThenInsertThread)).Int("ranges", len(tbl.LSUpsertSyncGroupThreadsRange)).Msg("diag: encrypted thread list first page")
			c.emitTable(tbl, true)
		}
	}
	for page := 0; page < maxPages; page++ {
		ks := c.cli.GetSyncGroupKeyStore(syncGroup)
		if ks == nil || !ks.HasMoreBefore {
			break
		}
		prev := ks.MinThreadKey
		gen := c.cli.ThreadRangeGeneration(syncGroup)
		_, tbl, err := c.cli.FetchMoreThreads(ctx, syncGroup)
		if err != nil {
			log.Err(err).Msg("fetch more threads failed")
			return
		}
		if tbl != nil {
			c.emitTable(tbl, true)
		}
		if err := c.cli.WaitForThreadRange(ctx, syncGroup, gen); err != nil {
			log.Err(err).Msg("waiting for thread range failed")
			return
		}
		if ks.MinThreadKey == prev {
			break
		}
		select {
		case <-time.After(time.Second):
		case <-ctx.Done():
			return
		}
	}
	log.Debug().Msg("thread list loaded")
}

func (c *core) connectE2EE(ctx context.Context) error {
	var dev *store.Device
	devices, err := c.store.GetAllDevices(ctx)
	if err != nil {
		return err
	}
	if len(devices) > 0 {
		dev = devices[0]
	}
	isNew := dev == nil
	if isNew {
		dev = c.store.NewDevice()
	}
	c.cli.SetDevice(dev)
	if isNew {
		c.emit(Event{Type: "status", Text: "registering this app as a new device for encrypted chats"})
		if err := c.cli.RegisterE2EE(ctx, c.selfID); err != nil {
			return fmt.Errorf("register device: %w", err)
		}
		if err := dev.Save(ctx); err != nil {
			return fmt.Errorf("save device: %w", err)
		}
	}
	wa, err := c.cli.PrepareE2EEClient()
	if err != nil {
		return err
	}
	wa.AddEventHandler(c.onE2EEEvent)
	if err := wa.Connect(); err != nil {
		return err
	}
	c.e2ee = wa
	return nil
}

func (c *core) onE2EEEvent(raw any) {
	switch evt := raw.(type) {
	case *events.Connected:
		c.emit(Event{Type: "e2ee_connected"})
		go c.checkHistory()
		kindLogOnce.Do(func() {
			go func() {
				for {
					select {
					case <-c.ctx.Done():
						return
					case <-time.After(45 * time.Second):
						c.log.Info().Interface("kinds", kindSummary()).Msg("encrypted message kinds so far")
					}
				}
			}()
		})
	case *events.FBMessage:
		if ca, ok := evt.Message.(*waConsumerApplication.ConsumerApplication); ok {
			if r := ca.GetPayload().GetContent().GetReactionMessage(); r != nil {
				c.emit(Event{Type: "reaction", E2EE: true, ThreadID: chatID(evt.Info.Chat), MsgID: r.GetKey().GetID(),
					SenderID: evt.Info.Sender.User, Text: r.GetText(), TsMs: evt.Info.Timestamp.UnixMilli()})
				return
			}
		}
		text, atts, ok := fbContent(evt.Message, nil)
		if !ok {
			return // reactions, edits, receipts etc. are handled in later milestones
		}
		if tid, err := strconv.ParseInt(chatID(evt.Info.Chat), 10, 64); err == nil {
			tt := table.ENCRYPTED_OVER_WA_ONE_TO_ONE
			if evt.Info.Chat.Server == waTypes.GroupServer {
				tt = table.ENCRYPTED_OVER_WA_GROUP
			}
			c.threadTypes.LoadOrStore(tid, tt)
			c.markEncrypted(tid, tt)
		}
		if !evt.Info.IsFromMe {
			c.unreadLock.Lock()
			key := chatID(evt.Info.Chat)
			c.unreadE2EE[key] = append(c.unreadE2EE[key], pendingRead{evt.Info.ID, evt.Info.Sender, evt.Info.Timestamp})
			c.unreadLock.Unlock()
		}
		c.emit(Event{
			Type: "message", E2EE: true, ThreadID: chatID(evt.Info.Chat), SenderID: evt.Info.Sender.User,
			Text: text, Attachments: atts, TsMs: evt.Info.Timestamp.UnixMilli(), FromMe: evt.Info.IsFromMe, MsgID: evt.Info.ID,
			Group:   evt.Info.Chat.Server == waTypes.GroupServer,
			ReplyTo: quotedID(evt), ReplySender: quotedSender(evt),
		})
	case *events.Receipt:
		// Reads from our own other devices: "read-self", or a plain read/played receipt sent by us.
		ownRead := evt.Type == waTypes.ReceiptTypeReadSelf ||
			(evt.IsFromMe && (evt.Type == waTypes.ReceiptTypeRead || evt.Type == waTypes.ReceiptTypePlayed || evt.Type == waTypes.ReceiptTypePlayedSelf))
		if ownRead {
			c.emitRead(chatID(evt.Chat), evt.Timestamp.UnixMilli()+999, "encrypted-receipt:"+string(evt.Type))
		} else if !evt.IsFromMe && (evt.Type == waTypes.ReceiptTypeRead || evt.Type == waTypes.ReceiptTypePlayed) {
			// Someone else read these messages; the ids let the app pin the head to the exact message.
			c.log.Debug().Str("source", "encrypted-receipt").Int("ids", len(evt.MessageIDs)).Bool("group", evt.IsGroup).Msg("seen update")
			c.emit(Event{Type: "seen", ThreadID: chatID(evt.Chat), SenderID: evt.Sender.User, TsMs: evt.Timestamp.UnixMilli(), Text: strings.Join(evt.MessageIDs, ",")})
		} else {
			c.log.Debug().Str("type", string(evt.Type)).Bool("from_me", evt.IsFromMe).Msg("receipt (not ours)")
		}
	case *events.UndecryptableMessage:
		c.emit(Event{Type: "message", E2EE: true, ThreadID: chatID(evt.Info.Chat), SenderID: evt.Info.Sender.User,
			Text: "[could not decrypt]", TsMs: evt.Info.Timestamp.UnixMilli()})
	case *events.LoggedOut:
		c.emit(Event{Type: "error", Error: "encrypted chats: this device was logged out"})
	}
}

func chatID(j waTypes.JID) string { return j.User }

func quotedID(evt *events.FBMessage) string {
	return evt.FBApplication.GetMetadata().GetQuotedMessage().GetStanzaID()
}

func quotedSender(evt *events.FBMessage) string {
	p := evt.FBApplication.GetMetadata().GetQuotedMessage().GetParticipant()
	if j, err := waTypes.ParseJID(p); err == nil {
		return j.User
	}
	return ""
}

// mapKey returns the key an encrypted chat is shown under (its WhatsApp-side key), or the key unchanged.
func (c *core) mapKey(fbKey int64) int64 {
	if wa, ok := c.waKeys.Load(fbKey); ok {
		return wa.(int64)
	}
	return fbKey
}

// emitRead reports that our account read a chat up to ts (from any device), with where it came from.
func (c *core) emitRead(key string, ts int64, source string) {
	c.log.Debug().Str("source", source).Msg("read update")
	c.emit(Event{Type: "read", ThreadID: key, TsMs: ts, Text: source})
}

func (c *core) markEncrypted(key int64, kind table.ThreadType) {
	if kind != table.ENCRYPTED_OVER_WA_GROUP {
		kind = table.ENCRYPTED_OVER_WA_ONE_TO_ONE
	}
	c.e2eeKinds.Store(key, kind)
}

func (c *core) isEncrypted(key int64) bool {
	_, ok := c.e2eeKinds.Load(key)
	return ok
}

// threadKind says how to talk to a chat shown under key: its encrypted kind if it is (or became)
// an end-to-end encrypted chat, else its plain thread type.
func (c *core) threadKind(key int64) (table.ThreadType, bool) {
	if k, ok := c.e2eeKinds.Load(c.mapKey(key)); ok {
		return k.(table.ThreadType), true
	}
	if t, ok := c.threadTypes.Load(key); ok {
		return t.(table.ThreadType), true
	}
	return 0, false
}

func errString(err error) string {
	if err == nil {
		return ""
	}
	return err.Error()
}

func start(cfgJSON string) error {
	mu.Lock()
	defer mu.Unlock()
	if current != nil {
		return errors.New("already started")
	}
	var cfg Config
	if err := json.Unmarshal([]byte(cfgJSON), &cfg); err != nil {
		return fmt.Errorf("bad config: %w", err)
	}
	if err := os.MkdirAll(cfg.DataDir, 0o700); err != nil {
		return err
	}
	logFile, err := os.OpenFile(filepath.Join(cfg.DataDir, "core.log"), os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		return err
	}
	log := zerolog.New(logFile).With().Timestamp().Logger().Level(zerolog.DebugLevel)

	raw, err := os.ReadFile(cfg.CookiesFile)
	if err != nil {
		return fmt.Errorf("read cookies: %w", err)
	}
	ck := &cookies.Cookies{Platform: types.Facebook}
	if err := json.Unmarshal(raw, ck); err != nil {
		return fmt.Errorf("parse cookies: %w", err)
	}
	if missing := ck.GetMissingCookieNames(); len(missing) > 0 {
		return fmt.Errorf("cookies file is missing %v", missing)
	}

	ctx, cancel := context.WithCancel(log.WithContext(context.Background()))
	c := &core{cfg: cfg, log: log, events: make(chan Event, 10000), cancel: cancel, ctx: ctx, selfID: ck.GetUserID(),
		unreadE2EE: map[string][]pendingRead{}}
	// messagix logs protocol-schema warnings to zerolog's global logger; keep them out of the terminal.
	globallog.Logger = log.With().Str("component", "messagix-global").Logger().Level(zerolog.ErrorLevel)
	if cfg.E2EE {
		dsn := "file:" + filepath.Join(cfg.DataDir, "e2ee.db") + "?_foreign_keys=on&_journal_mode=WAL"
		c.store, err = sqlstore.New(ctx, "sqlite3", dsn, waLog.Zerolog(log.With().Str("component", "e2ee-store").Logger()))
		if err != nil {
			cancel()
			return fmt.Errorf("open key store: %w", err)
		}
	}
	c.cli = messagix.NewClient(ck, log.With().Str("component", "messagix").Logger(), &messagix.Config{})
	c.cli.SetEventHandler(c.onMetaEvent)
	current = c
	c.startVideoSweeper()

	go func() {
		c.emit(Event{Type: "status", Text: "loading facebook.com/messages"})
		user, initial, err := c.cli.LoadMessagesPage(ctx)
		if err != nil {
			c.emit(Event{Type: "fatal", Error: "load inbox: " + err.Error()})
			return
		}
		c.emit(Event{Type: "self", SenderID: fmt.Sprint(c.selfID), Name: user.GetName()})
		c.emitTable(initial, true)
		if err := c.cli.Connect(ctx); err != nil {
			c.emit(Event{Type: "fatal", Error: "connect: " + err.Error()})
		}
	}()
	return nil
}

//export courier_start
func courier_start(cfg *C.char) C.int {
	if err := start(C.GoString(cfg)); err != nil {
		lastError = err.Error()
		return 1
	}
	return 0
}

//export courier_last_error
func courier_last_error() *C.char { return C.CString(lastError) }

//export courier_next_event
func courier_next_event(timeoutMs C.int) *C.char {
	mu.Lock()
	c := current
	mu.Unlock()
	if c == nil {
		return nil
	}
	select {
	case e := <-c.events:
		b, _ := json.Marshal(e)
		return C.CString(string(b))
	case <-time.After(time.Duration(timeoutMs) * time.Millisecond):
		return nil
	}
}

func getCore() *core {
	mu.Lock()
	defer mu.Unlock()
	return current
}

func sendText(threadID int64, text string) error { return sendTextReply(threadID, text, "", "") }

//export courier_send_text_reply
func courier_send_text_reply(threadID C.longlong, text, replyID, replySender *C.char) C.int {
	if err := sendTextReply(int64(threadID), C.GoString(text), C.GoString(replyID), C.GoString(replySender)); err != nil {
		lastError = err.Error()
		return 1
	}
	return 0
}

func sendTextReply(threadID int64, text, replyID, replySender string) error {
	c := getCore()
	if c == nil {
		return errors.New("not started")
	}
	// Show the message at once, before Facebook answers. The bubble's id is "otid:<otid>"; the
	// message Facebook stores carries the same offline threading id, which swaps it for the real one.
	otid := methods.GenerateEpochID()
	tt, _ := c.threadKind(threadID)
	key := threadID
	if tt.IsWhatsApp() {
		key = c.mapKey(threadID)
	}
	started := time.Now()
	c.emit(Event{Type: "message", ThreadID: fmt.Sprint(key), SenderID: fmt.Sprint(c.selfID), Text: text,
		TsMs: started.UnixMilli(), FromMe: true, MsgID: fmt.Sprintf("otid:%d", otid), Otid: fmt.Sprint(otid),
		E2EE: tt.IsWhatsApp(), ReplyTo: replyID, ReplySender: replySender})
	err := c.sendTextOTID(threadID, tt, otid, text, replyID, replySender)
	if err != nil {
		// Facebook didn't take it: take the bubble away again (the app puts the text back in the box).
		c.emit(Event{Type: "message_removed", ThreadID: fmt.Sprint(key), MsgID: fmt.Sprintf("otid:%d", otid)})
		return err
	}
	c.log.Debug().Int64("otid", otid).Int64("ms", time.Since(started).Milliseconds()).Msg("send: acknowledged")
	return nil
}

func (c *core) sendTextOTID(threadID int64, tt table.ThreadType, otid int64, text, replyID, replySender string) error {
	if tt.IsWhatsApp() {
		c.log.Info().Int64("thread_type", int64(tt)).Int64("otid", otid).Msg("send: encrypted path")
		err := c.sendEncryptedText(c.mapKey(threadID), tt, otid, text, replyID, replySender)
		if err != nil {
			c.log.Err(err).Msg("send failed (encrypted)")
		}
		return err
	}
	c.log.Info().Int64("thread_type", int64(tt)).Int64("otid", otid).Msg("send: plain path")
	task := &socket.SendMessageTask{
		ThreadId: threadID, Otid: otid, Text: text,
		Source: table.MESSENGER_INBOX_IN_THREAD, InitiatingSource: table.FACEBOOK_INBOX,
		SendType: table.TEXT, SyncGroup: 1,
	}
	if replyID != "" {
		var sender int64
		fmt.Sscan(replySender, &sender)
		task.ReplyMetaData = &socket.ReplyMetaData{ReplyMessageId: replyID, ReplySourceType: 1, ReplyType: 0, ReplySender: sender}
	}
	resp, err := c.cli.ExecuteTasks(c.ctx, task)
	if err != nil {
		c.log.Err(err).Msg("send failed (plain)")
		return err
	}
	// The response usually carries no message, only the id Facebook gave it (LSReplaceOptimsiticMessage).
	if resp != nil {
		if len(resp.LSMarkOptimisticMessageFailed) > 0 {
			reason := resp.LSMarkOptimisticMessageFailed[0].Message
			if reason == "" {
				reason = "Facebook rejected the message"
			}
			c.log.Error().Str("reason", reason).Msg("send failed (plain): rejected")
			return errors.New(reason)
		}
		c.emitTable(resp, false)
		for _, r := range resp.LSReplaceOptimsiticMessage {
			if r.OfflineThreadingId == fmt.Sprint(otid) && r.MessageId != "" {
				// Same bubble, now under Facebook's id (so reactions and replies to it work).
				c.emit(Event{Type: "message", ThreadID: fmt.Sprint(threadID), SenderID: fmt.Sprint(c.selfID), Text: text,
					TsMs: otid >> 22, FromMe: true, MsgID: r.MessageId, Otid: r.OfflineThreadingId, Name: "sent",
					Group: !tt.IsOneToOne(), ReplyTo: replyID, ReplySender: replySender})
			}
		}
	}
	// Fetch the chat's latest messages shortly, for Facebook's own copy (exact time, link previews).
	c.watch(threadID)
	c.refreshLatest(threadID, 1500*time.Millisecond, "sent")
	return nil
}

// watch marks a plain chat as one you're using right now: any "something changed" signal from
// Facebook then fetches its latest messages straight away instead of waiting for the chat list.
func (c *core) watch(key int64) { c.watched.Store(key, time.Now()) }

const watchFor = 3 * time.Minute

// followPlainActivity fetches the latest page of plain chats whose activity moved on, so messages
// that the chat list skipped (it carries only the newest per chat) still show up.
func (c *core) followPlainActivity(tbl *table.LSTable, initial bool) {
	for _, t := range tbl.LSDeleteThenInsertThread {
		if t.ThreadType.IsWhatsApp() || c.isEncrypted(c.mapKey(t.ThreadKey)) {
			continue
		}
		prev, known := c.plainActivity.Load(t.ThreadKey)
		if known && t.LastActivityTimestampMs <= prev.(int64) {
			continue
		}
		c.plainActivity.Store(t.ThreadKey, t.LastActivityTimestampMs)
		if known && !initial {
			c.refreshLatest(t.ThreadKey, 0, "activity")
		}
	}
	if initial {
		return
	}
	// A bare sequence bump: something changed somewhere, and the chat list follows in up to 30 s.
	// Chats in use get their latest messages now.
	if len(tbl.LSUpsertSequenceId) > 0 && len(tbl.LSDeleteThenInsertThread) == 0 && len(tbl.LSUpsertMessage) == 0 && len(tbl.LSInsertMessage) == 0 {
		c.watched.Range(func(k, v any) bool {
			if time.Since(v.(time.Time)) > watchFor {
				c.watched.Delete(k)
			} else {
				c.refreshLatest(k.(int64), 300*time.Millisecond, "bump")
			}
			return true
		})
	}
}

// refreshLatest fetches a plain chat's newest messages (as opening it does), once at a time per chat.
func (c *core) refreshLatest(key int64, delay time.Duration, why string) {
	// Sequence bumps come every few seconds while anything happens; one fetch per 2 s is plenty.
	if last, ok := c.fetchedAt.Load(key); ok && why == "bump" && time.Since(last.(time.Time)) < 2*time.Second {
		return
	}
	if _, busy := c.refreshing.LoadOrStore(key, struct{}{}); busy {
		return
	}
	time.AfterFunc(delay, func() {
		defer c.refreshing.Delete(key)
		if c.ctx.Err() != nil {
			return
		}
		started := time.Now()
		c.fetchedAt.Store(key, started)
		resp, err := c.cli.ExecuteTasks(c.ctx, &socket.CreateThreadTask{ThreadFBID: key, SyncGroup: 1})
		if err != nil {
			c.log.Warn().Err(err).Str("why", why).Msg("latest messages fetch failed")
			return
		}
		if resp == nil {
			return
		}
		n := len(resp.LSUpsertMessage) + len(resp.LSInsertMessage)
		c.log.Debug().Str("why", why).Int("messages", n).Int64("ms", time.Since(started).Milliseconds()).Msg("latest messages fetched")
		for _, t := range resp.LSDeleteThenInsertThread {
			if prev, ok := c.plainActivity.Load(t.ThreadKey); !ok || t.LastActivityTimestampMs > prev.(int64) {
				c.plainActivity.Store(t.ThreadKey, t.LastActivityTimestampMs)
			}
		}
		c.emitTable(resp, false)
	})
}

func (c *core) e2eeJID(threadID int64, tt table.ThreadType) waTypes.JID {
	server := waTypes.MessengerServer
	if tt == table.ENCRYPTED_OVER_WA_GROUP {
		server = waTypes.GroupServer
	}
	return waTypes.NewJID(fmt.Sprint(threadID), server)
}

func (c *core) sendEncryptedText(threadID int64, tt table.ThreadType, otid int64, text, replyID, replySender string) error {
	wa := c.e2ee
	if wa == nil || !wa.IsConnected() {
		if !c.cfg.E2EE {
			return errors.New("encrypted chats are turned off")
		}
		return errors.New("encrypted chats are still connecting, try again in a moment")
	}
	msg := &waConsumerApplication.ConsumerApplication{
		Payload: &waConsumerApplication.ConsumerApplication_Payload{
			Payload: &waConsumerApplication.ConsumerApplication_Payload_Content{
				Content: &waConsumerApplication.ConsumerApplication_Content{
					Content: &waConsumerApplication.ConsumerApplication_Content_MessageText{
						MessageText: &waCommon.MessageText{Text: proto.String(text)},
					},
				},
			},
		},
	}
	meta := &waMsgApplication.MessageApplication_Metadata{}
	if replyID != "" {
		meta.QuotedMessage = &waMsgApplication.MessageApplication_Metadata_QuotedMessage{
			StanzaID:    proto.String(replyID),
			Participant: proto.String(waTypes.NewJID(replySender, waTypes.MessengerServer).String()),
		}
	}
	id := fmt.Sprint(otid)
	resp, err := wa.SendFBMessage(c.ctx, c.e2eeJID(threadID, tt), msg, meta, whatsmeow.SendRequestExtra{ID: id})
	if err != nil {
		return err
	}
	// Our own sends don't come back as events: swap the pending bubble for the sent message.
	c.emit(Event{Type: "message", E2EE: true, ThreadID: fmt.Sprint(threadID), SenderID: fmt.Sprint(c.selfID),
		Text: text, TsMs: resp.Timestamp.UnixMilli(), FromMe: true, MsgID: id, Otid: id,
		Group: tt == table.ENCRYPTED_OVER_WA_GROUP, ReplyTo: replyID, ReplySender: replySender})
	return nil
}

func (c *core) markEncryptedRead(threadID int64, tt table.ThreadType, upTo time.Time) {
	key := fmt.Sprint(threadID)
	c.unreadLock.Lock()
	pending := c.unreadE2EE[key]
	var keep []pendingRead
	bySender := map[waTypes.JID][]waTypes.MessageID{}
	for _, p := range pending {
		if p.ts.After(upTo) {
			keep = append(keep, p)
		} else {
			bySender[p.sender] = append(bySender[p.sender], p.id)
		}
	}
	c.unreadE2EE[key] = keep
	c.unreadLock.Unlock()
	// Facebook's own read state for the chat lives on its Facebook thread key (sync group 95);
	// that is what other devices and the unread counters follow.
	if fb, ok := c.fbKeys.Load(threadID); ok {
		ts := upTo.UnixMilli()
		if ts%1000 == 0 {
			ts += 999
		}
		_, err := c.cli.ExecuteTasks(c.ctx, &socket.ThreadMarkReadTask{ThreadId: fb.(int64), LastReadWatermarkTs: ts, SyncGroup: 95})
		if err != nil {
			c.log.Err(err).Msg("mark read (encrypted chat, facebook side) failed")
		} else {
			c.log.Info().Msg("mark read sent (encrypted chat, facebook side)")
		}
	} else {
		c.log.Debug().Msg("mark read: no facebook key known for this encrypted chat")
	}
	if c.e2ee == nil {
		return
	}
	n := 0
	for sender, ids := range bySender {
		if err := c.e2ee.MarkRead(c.ctx, ids, time.Now(), c.e2eeJID(threadID, tt), sender); err != nil {
			c.log.Err(err).Msg("encrypted read receipt failed")
		} else {
			n += len(ids)
		}
	}
	if n > 0 {
		c.log.Info().Int("messages", n).Msg("encrypted read receipts sent")
	}
}

//export courier_send_text
func courier_send_text(threadID C.longlong, text *C.char) C.int {
	if err := sendText(int64(threadID), C.GoString(text)); err != nil {
		lastError = err.Error()
		return 1
	}
	return 0
}

// courier_fetch_history asks for messages older than the given reference message.
// Results arrive asynchronously as normal "message" events.
//
//export courier_fetch_history
func courier_fetch_history(threadID C.longlong, refTsMs C.longlong, refMsgID *C.char) C.int {
	c := getCore()
	if c == nil {
		return 1
	}
	tid, ref := int64(threadID), C.GoString(refMsgID)
	if tt, ok := c.threadKind(tid); ok && tt.IsWhatsApp() {
		go c.fetchEncryptedHistory(c.mapKey(tid), tt == table.ENCRYPTED_OVER_WA_GROUP, int64(refTsMs))
		return 0
	}
	go func() {
		var task socket.Task = &socket.FetchMessagesTask{
			ThreadKey: tid, ReferenceTimestampMs: int64(refTsMs), ReferenceMessageId: ref,
			SyncGroup: 1, Cursor: c.cli.GetCursor(1),
		}
		if ref == "" {
			task = &socket.CreateThreadTask{ThreadFBID: tid, SyncGroup: 1}
		}
		resp, err := c.cli.ExecuteTasks(c.ctx, task)
		if err != nil {
			c.log.Err(err).Int64("thread", tid).Msg("fetch history failed")
			return
		}
		if resp != nil {
			c.emitTable(resp, false)
		}
	}()
	return 0
}

//export courier_mark_read
func courier_mark_read(threadID C.longlong, tsMs C.longlong) C.int {
	c := getCore()
	if c == nil {
		return 1
	}
	if tt, ok := c.threadKind(int64(threadID)); ok && tt.IsWhatsApp() {
		go c.markEncryptedRead(c.mapKey(int64(threadID)), tt, time.UnixMilli(int64(tsMs)))
		return 0
	}
	go func() {
		_, err := c.cli.ExecuteTasks(c.ctx, &socket.ThreadMarkReadTask{
			ThreadId: int64(threadID), LastReadWatermarkTs: int64(tsMs), SyncGroup: 1,
		})
		if err != nil {
			c.log.Err(err).Msg("mark read (plain chat) failed")
		} else {
			c.log.Info().Msg("mark read sent (plain chat)")
		}
	}()
	return 0
}

//export courier_free
func courier_free(p *C.char) { C.free(unsafe.Pointer(p)) }

//export courier_stop
func courier_stop() {
	mu.Lock()
	defer mu.Unlock()
	if current == nil {
		return
	}
	if current.e2ee != nil {
		current.e2ee.Disconnect()
	}
	current.cli.Disconnect()
	current.cancel()
	current = nil
}

func main() {}

// courier_refresh_reads asks Facebook again for the first page of the chat list the given chat is
// in (the same read-only request that brings read positions at startup) and passes on only the
// other people's read positions for that chat. Result: a "reads_checked" event (error on failure).
//
//export courier_refresh_reads
func courier_refresh_reads(threadID C.longlong) C.int {
	c := getCore()
	if c == nil || c.cli == nil {
		return 1
	}
	go c.refreshReads(int64(threadID))
	return 0
}

func (c *core) refreshReads(key int64) {
	sg := 1
	if c.isEncrypted(key) {
		sg = 95
	} else {
		// The app asks this for the chat open in the focused window: keep that chat live.
		c.watch(key)
	}
	tbl, err := c.cli.ExecuteTasks(c.ctx, &socket.FetchThreadsTask{
		ParentThreadKey: -1, ReferenceThreadKey: 0, ReferenceActivityTimestamp: 9999999999999,
		AdditionalPagesToFetch: 0, SyncGroup: sg,
	})
	if err != nil || tbl == nil {
		msg := "no answer"
		if err != nil {
			msg = redactURLs(err.Error())
		}
		c.log.Warn().Str("error", msg).Msg("reads check failed")
		c.emit(Event{Type: "reads_checked", Error: msg})
		return
	}
	n := 0
	for _, r := range tbl.LSUpdateReadReceipt {
		if c.mapKey(r.ThreadKey) == key && r.ContactId != c.selfID && r.ReadWatermarkTimestampMs > 0 {
			c.emit(Event{Type: "seen", ThreadID: fmt.Sprint(key), SenderID: fmt.Sprint(r.ContactId), TsMs: r.ReadWatermarkTimestampMs, Name: "poll"})
			n++
		}
	}
	for _, p := range tbl.LSAddParticipantIdToGroupThread {
		if c.mapKey(p.ThreadKey) == key && p.ContactId != c.selfID && p.ReadWatermarkTimestampMs > 0 {
			c.emit(Event{Type: "seen", ThreadID: fmt.Sprint(key), SenderID: fmt.Sprint(p.ContactId), TsMs: p.ReadWatermarkTimestampMs, Name: "poll"})
			n++
		}
	}
	c.log.Debug().Int("sync_group", sg).Int("receipts", len(tbl.LSUpdateReadReceipt)).Int("participants", len(tbl.LSAddParticipantIdToGroupThread)).Int("for_chat", n).Msg("reads check")
	c.emit(Event{Type: "reads_checked"})
}
