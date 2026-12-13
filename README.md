# Chatbox

An unofficial, native desktop client for Facebook Messenger, for macOS, Linux and Windows. It has no web view: the UI is [Slint](https://slint.dev) (Rust), and the protocol is a Go core built on [mautrix-meta](https://github.com/mautrix/meta)'s `messagix` and [whatsmeow](https://github.com/tulir/whatsmeow).

![Chatbox showing a demo chat with a link card, a photo and replies](docs/screenshot.png)

*The screenshot uses the built-in demo data (`chatbox --demo`): the names and pictures are made up.*

> **Unofficial.** Chatbox is not affiliated with, endorsed by or supported by Meta. It signs in with **your own Facebook account and session cookies** and talks to Facebook the way the web client does. That may break at any time, and automated or unusual clients can get accounts checked or restricted. **Use it at your own risk.**

## Features

- Chat list with unread badges, mute state, search (⌘K) and **pinned chats** you can reorder
- **Encrypted chats**: Chatbox registers as a linked device on your account. Older encrypted history can be restored with your Messenger PIN.
- Photos, GIFs, stickers and files; **video playback** in the app (ffmpeg), with videos from new messages downloaded ahead of time
- Link cards, and video links (YouTube, Shorts, Facebook reels, TikTok) shown as playable videos via [yt-dlp](https://github.com/yt-dlp/yt-dlp)
- Reactions, replies, forwarding (short videos can be forwarded as real video files), copy and save
- Read receipts as small head bubbles under messages
- **Chat heads**: floating chat bubbles with a compact chat, like Messenger used to have on phones
- Desktop notifications, Dock or taskbar badge, attachments by button, paste or drag and drop
- A small local cache, so the chat list appears instantly at start

Not supported yet: calls, stories, voice recording, editing settings of your Facebook account, and syncing Facebook's own "pinned chats" (Chatbox's pins are local).

## Install

Download the build for your system from [Releases](../../releases).

**macOS (Apple Silicon):** unzip `Chatbox-macos-arm64.zip` and move `Chatbox.app` to Applications. The build isn't signed or notarized, so the first time either right-click the app and choose **Open**, or run:

```sh
xattr -d com.apple.quarantine /Applications/Chatbox.app
```

**Linux (x86_64):** `chmod +x Chatbox-linux-x86_64.AppImage` and run it. Chat heads need X11; on Wayland they stay off.

**Windows (x86_64):** unzip `Chatbox-windows-x86_64.zip` and run `chatbox.exe`. SmartScreen may warn because the build isn't signed: choose **More info → Run anyway**.

yt-dlp and deno (used for video links) are not bundled. Chatbox downloads the official releases into its data folder the first time they're needed, and verifies their checksums.

## Sign in

Chatbox uses the cookies of a facebook.com session from your browser. They stay on your computer and are only sent to facebook.com.

1. Log in at https://www.facebook.com in your browser.
2. Open the developer tools: in Chrome go to Application → Cookies → `https://www.facebook.com`, and in Safari go to Storage → Cookies.
3. Put the values of `c_user`, `xs`, `datr`, `sb` and `fr` into `cookies.json` in Chatbox's data folder:

   ```json
   {"c_user": "...", "xs": "...", "datr": "...", "sb": "...", "fr": "..."}
   ```

   The data folder is `~/.chatbox` on macOS, `~/.local/share/chatbox` on Linux and `%APPDATA%\Chatbox` on Windows. You can also pass `--cookies <file>`.
4. Start Chatbox. On the first start it registers as a linked device for encrypted chats (you'll see it in your account's devices). Pass `--no-e2ee` to skip encrypted chats.

Treat `cookies.json` like a password, and log out of that browser session to revoke it.

To look around without an account: `chatbox --demo`.

## Build from source

You need Go 1.26+ (the module asks for the 1.27 toolchain; `GOTOOLCHAIN=auto` fetches it), Rust (stable), pkg-config and ffmpeg development libraries.

```sh
# macOS
brew install go ffmpeg pkg-config
# Debian/Ubuntu
sudo apt install golang pkg-config clang libavcodec-dev libavformat-dev libavutil-dev libavfilter-dev \
  libavdevice-dev libswscale-dev libswresample-dev libasound2-dev libfontconfig1-dev libxkbcommon-dev libdbus-1-dev

cd app
GOTOOLCHAIN=auto cargo build --release
./target/release/chatbox --demo
```

`app/build.rs` compiles the Go core in `core/` as a C static library and links it into the single `chatbox` binary. On Windows, build with the `x86_64-pc-windows-gnu` target in an MSYS2 MinGW64 shell (see `.github/workflows/release.yml`).

## Layout

- `core/`: the Go protocol core (Messenger LightSpeed via messagix, encrypted chats via whatsmeow, media, link previews, yt-dlp)
- `app/`: the Rust app and the Slint UI (`app/ui/app.slint`)
- `packaging/`: app bundle and desktop metadata

## License

Chatbox is free software under the **GNU Affero General Public License v3.0 or later** (see [LICENSE](LICENSE)), because it links mautrix-meta, which is AGPL-3.0. Third-party components and their licenses are listed in [NOTICE.md](NOTICE.md).
