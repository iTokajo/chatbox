package main

// Encrypted chat history from Messenger's secure backup ("secure storage" PIN).
// Mirrors mautrix-meta's bridge flow (pkg/connector/login_history.go, history.go, backfill_e2ee.go).
//
// The PIN never leaves restoreHistory: it is not logged, stored or put in events.

/*
#include <stdlib.h>
*/
import "C"

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"sync"
	"time"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waArmadilloBackupMessage"
	"go.mau.fi/whatsmeow/proto/waConsumerApplication"
	"go.mau.fi/whatsmeow/proto/waMsgApplication"
	waTypes "go.mau.fi/whatsmeow/types"
	"go.mau.fi/whatsmeow/types/events"
	"google.golang.org/protobuf/proto"

	"go.mau.fi/mautrix-meta/pkg/messagix/securehistory"
	"go.mau.fi/mautrix-meta/pkg/messagix/table"
)

type histState struct {
	mu        sync.Mutex
	device    *securehistory.Device
	backup    *securehistory.Backup
	loaded    bool
	restoring bool
	cursor    map[int64]int64 // thread -> next "before" timestamp
	done      map[int64]bool  // thread -> no more history
	fetching  map[int64]bool
	prefetch  bool
}

func (c *core) histPath() string { return filepath.Join(c.cfg.DataDir, "history-device.json") }

// histDevice returns the enrolled archive device, loading it from disk the first time.
func (c *core) histDevice() *securehistory.Device {
	h := &c.hist
	h.mu.Lock()
	defer h.mu.Unlock()
	if !h.loaded {
		h.loaded = true
		if data, err := os.ReadFile(c.histPath()); err == nil {
			var dev securehistory.Device
			if json.Unmarshal(data, &dev) == nil && dev.ID != "" {
				h.device = &dev
			}
		}
	}
	return h.device
}

func (c *core) saveHistDevice(dev *securehistory.Device) error {
	data, err := json.Marshal(dev)
	if err != nil {
		return err
	}
	tmp := c.histPath() + ".tmp"
	if err := os.WriteFile(tmp, data, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, c.histPath())
}

func (c *core) dropHistDevice() {
	h := &c.hist
	h.mu.Lock()
	h.device = nil
	h.cursor, h.done = nil, nil
	h.mu.Unlock()
	_ = os.Remove(c.histPath())
}

func (c *core) emitHistory(state string, attempts int, errText string) {
	c.emit(Event{Type: "history", State: state, Attempts: attempts, Error: errText})
}

// checkHistory runs once the encrypted connection is up: tells the app whether a PIN is needed.
func (c *core) checkHistory() {
	if c.histDevice() != nil {
		c.emitHistory("restored", 0, "")
		c.prefetchHistory()
		return
	}
	backup, err := c.cli.GetSecureHistoryClient().GetBackup(c.ctx)
	switch {
	case errors.Is(err, securehistory.ErrNoPINBackup):
		c.emitHistory("no_backup", 0, "")
	case err != nil:
		c.log.Warn().Err(err).Msg("history: checking for a backup failed")
		c.emitHistory("error", 0, "couldn't check for a backup")
	default:
		c.hist.mu.Lock()
		c.hist.backup = backup
		c.hist.mu.Unlock()
		c.emitHistory("pin_needed", 0, "")
	}
}

//export courier_restore_history
func courier_restore_history(pin *C.char) C.int {
	c := getCore()
	if c == nil {
		return 1
	}
	p := C.GoString(pin)
	go c.restoreHistory(p)
	return 0
}

