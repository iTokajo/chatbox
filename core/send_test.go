package main

import (
	"errors"
	"strings"
	"testing"
)

func TestVideoSecondsRoundsUp(t *testing.T) {
	cases := map[float64]uint32{2.99: 3, 3: 3, 0.2: 1, 61.01: 62}
	for in, want := range cases {
		if got := videoSeconds(in); got == nil || *got != want {
			t.Fatalf("videoSeconds(%v) = %v, want %d", in, got, want)
		}
	}
	if videoSeconds(0) != nil {
		t.Fatal("unknown length should be left out")
	}
}

func TestVideoAncillaryUsesMeasuredSizeAndLength(t *testing.T) {
	a := videoAncillary("video", 400, 259, &videoMeta{Width: 1670, Height: 1080, Seconds: 2.99}, nil, nil)
	if a.GetWidth() != 1670 || a.GetHeight() != 1080 || a.GetSeconds() != 3 || a.GetGifPlayback() {
		t.Fatalf("got %dx%d %ds gif=%v", a.GetWidth(), a.GetHeight(), a.GetSeconds(), a.GetGifPlayback())
	}
	b := videoAncillary("video", 400, 259, nil, nil, nil)
	if b.GetWidth() != 400 || b.GetHeight() != 259 || b.Seconds != nil {
		t.Fatal("without measurements it keeps the thumbnail size and no length")
	}
}

func TestSafeErrDropsURLs(t *testing.T) {
	got := safeErr(errors.New(`Post "https://upload.example.com/x?token=SECRET": EOF`))
	if strings.Contains(got, "SECRET") || !strings.Contains(got, "<url>") {
		t.Fatalf("got %q", got)
	}
}
