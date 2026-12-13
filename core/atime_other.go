//go:build !darwin

package main

import (
	"os"
	"time"
)

// Other platforms: modification time only (we touch files when they're used).
func fileAccessTime(info os.FileInfo) time.Time { return time.Time{} }