func (c *core) restoreHistory(pin string) {
	h := &c.hist
	h.mu.Lock()
	if h.restoring {
		h.mu.Unlock()
		return
	}
	h.restoring = true
	backup := h.backup
	h.mu.Unlock()
	defer func() { h.mu.Lock(); h.restoring = false; h.mu.Unlock() }()

	if len(pin) != 6 {
		c.emitHistory("error", 0, "the PIN has 6 digits")
		return
	}
	if !c.waitForE2EE(30 * time.Second) {
		c.emitHistory("error", 0, "encrypted chats aren't connected yet")
		return
	}
	hc := c.cli.GetSecureHistoryClient()
	if backup == nil {
		var err error
		backup, err = hc.GetBackup(c.ctx)
		if errors.Is(err, securehistory.ErrNoPINBackup) {
			c.emitHistory("no_backup", 0, "")
			return
		} else if err != nil {
			c.log.Warn().Err(err).Msg("history: getting backup failed")
			c.emitHistory("error", 0, "couldn't reach the backup")
			return
		}
	}
	recovery, err := hc.RecoverPIN(c.ctx, backup, pin)
	pin = ""
	if err != nil {
		var rerr *securehistory.RecoveryError
		switch {
		case errors.Is(err, securehistory.ErrRecoveryUnavailable):
			c.emitHistory("unavailable", 0, "")
		case errors.As(err, &rerr) && rerr.AttemptsRemaining != nil:
			if *rerr.AttemptsRemaining == 0 {
				c.emitHistory("locked", 0, "")
			} else {
				c.emitHistory("wrong_pin", *rerr.AttemptsRemaining, "")
			}
		default:
			c.log.Warn().Err(err).Msg("history: PIN recovery failed")
			c.emitHistory("error", 0, "recovery failed")
		}
		return
	}
	fail := func(step string, err error) {
		c.log.Warn().Err(err).Str("step", step).Msg("history: restore failed")
		c.emitHistory("error", 0, step+" failed")
	}
	virtual, err := hc.GetVirtualDevice(c.ctx, backup, c.selfID, recovery.Code)
	if err != nil {
		fail("unlocking the backup", err)
		return
	}
	epochs, err := virtual.DeriveEpochs()
	if err != nil {
		fail("reading the backup keys", err)
		return
	}
	enrollment, err := virtual.PrepareDevice(backup.ID, hc.RegistrationID, c.e2ee.Store.IdentityKey, epochs)
	if err != nil {
		fail("preparing this device", err)
		return
	}
	enrollment.Device.Enrollment = enrollment.Info
	// Save before enrolling, so a crash in between doesn't lose the keys.
	if err := c.saveHistDevice(enrollment.Device); err != nil {
		fail("saving the keys", err)
		return
	}
	device, err := hc.AddDevice(c.ctx, enrollment)
	if err != nil {
		if _, ok := errors.AsType[*securehistory.EnrollmentError](err); ok {
			_ = os.Remove(c.histPath())
		}
		fail("enrolling this device", err)
		return
	}
	if err := c.saveHistDevice(device); err != nil {
		fail("saving the keys", err)
		return
	}
	h.mu.Lock()
	h.device, h.loaded = device, true
	h.cursor, h.done = nil, nil
	h.mu.Unlock()
	c.log.Info().Msg("history: encrypted history restored")
	c.emitHistory("restored", 0, "")
	c.prefetchHistory()
}

func (c *core) waitForE2EE(timeout time.Duration) bool {
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if c.e2ee != nil && c.e2ee.IsConnected() {
			return true
		}
		select {
		case <-c.ctx.Done():
			return false
		case <-time.After(500 * time.Millisecond):
		}
	}
	return false
}

// prefetchHistory loads one page for the most recent encrypted chats, so the list has preview lines.
func (c *core) prefetchHistory() {
	h := &c.hist
	h.mu.Lock()
	if h.prefetch {
		h.mu.Unlock()
		return
	}
	h.prefetch = true
	h.mu.Unlock()
	defer func() { h.mu.Lock(); h.prefetch = false; h.mu.Unlock() }()

	type entry struct {
		key int64
		ts  int64
	}
	var list []entry
	c.threadTs.Range(func(k, v any) bool {
		list = append(list, entry{k.(int64), v.(int64)})
		return true
	})
	sort.Slice(list, func(i, j int) bool { return list[i].ts > list[j].ts })
	if len(list) > 30 {
		list = list[:30]
	}
	for _, e := range list {
		h.mu.Lock()
		_, started := h.cursor[e.key]
		h.mu.Unlock()
		if started {
			continue
		}
		kind, _ := c.threadKind(e.key)
		c.fetchEncryptedHistory(e.key, kind == table.ENCRYPTED_OVER_WA_GROUP, 0)
		select {
		case <-c.ctx.Done():
			return
		case <-time.After(300 * time.Millisecond):
		}
	}
}

// fetchEncryptedHistory loads the page of archived messages before refTs (or before the last page
// loaded for this chat) and emits them as message events.
func (c *core) fetchEncryptedHistory(key int64, isGroup bool, refTs int64) {
	device := c.histDevice()
	if device == nil {
		return
	}
	h := &c.hist
	h.mu.Lock()
	if h.cursor == nil {
		h.cursor, h.done, h.fetching = map[int64]int64{}, map[int64]bool{}, map[int64]bool{}
	}
	if h.fetching == nil {
		h.fetching = map[int64]bool{}
	}
	if h.done[key] || h.fetching[key] {
		h.mu.Unlock()
		return
	}
	before := time.Now().Add(time.Minute).UnixMilli()
	if cur, ok := h.cursor[key]; ok {
		before = cur
	}
	if refTs > 0 && refTs < before {
		before = refTs
	}
	h.fetching[key] = true
	h.mu.Unlock()
	defer func() { h.mu.Lock(); delete(h.fetching, key); h.mu.Unlock() }()

	threadID := strconv.FormatInt(key, 10)
	hc := c.cli.GetSecureHistoryClient()
	page, err := hc.FetchMessages(c.ctx, device, threadID, true, before, 30)
	switch {
	case errors.Is(err, securehistory.ErrArchiveThreadNotFound) || errors.Is(err, securehistory.ErrArchiveRangeRejected):
		h.mu.Lock()
		h.cursor[key], h.done[key] = before, true
		h.mu.Unlock()
		return
	case errors.Is(err, securehistory.ErrArchiveDeleted) || errors.Is(err, securehistory.ErrArchiveBackupMismatch):
		c.log.Warn().Err(err).Msg("history: backup no longer available")
		c.dropHistDevice()
		c.emitHistory("pin_needed", 0, "")
		return
	case err != nil:
		c.log.Warn().Err(err).Msg("history: fetching a page failed")
		return
	}
	if page.Epochs != nil && len(page.Epochs.Edges) > 0 {
		if updated, err := device.WithEpochs(page.Epochs); err == nil {
			device = updated
			h.mu.Lock()
			h.device = updated
			h.mu.Unlock()
			if err := c.saveHistDevice(updated); err != nil {
				c.log.Warn().Err(err).Msg("history: saving epochs failed")
			}
		} else {
			c.log.Warn().Err(err).Msg("history: applying epochs failed")
		}
	}
	hasMore := page.Range != nil && page.Range.HasMoreBefore != nil && *page.Range.HasMoreBefore
	next := before
	if page.Range != nil {
		next = page.Range.Before
	}
	h.mu.Lock()
	h.cursor[key] = next
	if !hasMore || next >= before {
		h.done[key] = true
	}
	h.mu.Unlock()

	count := 0
	for _, m := range page.Decrypt(c.ctx, device, threadID, c.selfID, isGroup) {
		if ev, ok := c.archiveEvent(m, threadID, isGroup); ok {
			c.emit(ev)
			count++
		}
	}
	c.log.Debug().Int("messages", count).Bool("more", hasMore).Msg("history: page loaded")
}

