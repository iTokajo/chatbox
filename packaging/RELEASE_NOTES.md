First release of Chatbox, an unofficial native desktop client for Facebook Messenger.

**Downloads**
- macOS (Apple Silicon): `Chatbox-macos-arm64.zip`
- Linux (x86_64): `Chatbox-linux-x86_64.AppImage`
- Windows (x86_64): `Chatbox-windows-x86_64.zip`

See the README for signing in (session cookies) and first-run steps.

**Known limits**
- The builds are unsigned. macOS needs right-click → Open (or `xattr -d com.apple.quarantine`), and Windows SmartScreen shows a warning.
- It was developed and used on macOS. The Windows and Linux builds are much less tested.
- Chat heads are off on Wayland.
- Pinned chats are local to Chatbox and don't sync with Facebook.
- yt-dlp and deno are downloaded on first use of a video link, not bundled.
- Unofficial: not affiliated with Meta. Use your own account at your own risk.
