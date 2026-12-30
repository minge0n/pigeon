# Pigeon

Pigeon is a native mail and calendar client written in Rust for macOS, Windows, and Linux. It renders its interface with [GPUI](https://crates.io/crates/gpui) (120 Hz Metal on macOS, DirectX on Windows, and Wayland/Vulkan on Linux) and stores local data in SQLite with WAL mode and FTS5 full-text search (including Hangul character-pair indexing).

Pigeon runs on Apple Silicon (`aarch64`) Macs with macOS 14 or later, Windows (`x86_64`), and Linux (`x86_64`, Wayland). It connects directly from your device to your mail and calendar providers with no relay server in between. Each conversation is either Active or Done, where Done moves the conversation to your server's Archive folder so every mail client stays in sync.

Pigeon is open source under the [MIT License](LICENSE). [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) lists the projects it builds on. Visit [pigeon.mingeon.me](https://pigeon.mingeon.me), download builds from [GitHub Releases](https://github.com/minge0n/pigeon/releases), or write to [pigeon@mingeon.me](mailto:pigeon@mingeon.me).

## Install

Download the package for your platform from [GitHub Releases](https://github.com/minge0n/pigeon/releases):

| Platform | Target | Artifact | Notes |
|---|---|---|---|
| macOS (Apple Silicon, macOS 14+) | `macos-aarch64` | `Pigeon-<version>-macos-aarch64.dmg` | Notarized disk image; open and drag `Pigeon.app` into `/Applications`. Auto-updates via `Pigeon-<version>-macos-aarch64.zip`. There is no Intel build. |
| Windows (`x86_64`) | `windows-x86_64` | `Pigeon-<version>-windows-x86_64.zip` | Extract `pigeon.exe` into a writable folder and launch it. Auto-updates in place from the signed `.zip`. |
| Linux (`x86_64`, Wayland) | `linux-x86_64` | `Pigeon-<version>-linux-x86_64.tar.gz` | Extract `pigeon` (plus optional `Pigeon.desktop` and `pigeon.svg`) into a writable folder (for example `~/.local/bin/`). Auto-updates in place from the signed `.tar.gz`. |

- Stable releases publish under `v*` tags (`releases/latest`) with all platform packages and one unified Ed25519-signed `latest.json`.
- Alpha releases publish every verified commit on `main` as a permanent `alpha-<version>` prerelease behind the rolling [`alpha`](https://github.com/minge0n/pigeon/releases/tag/alpha) feed pointer.
- After installation, Pigeon updates itself from GitHub Releases on macOS, Windows, and Linux.

## Providers and sign-in

When you open Pigeon without an account, the onboarding window asks for your email address. Pigeon detects built-in providers and queries RFC 1035 DNS `MX`, `SRV`, and `SPF` records to find custom-domain hosts such as Google Workspace or Microsoft 365.

### Google

Sign in with Google uses desktop loopback PKCE OAuth2 (RFC 8252) directly from your device, with tokens stored in your OS credential store. Mail runs over the native Gmail REST API v1 (`history.list` delta sync, Gmail labels, and send deduplication). Calendar runs over the native Google Calendar API v3 (`syncToken` delta sync, `RRULE` recurrence, Google Meet links, and native RSVP).

You can toggle `Gmail` and `Google Calendar` independently per account. An App Password fallback remains available for IMAP/SMTP mail, with optional one-click Google Calendar sign-in.

### Microsoft

Sign in with Microsoft uses desktop loopback PKCE OAuth2 without a client secret for personal Outlook.com (including Hotmail, Live, and MSN) and Microsoft 365 accounts. Mail and calendar run over the native Microsoft Graph REST API v1.0 (`messages/delta`, `events/delta`, Teams meeting links, Windows-to-IANA timezone mapping, and native RSVP).

You can toggle `Outlook Mail` and `Outlook Calendar` independently per account.

### IMAP, SMTP, and CalDAV

Pigeon connects to iCloud, Fastmail, Naver, Kakao/Daum, Yahoo, Zoho, Migadu, Purelymail, Proton Mail Bridge, and custom servers over IMAP, SMTP, and CalDAV. Accounts with CalDAV probe RFC 6638 `calendar-auto-schedule` and fall back to RFC 5546 and RFC 6047 iMIP invitation emails over SMTP when a server does not send scheduling mail itself. Mail-only accounts can also answer `.ics` invitations over SMTP.

| Provider | Sign-in method | Mail transport | Calendar transport |
|---|---|---|---|
| Gmail / Google Workspace | Sign in with Google (PKCE OAuth2) or App Password | Gmail REST API v1 (or `imap.gmail.com:993` / `smtp.gmail.com:465`) | Google Calendar API v3 |
| Outlook.com / Microsoft 365 | Sign in with Microsoft (PKCE OAuth2) | Microsoft Graph REST API v1.0 | Microsoft Graph REST API v1.0 |
| iCloud | App password at [account.apple.com](https://account.apple.com) | `imap.mail.me.com:993` / `smtp.mail.me.com:587` | `https://caldav.icloud.com/` |
| Fastmail | App password (Settings -> Privacy & Security) | `imap.fastmail.com:993` / `smtp.fastmail.com:465` | `https://caldav.fastmail.com/` |
| Naver | App password (2-Step Verification + IMAP enabled) | `imap.naver.com:993` / `smtp.naver.com:465` | None |
| Kakao / Daum | App password (2-Step Verification + IMAP enabled, use mail ID as username) | `imap.kakao.com` or `imap.daum.net:993` / `smtp.kakao.com` or `smtp.daum.net:465` | None |
| Yahoo | App password (Account Security) | `imap.mail.yahoo.com:993` / `smtp.mail.yahoo.com:465` | `https://caldav.calendar.yahoo.com/` |
| Zoho | App password at [accounts.zoho.com](https://accounts.zoho.com/home#security/app_password) | `imap.zoho.com:993` (`imappro.zoho.com` for custom domains) / `smtp.zoho.com:465` | None |
| Migadu | Mailbox password | `imap.migadu.com:993` / `smtp.migadu.com:465` | `https://cdav.migadu.com/` |
| Purelymail | App password (requires 2FA) | `imap.purelymail.com:993` / `smtp.purelymail.com:465` | `https://purelymail.com/webdav/` |
| Proton Mail | Proton Mail Bridge (`127.0.0.1`, SSL mode on port `1143`) | Local Bridge IMAP/SMTP | None |
| Custom server | Password or app password | Custom IMAP/SMTP (implicit TLS on all IMAP ports except `143` STARTTLS, and on SMTP `465` with STARTTLS on other ports) | Optional CalDAV URL |

Press `Cmd+Shift+A` to add another account at any time. In Settings -> Accounts you can sync, reconnect OAuth, update passwords, toggle Mail or Calendar, edit `Account name` and `Sender name`, or remove an account. Signatures have their own page.

## Sync, push, and storage

Each account runs an isolated background `AccountCoordinator`. Actions such as Mark Done, Archive, Move, or RSVP update SQLite immediately and queue in a persistent outbox so offline changes survive a restart and older server data does not replace them.

- Push wake-up: Pigeon keeps an IMAP `IDLE` connection open so new mail arrives right away. If that fails, it checks on a timer.
- Two-tier mail sync: Pigeon downloads full bodies offline for the newest `N` messages per account. Older messages sync headers and snippets first, and Pigeon downloads the rest when you open them.
- On-demand attachments: Attachments download when you preview or save them and cache as zstd-compressed files in `blobs/` indexed by SHA-256.
- MIME charset decoding: Full `encoding_rs` decoding handles `UTF-8`, `EUC-KR`/`CP949`, other CJK charsets, and `Windows-1252` across headers and bodies.
- Local storage and credential vaults: Data lives in `~/Library/Application Support/me.mingeon.pigeon/` on macOS, `%LOCALAPPDATA%\me.mingeon.pigeon\` on Windows, and `~/.local/share/me.mingeon.pigeon/` (`$XDG_DATA_HOME/me.mingeon.pigeon`) on Linux (`pim.sqlite3` in WAL mode, `blobs/`, `preferences.json`, `updates.json`, and optional `.env`). Passwords and OAuth tokens stay in the OS credential store (macOS Keychain, Windows Credential Manager, or Linux Secret Service) under `me.mingeon.pigeon.credentials`.

## Mail reader, privacy, and themes

HTML mail opens in a sandboxed `WKWebView` by default on macOS. JavaScript stays disabled, a strict Content Security Policy blocks active content and navigation, and no web storage persists between messages. Inline `<svg>` illustrations remain intact while scripts, forms, and tracking pixels are stripped. On Windows and Linux, messages render natively in GPUI from `EmailAst` because GPUI only embeds a platform web view on macOS.

Remote images (`src`, `srcset`, and CSS `url(...)`) stay blocked until you click Load Images for one message or Always Load for a sender. Pigeon fetches allowed images through its own proxy without cookies or a referrer and blocks private-network targets. Clickable links strip `utm_*` and analytics tracking parameters automatically.

Plain-text messages and the optional Simplified view (`Cmd+Shift+O`) render natively in GPUI from `EmailAst`. Each message header includes an expandable envelope view (`From`, `Reply-To`, `To`, `Cc`, `Bcc`, and full `Date`): the native reader header provides complete email addresses with per-address copy and compose menus, while full-page HTML conversation headers display selectable full `<email>` addresses. Multi-message conversations scroll smoothly from top to bottom and include Expand All and Collapse All controls. Expand All shows every message on one page. In the original view, a list above the page holds the messages of the conversation and opens to its full length with Show all messages.

In the conversation list, a click on the message count of a conversation shows its messages in place, with sender, time, and preview text. Selecting one opens that message in the reader.

Pigeon supports four appearance modes: `Light`, `Dark` (`#17171C`), `True Black` (`#000000`), and `System`. In `Dark` and `True Black`, messages with native dark CSS use their own styles. Pigeon recolors light-only mail for dark mode, automatically inverting dark monochrome transparent logos and icons to light ink while leaving photos, colored brand logos, and QR codes untouched. The `Original colors` toggle in the toolbar restores the untouched email in place without shifting layout.

## Workspace, windows, and calendar

Pigeon opens dedicated native windows for the Composer, Event Editor, Mail Conversation Viewer, Calendar Event Viewer, and Software Update so you can reference conversations, events, and release notes side by side. `New Mail` (`Cmd+N`) and `New Event` (`Cmd+Shift+N`) sit at the top of the sidebar above the `Mail / Calendar` switcher.

- Settings uses a two-pane layout with a left sidebar (`General`, `Accounts`, `Mail`, `Calendar`, `Notifications`, `Signatures`, `AI`, `Privacy`, `Shortcuts`, `Advanced`, plus `Developer` on alpha builds).
- **Optional AI assistant (`Settings -> AI`)**: Disabled by default. Turning on the master AI toggle in `Settings -> AI` unlocks optional thread summaries, natural-language search, and an in-app AI chat panel that requires explicit confirmation before performing any state-changing mail or calendar action. Pigeon supports Sign in with ChatGPT, Claude Code CLI, Google Antigravity (`agy` CLI), Anthropic API keys, OpenAI-compatible APIs (including local Ollama and LM Studio), and Google Gemini API keys. When AI is turned off, Pigeon makes zero AI network requests or CLI calls.
- **Settings -> Advanced & startup recovery**: `Settings -> Advanced` lets you view, edit, and clear Pigeon's managed `.env` overrides (`PIGEON_DATA_DIR`, OAuth client credentials, `TZ`, `RUST_LOG`, update feed URLs, and `PIGEON_MEMORY_VAULT`) directly in the app without opening a text editor. If startup fails because of a bad data path or a locked credential vault, launch `pigeon --settings` or `pigeon --settings=advanced` (or `pigeon --open-settings=advanced`) to open Settings directly in recovery mode without needing the mailbox or credential store.
- Command Palette (`Cmd+K`) matches English, Korean, and Hangul Choseong queries (such as `ㅋㄹㄷ`).
- My Day (`Cmd+Shift+D`) opens an agenda drawer next to your inbox.
- Desktop notifications appear as non-focusing bottom-right toasts and integrate with macOS Notification Center and the Dock unread badge. On Linux they go to the notification service of the desktop by default.
- Calendar offers `Day`, `Work Week`, `Week`, and `Month` views with continuous multi-day event spans, configurable work days and work hours, mini-calendar event dots, and Green/Amber/Red `RSVP` states.
- Signatures (in Settings -> Signatures) support both HTML and plain-text templates per account.

## Keyboard shortcuts

Single-key shortcuts stay active only when no text input, modal, palette, or composer has focus, so they never interfere with typing or Hangul IME composition.

The tables show the defaults. To change a shortcut, open Settings > Shortcuts, click its keys, and press the new ones. `Esc` cancels.

### Global

| Shortcut | Action |
|---|---|
| `Cmd+N` or `c` | New message |
| `Cmd+Shift+N` | New calendar event |
| `Cmd+K` | Open Command Palette |
| `Cmd+,` | Open Settings |
| `Cmd+Shift+A` | Add an account |
| `Cmd+1` / `Cmd+2` | Switch to Mail / Calendar |
| `Cmd+\` | Show or hide the sidebar |
| `Cmd+Shift+D` | Show or hide My Day |
| `Cmd+Shift+L` | Switch between Comfortable and Compact conversation list |
| `Cmd+Shift+T` | Switch between light and dark |
| `Cmd+F` or `/` | Search mail (prefix, Hangul substring, and `from:`, `subject:`, `before:`, `after:`, `in:`, `is:done`, `is:unread`, `has:attachment`, `has:invite` operators) |
| `Cmd+R` | Sync now |
| `Cmd+Z` | Undo the last mail or calendar action, restore a discarded draft, or cancel a held send |
| `Esc` | Close active overlay, search, or menu, cancel a calendar drag, or clear selection |
| `Cmd+0` | Bring back the main window |
| `Cmd+W` / `Cmd+H` | Hide Pigeon while keeping background sync running |
| `Cmd+Q` | Save open drafts, flush held sends, and quit |

### Mail

| Shortcut | Action |
|---|---|
| `j` / `Down`, `k` / `Up` | Next or previous conversation, or message of an expanded one |
| `Right` / `Left` | Expand or collapse a conversation in the list, and step into or out of its messages |
| `Shift+j` / `Shift+k`, `Cmd+Click`, `Shift+Click`, `Cmd+A` | Extend or toggle multi-conversation selection |
| `Enter` | Focus conversation list or resume selected draft |
| `e` or `Cmd+Shift+E` | Mark Done (archive) or reopen |
| `d` or `Cmd+Shift+I` | Cycle Active, Done, Active & Done, and All Mail views |
| `h` or `Cmd+Shift+H` | Snooze conversation |
| `p` / `s` / `m` / `u` | Pin, star, mute, or toggle read/unread |
| `v` or `Ctrl+Cmd+M` | Move conversation to folder |
| `!` or `Cmd+Shift+J` | Mark as Spam or Not Spam |
| `#`, `Backspace`, or `Cmd+Backspace` | Move to Trash |
| `Option+Cmd+Backspace` | Delete permanently (in Trash and Spam) |
| `r` / `a` / `f` | Reply, Reply All, or Forward |
| `Cmd+Shift+O` | Toggle original HTML and Simplified view |
| `x` or `Cmd+Option+X` | Show or hide quoted text |
| `Space` or `Cmd+Y` | Quick Look attachment |
| `Cmd+S` | Export raw `.eml` file |

### Composer

| Shortcut | Action |
|---|---|
| `Cmd+Enter` | Send message (subject to Undo Send hold in Settings) |
| `Cmd+B` / `Cmd+I` / `Cmd+Shift+X` / `Cmd+E` | Bold, italic, strikethrough, or inline code |
| `Cmd+Shift+K` | Insert link |
| `Cmd+Shift+7` / `Cmd+Shift+8` / `Cmd+Shift+.` | Numbered list, bulleted list, or quote |
| `Cmd+Shift+P` | Toggle Write and Preview |
| `Cmd+Shift+U` | Attach files (up to 25 MB total) |
| `Esc` | Close suggestions, save draft, and close composer |

### Calendar

| Shortcut | Action |
|---|---|
| `t` | Jump to today |
| `[` / `]` | Previous or next range |
| `1` / `2` / `3` / `4` | Day, Work Week, Week, or Month view |
| Double-click or drag on a day | Create event (15-minute snap, or 5-minute snap with `Option`) |
| Drag event or bottom edge | Reschedule or resize event |
| Click or right-click event | Open details, edit, join meeting link, RSVP, duplicate, or delete |

## Workspace layout

Pigeon is an eight-crate Cargo workspace built against published `gpui 0.3.0`. Six crates forbid `unsafe` code completely. `pigeon-ui` and `pigeon` allow `unsafe` only for macOS Objective-C FFI with `// SAFETY:` proofs on every block.

| Crate | Responsibility | `unsafe` policy |
|---|---|---|
| [`crates/pigeon`](crates/pigeon) | `pigeon` binary, startup bootstrap, menus, windows, Quick Look, notifications, power events | `deny` (`// SAFETY:`) |
| [`crates/pigeon-core`](crates/pigeon-core) | Pure domain models, MIME and `encoding_rs` decoding, HTML sanitization, `EmailAst`, iCal/iTIP, recurrence, JWZ threading | `forbid` |
| [`crates/pigeon-store`](crates/pigeon-store) | SQLite WAL store, FTS5 Hangul search, mail and calendar outboxes, zstd blob store, native OS credential vaults | `forbid` |
| [`crates/pigeon-connector`](crates/pigeon-connector) | Gmail REST API v1, Google Calendar API v3, Microsoft Graph v1.0, IMAP/SMTP/CalDAV, IMAP `IDLE` push, autodiscovery, image proxy, `AccountCoordinator` | `forbid` |
| [`crates/pigeon-ai`](crates/pigeon-ai) | Opt-in AI provider adapters (ChatGPT OAuth, Claude Code CLI, Antigravity CLI, Anthropic, OpenAI-compatible, Gemini), prompt-injection framing, and confirmed tool actions | `forbid` |
| [`crates/pigeon-ui`](crates/pigeon-ui) | Mail, Calendar, Composer, Settings (including AI and Advanced), and viewer GPUI views, `WKWebView` sandbox, keyboard shortcuts | `deny` (`// SAFETY:`) |
| [`crates/pigeon-updater`](crates/pigeon-updater) | Ed25519 signed multi-OS update verification, staged app/binary replacement, `pigeon-release-signer` CLI | `forbid` |
| [`crates/noon`](crates/noon) | Design tokens, GPUI component library, SVG icons, House-Rules UI linter, `storybook` example | `forbid` |

[`docs/02-connector-and-architecture.md`](docs/02-connector-and-architecture.md) covers internal data flow and storage details.

## Build, verify, and release

### Build from source

[`rust-toolchain.toml`](rust-toolchain.toml) pins `rustc 1.100.1` via [rustup](https://rustup.rs).

- **macOS**: macOS 14 or later and Xcode Command Line Tools (no Metal toolchain required because GPUI compiles shaders at launch).
- **Windows**: Visual Studio Build Tools (MSVC) and Windows SDK.
- **Linux (Wayland)**: `pkg-config`, `cmake`, `libxcb1-dev`, `libwayland-dev`, `libxkbcommon-dev`, `libxkbcommon-x11-dev`, `libfontconfig1-dev`, `libdbus-1-dev`, and `libvulkan-dev`.

```bash
git clone https://github.com/minge0n/pigeon.git
cd pigeon
cargo run --bin pigeon                    # run with your own accounts
cargo run --bin pigeon -- --demo          # run with local sample data and no network
cargo run --bin pigeon -- --settings      # open Settings directly (add =advanced for .env recovery)
```

### Verification and git hooks

Install the repository hooks once to enforce formatting, lints, Noon House-Rules, `spec-graph` validation, Conventional Commits 1.0.0 headers, and full pre-push verification (`.githooks/pre-commit`, `.githooks/commit-msg`, and `.githooks/pre-push`):

```bash
./scripts/install-git-hooks.sh
./scripts/check.sh               # full workspace gate (fmt, clippy, House-Rules, spec-graph, all tests)
./scripts/check.sh --pre-commit  # fast pre-commit gate without the full test run
cargo run --example storybook -p noon
```

[`ci.yml`](.github/workflows/ci.yml) runs `./scripts/check.sh` on every pull request and push to `main` with read-only permissions and no secrets. [`AGENTS.md`](AGENTS.md) documents workflow and verification rules for contributors and agents.

### Package releases

```bash
# macOS (.app bundle + styled UDZO .dmg)
./scripts/package-macos-app.sh
./scripts/package-macos-dmg.sh
open target/release/bundle/Pigeon.app

# Linux (Pigeon-<version>-linux-x86_64.tar.gz with Pigeon.desktop and pigeon.svg)
./scripts/package-linux-release.sh

# Windows (Pigeon-<version>-windows-x86_64.zip with pigeon.exe)
./scripts/package-windows-release.sh
```

`package-macos-app.sh` builds the release binary, assembles the app bundle from [`bundle/Info.plist`](bundle/Info.plist), signs it (`PIGEON_CODESIGN_IDENTITY`, a `Developer ID Application` certificate, an `Apple Development` certificate, or ad-hoc when `PIGEON_ALLOW_ADHOC_SIGN=1`), verifies the signature, and checks startup. `package-macos-dmg.sh` builds the styled headless UDZO disk image installer. `package-linux-release.sh` and `package-windows-release.sh` build stripped binaries with path-prefix remapping, verify embedded `PIGEON_RELEASE_META_V1` version and schema metadata, and create the archives consumed by the built-in updater.

### Release channels and auto-updater

Pigeon checks [GitHub Releases](https://github.com/minge0n/pigeon/releases) 15 seconds after launch and every 6 hours after that (configurable in Settings -> General, or manually via Pigeon -> Check for Updates), and shows available updates with scrollable release notes in a standalone Software Update window.

| Channel | Trigger and version format | Feed and asset storage |
|---|---|---|
| Stable | `v*` git tag (for example `v0.3.0` for Stable version `0.3.0`) | `releases/latest/download/latest.json` with `Pigeon-0.3.0-macos-aarch64.dmg`, `Pigeon-0.3.0-macos-aarch64.zip`, `Pigeon-0.3.0-linux-x86_64.tar.gz`, and `Pigeon-0.3.0-windows-x86_64.zip` |
| Alpha | Every verified push to `main` (for example `0.3.1-alpha.440`) | Rolling `alpha` prerelease hosts `latest.json` pointing to permanent `alpha-<version>` prereleases that keep all platform assets forever |

An update installs only after every check passes:

1. The version is strictly newer than the running build (except when switching from Alpha back to Stable in Settings).
2. The Ed25519 signature in `latest.json` matches the embedded public key (`DEFAULT_UPDATER_PUBLIC_KEY` in [`crates/pigeon-updater/src/updater.rs`](crates/pigeon-updater/src/updater.rs)).
3. The downloaded archive (`.zip` on macOS/Windows, `.tar.gz` or `.AppImage` on Linux) matches the signed byte size and SHA-256 hash.
4. On macOS, `codesign --verify --deep --strict` accepts the extracted app, its bundle identifier is trusted, and when the running app carries an Apple certificate signature, the replacement carries an Apple-issued certificate too.
5. On Windows and Linux, the staged binary's SHA-256 is pinned before install and re-verified immediately before swapping, symlinks are rejected, and embedded `PIGEON_RELEASE_META_V1` metadata matches the signed release version.
6. The replacement supports the SQLite schema version on disk (`PigeonMaxSchemaVersion` in `Info.plist` on macOS; embedded `PIGEON_RELEASE_META_V1` and Ed25519-signed `max_schema_signature` on Windows and Linux).

[`release.yml`](.github/workflows/release.yml) runs zero-secret `verify`, `verify-linux`, and `verify-windows` jobs first, builds macOS, Linux, and Windows release artifacts in isolated read-only jobs without signing secrets, then enters the `release` job to sign macOS with `Developer ID Application`, notarize with Apple `notarytool` (App Store Connect API Key), merge and Ed25519-sign all three platform artifacts into one unified `latest.json`, generate full-range categorized Conventional Commits release notes (`scripts/generate-release-notes.sh`), and publish.

To run the full release packaging pipeline locally on macOS, run `./scripts/package-update-release.sh` (set `PIGEON_RELEASE_CHANNEL=alpha` for an alpha build, and optionally `PIGEON_EXTRA_ARTIFACTS` to include prebuilt Linux/Windows archives in `latest.json`).

### Ship a fork

Generate an Ed25519 keypair and pass your own feed URLs and public key to the packaging script:

```bash
cargo run -p pigeon-updater --bin pigeon-release-signer -- keygen --out ~/my-updater.key
export PIGEON_UPDATER_SIGNING_KEY_FILE=~/my-updater.key
export PIGEON_UPDATER_PUBKEY="<public key printed by keygen>"
export PIGEON_UPDATE_FEED_URL="https://example.com/latest.json"
export PIGEON_ALPHA_UPDATE_FEED_URL="https://example.com/alpha/latest.json"
export PIGEON_RELEASE_DOWNLOAD_URL="https://example.com/downloads"
./scripts/package-update-release.sh
```

Add any custom `PIGEON_BUNDLE_ID` to `TRUSTED_BUNDLE_IDS` in [`crates/pigeon-core/src/app_identity.rs`](crates/pigeon-core/src/app_identity.rs).

## Environment variables

No environment variable is required to build or run Pigeon. Pigeon reads variables in priority order: process environment, `./.env`, and `$PIGEON_DATA_DIR/.env` (see [`.env.example`](.env.example)).

| Variable | Purpose |
|---|---|
| `PIGEON_DATA_DIR` | Override the default data folder (`~/Library/Application Support/me.mingeon.pigeon/` on macOS, `%LOCALAPPDATA%\me.mingeon.pigeon\` on Windows, `~/.local/share/me.mingeon.pigeon/` on Linux) |
| `PIGEON_MEMORY_VAULT` | Set to `1` to keep credentials in memory instead of the OS credential store |
| `PIGEON_QA_BACKGROUND` | Set to `1` (or pass `--qa-background`) to launch windows hidden without stealing focus |
| `PIGEON_QA_SCREENSHOT` | Set to `1` with `PIGEON_QA_BACKGROUND=1` to show windows on a secondary display without focus |
| `RUST_LOG` | Log filter (default: `info`) |
| `TZ` | Override display timezone (for example `Asia/Seoul`) |
| `PIGEON_UPDATE_FEED_URL` | Override the Stable `latest.json` HTTPS feed URL for local testing |
| `PIGEON_ALPHA_UPDATE_FEED_URL` | Override the Alpha `latest.json` HTTPS feed URL for local testing |
| `PIGEON_CURRENT_VERSION` | Override the running version reported to the updater for local testing |
| `PIGEON_GOOGLE_CLIENT_ID` | Optional compile-time Google Desktop OAuth client ID for source builds and forks |
| `PIGEON_GOOGLE_CLIENT_SECRET` | Optional compile-time Google Desktop OAuth client secret paired with `PIGEON_GOOGLE_CLIENT_ID` |
| `PIGEON_MICROSOFT_CLIENT_ID` | Optional Microsoft Entra ID Desktop public client ID (RFC 8252 loopback PKCE, no client secret) |