// decodeArchive turns a backed-up message into the same form live encrypted messages have.
func decodeArchive(msg *waArmadilloBackupMessage.BackupMessage) (*events.FBMessage, error) {
	payload, ok := msg.GetPayload().(*waArmadilloBackupMessage.BackupMessage_EncryptedTransportMessage)
	if !ok {
		return nil, nil // transport events, admin messages etc.
	}
	var app waMsgApplication.MessageApplication
	if err := proto.Unmarshal(payload.EncryptedTransportMessage, &app); err != nil {
		return nil, err
	}
	decoded, err := whatsmeow.DecodeFBApplication(&app)
	if err != nil {
		return nil, err
	}
	return &decoded, nil
}

func (c *core) archiveEvent(m *securehistory.DecryptedMessage, threadID string, isGroup bool) (Event, bool) {
	if m == nil || m.Message == nil || m.Message.Message == nil {
		return Event{}, false
	}
	parent, err := decodeArchive(m.Message.Message)
	if err != nil || parent == nil {
		return Event{}, false
	}
	meta := m.Message.Message.GetMetadata()
	if meta.GetMessageID() == "" || meta.GetSenderID() == "" {
		return Event{}, false
	}
	paths := map[string]string{}
	for _, a := range m.Attachments {
		if a.ObjectID != "" && a.URL != "" {
			paths[a.ObjectID] = a.URL
		}
	}
	text, atts, ok := fbContent(parent.Message, paths)
	if !ok {
		return Event{}, false
	}
	// Supplementals: a revoke hides the message; the latest edit replaces its text.
	var editTs int64
	for _, sup := range m.Supplementals {
		if sup == nil || sup.Message == nil {
			continue
		}
		dec, err := decodeArchive(sup.Message)
		if err != nil || dec == nil {
			continue
		}
		ca, ok := dec.Message.(*waConsumerApplication.ConsumerApplication)
		if !ok {
			continue
		}
		if rv := ca.GetPayload().GetApplicationData().GetRevoke(); rv != nil {
			if id := rv.GetKey().GetID(); id == "" || id == meta.GetMessageID() {
				return Event{}, false
			}
		}
		if rx := ca.GetPayload().GetContent().GetReactionMessage(); rx != nil {
			if id := rx.GetKey().GetID(); id == "" || id == meta.GetMessageID() {
				if actor := sup.Message.GetMetadata().GetSenderID(); actor != "" {
					c.emit(Event{Type: "reaction", E2EE: true, ThreadID: threadID, MsgID: meta.GetMessageID(), SenderID: actor,
						Text: rx.GetText(), TsMs: sup.TimestampMS})
				}
			}
			continue
		}
		if ed := ca.GetPayload().GetContent().GetEditMessage(); ed != nil && ed.GetMessage() != nil {
			if id := ed.GetKey().GetID(); id != "" && id != meta.GetMessageID() {
				continue
			}
			if sup.TimestampMS >= editTs && len(atts) == 0 {
				editTs = sup.TimestampMS
				text = ed.GetMessage().GetText()
			}
		}
	}
	sender := meta.GetSenderID()
	return Event{
		Type: "message", E2EE: true, ThreadID: threadID, SenderID: sender,
		Text: text, Attachments: atts, TsMs: m.Message.TimestampMS,
		FromMe: sender == strconv.FormatInt(c.selfID, 10), MsgID: meta.GetMessageID(),
		Group: isGroup, Initial: true,
		ReplyTo: parent.FBApplication.GetMetadata().GetQuotedMessage().GetStanzaID(),
		ReplySender: func() string {
			if j, err := waTypes.ParseJID(parent.FBApplication.GetMetadata().GetQuotedMessage().GetParticipant()); err == nil {
				return j.User
			}
			return ""
		}(),
	}, true
}
