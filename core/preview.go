package main

// Link previews: fetch a page's Open Graph metadata when Facebook didn't send any.
// Safe fetch: http(s) only, public addresses only, 5 s, 512 KB, 3 redirects, no cookies.

/*
#include <stdlib.h>
*/
import "C"

import (
	"context"
	"errors"
	"io"
	"net"
	"net/http"
	"net/url"
	"strings"
	"syscall"
	"time"

	"golang.org/x/net/html"
)

var previewSem = make(chan struct{}, 3)

var previewHTTP = &http.Client{
	Timeout: 5 * time.Second,
	Transport: &http.Transport{
		Proxy: nil,
		DialContext: (&net.Dialer{
			Timeout: 5 * time.Second,
			// Refuse private, loopback and link-local destinations (also after DNS and redirects).
			Control: func(network, address string, _ syscall.RawConn) error {
				host, _, err := net.SplitHostPort(address)
				if err != nil {
					return err
				}
				ip := net.ParseIP(host)
				if ip == nil || ip.IsLoopback() || ip.IsPrivate() || ip.IsLinkLocalUnicast() || ip.IsLinkLocalMulticast() ||
					ip.IsUnspecified() || ip.IsMulticast() || ip.IsInterfaceLocalMulticast() {
					return errors.New("address not allowed")
				}
				return nil
			},
		}).DialContext,
		TLSHandshakeTimeout:   5 * time.Second,
		ResponseHeaderTimeout: 5 * time.Second,
		MaxIdleConns:          4,
	},
	CheckRedirect: func(req *http.Request, via []*http.Request) error {
		if len(via) >= 3 {
			return errors.New("too many redirects")
		}
		if req.URL.Scheme != "http" && req.URL.Scheme != "https" {
			return errors.New("bad redirect")
		}
		return nil
	},
}

//export courier_fetch_preview
func courier_fetch_preview(rawURL *C.char) C.int {
	c := getCore()
	if c == nil {
		return 1
	}
	u := C.GoString(rawURL)
	go c.fetchPreview(u)
	return 0
}

func (c *core) fetchPreview(rawURL string) {
	select {
	case previewSem <- struct{}{}:
	case <-c.ctx.Done():
		return
	}
	defer func() { <-previewSem }()
	att, err := getPreview(c.ctx, rawURL)
	if err != nil {
		c.log.Debug().Str("error", redactURLs(err.Error())).Msg("link preview failed")
		c.emit(Event{Type: "preview", MsgID: rawURL, Error: "no preview"})
		return
	}
	c.emit(Event{Type: "preview", MsgID: rawURL, Attachments: []Attachment{att}})
}

func getPreview(ctx context.Context, rawURL string) (Attachment, error) {
	u, err := url.Parse(rawURL)
	if err != nil || (u.Scheme != "http" && u.Scheme != "https") || u.Host == "" {
		return Attachment{}, errors.New("bad url")
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, u.String(), nil)
	if err != nil {
		return Attachment{}, err
	}
	req.Header.Set("User-Agent", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
	req.Header.Set("Accept", "text/html,application/xhtml+xml;q=0.9,*/*;q=0.5")
	req.Header.Set("Accept-Language", "en,pl;q=0.8")
	resp, err := previewHTTP.Do(req)
	if err != nil {
		return Attachment{}, err
	}
	defer resp.Body.Close()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return Attachment{}, errors.New("http " + resp.Status)
	}
	if ct := resp.Header.Get("Content-Type"); ct != "" && !strings.Contains(ct, "html") {
		return Attachment{}, errors.New("not html")
	}
	meta := map[string]string{}
	title := ""
	z := html.NewTokenizer(io.LimitReader(resp.Body, 512<<10))
	inTitle := false
loop:
	for {
		switch z.Next() {
		case html.ErrorToken:
			break loop
		case html.StartTagToken, html.SelfClosingTagToken:
			name, hasAttr := z.TagName()
			switch string(name) {
			case "meta":
				var key, val string
				for hasAttr {
					var k, v []byte
					k, v, hasAttr = z.TagAttr()
					switch strings.ToLower(string(k)) {
					case "property", "name":
						key = strings.ToLower(string(v))
					case "content":
						val = string(v)
					}
				}
				if key != "" && val != "" {
					if _, seen := meta[key]; !seen {
						meta[key] = strings.TrimSpace(val)
					}
				}
			case "title":
				inTitle = title == ""
			case "body":
				if len(meta) > 0 {
					break loop // metadata lives in <head>
				}
			}
		case html.TextToken:
			if inTitle {
				title = strings.TrimSpace(string(z.Text()))
				inTitle = false
			}
		case html.EndTagToken:
			if n, _ := z.TagName(); string(n) == "head" && len(meta) > 0 {
				break loop
			}
		}
	}
	pick := func(keys ...string) string {
		for _, k := range keys {
			if v := meta[k]; v != "" {
				return html.UnescapeString(v)
			}
		}
		return ""
	}
	att := Attachment{
		Kind:     "link",
		URL:      rawURL,
		Title:    cmpStr(pick("og:title", "twitter:title"), html.UnescapeString(title)),
		Filename: pick("og:description", "twitter:description", "description"),
		Mime:     pick("og:site_name"),
	}
	if img := pick("og:image", "og:image:url", "twitter:image", "twitter:image:src"); img != "" {
		if ref, err := resp.Request.URL.Parse(img); err == nil && (ref.Scheme == "https" || ref.Scheme == "http") {
			att.Preview = ref.String()
			att.PreviewRef = "url:" + ref.String()
		}
	}
	if att.Title == "" && att.Filename == "" && att.Preview == "" {
		return Attachment{}, errors.New("no metadata")
	}
	return att, nil
}
