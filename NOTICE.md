# Third-party software

Chatbox includes or uses the following software. Thanks to their authors.

| Component | Use | License |
|---|---|---|
| [mautrix-meta](https://github.com/mautrix/meta) (`messagix`) | Messenger protocol (linked into the core) | AGPL-3.0 |
| [whatsmeow](https://github.com/tulir/whatsmeow) | Encrypted chats (linked into the core) | MPL-2.0 |
| [Slint](https://slint.dev) | UI toolkit | Used under its GPL-3.0 option, which is compatible with Chatbox's AGPL-3.0-or-later |
| [FFmpeg](https://ffmpeg.org) | Video and audio decoding. Dynamically linked; the release builds ship the shared libraries next to the app. | LGPL-2.1-or-later, or GPL-2.0-or-later for builds with GPL parts enabled (such as Homebrew's and MSYS2's). Source: https://ffmpeg.org/download.html |
| [yt-dlp](https://github.com/yt-dlp/yt-dlp) | Video links. Not bundled: downloaded from its official releases at runtime and verified. | Unlicense |
| [Deno](https://deno.com) | JavaScript runtime used by yt-dlp for YouTube. Not bundled: downloaded at runtime and verified. | MIT |
| [ffmpeg-sys-next](https://github.com/zmwangx/rust-ffmpeg-sys) (vendored in `third_party/`, with a one-line fix for MinGW builds) | FFmpeg bindings | WTFPL |
| Rust crates (serde, image, rusqlite/SQLite, cpal, notify-rust, arboard, rfd, chrono, emojis, objc2, sha2, ...) | App | MIT and/or Apache-2.0 (SQLite: public domain) |
| Go modules (zerolog, go.mau.fi/util, ...) | Core | MIT / MPL-2.0 / BSD-style; see `core/go.mod` |

"Facebook" and "Messenger" are trademarks of Meta Platforms, Inc. Chatbox is not affiliated with Meta.
