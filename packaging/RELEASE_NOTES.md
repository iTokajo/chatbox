Bug-fix release.

**Fixed**
- **Crash and closing bubble while typing in a chat head:** when a message arrived while you were typing in a chat head's mini chat, the bubble could close itself (losing your draft) and Chatbox could crash. The bubble now stays open, keeps your draft, and the new message just appears.
- **Heads never steal focus:** chat heads, the peek bubble, the × target and the undo toast no longer take keyboard focus or pull Chatbox's main window to the front. That also fixes the main window repeatedly jumping on top and ignoring clicks.
- **Crash log and safe start:** if Chatbox ever crashes, the reason is written to `crash.log` in its data folder, and the next start keeps chat heads hidden (Settings → Show chat heads brings them back).

**Downloads**
- macOS (Apple Silicon): `Chatbox-macos-arm64.zip`
- Linux (x86_64): `Chatbox-linux-x86_64.AppImage`
- Windows (x86_64): `Chatbox-windows-x86_64.zip`

**Known limits** (unchanged): the builds are unsigned (on macOS, right-click → Open the first time), Windows and Linux are much less tested, chat heads are off on Wayland, pinned chats don't sync with Facebook, and yt-dlp and deno are downloaded on first use. Unofficial: not affiliated with Meta.
