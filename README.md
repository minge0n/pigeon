# Pigeon

Pigeon is a local-first mail and calendar app for macOS. It is written in Rust and draws its own interface with [GPUI](https://crates.io/crates/gpui).

- **Mail and calendar in one window**, with an agenda drawer called My Day.
- **An inbox you can finish.** A thread is Active or Done. Done means archived on your server, so other mail apps agree. There are no automatic categories.
- **Open protocols only.** Mail uses IMAP and SMTP. Calendars use CalDAV. Gmail, iCloud, Fastmail and other providers work with an app password.
- **Private by design.** Pigeon has no server and needs no API key. Your mail stays on your Mac and on your mail server.
- **Made for the keyboard**, with full support for Hangul input and Choseong search.

Pigeon is open source under the [MIT License](LICENSE). [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) credits the projects it builds on. Visit [pigeon.mingeon.me](https://pigeon.mingeon.me) or reach support at [pigeon@mingeon.me](mailto:pigeon@mingeon.me).

---

## Install

Download `Pigeon-<version>-macos-aarch64.dmg` from [Releases](https://github.com/minge0n/pigeon/releases), open it, and drag `Pigeon.app` to the Applications folder.

- Releases are for **Apple Silicon** (`arm64`) and need **macOS 14** or later. There is no download for Intel Macs.
- Releases also publish `Pigeon-<version>-macos-aarch64.zip` and `latest.json` for the built-in self-updater.
- The prerelease [`alpha`](https://github.com/minge0n/pigeon/releases/tag/alpha) is the newest build of `main`. See [Release channels](#release-channels).
- Any other release that is marked as a prerelease can have an ad-hoc signature, which macOS blocks when you download it. Build Pigeon from source instead.

After that, Pigeon [updates itself](#updates).

---

## Privacy

- **Direct connections.** Pigeon connects from your Mac to your own IMAP, SMTP and CalDAV servers over TLS. Nothing goes through a server of ours. The only other requests are the update check on GitHub and the remote images that you choose to load.
- **Local data.** Mail, events and settings are in `~/Library/Application Support/me.mingeon.pigeon/`. To use another folder, set `PIGEON_DATA_DIR`.
- **Passwords in the Keychain.** App passwords are only in the macOS Keychain, under the service `me.mingeon.pigeon.credentials`.
- **Remote images are blocked** until you allow them for a message or a sender. Pigeon then fetches them without cookies or a referrer.
- **No scripts in mail.** HTML mail opens in its original layout inside a sandboxed `WKWebView` with JavaScript off, a strict content security policy, and no stored data. In **Dark** (`#17171C`) and **True Black** (`#000000`) themes, Pigeon adapts light-only mail non-destructively while keeping an original-light toggle. Plain-text messages and the optional **Simplified** view (`Cmd+Shift+O`) render natively from `EmailAst`.

---

## Architecture

Pigeon is a Cargo workspace of seven crates. It uses the published `gpui` 0.3.0 without changes.

| Crate | What it does |
|---|---|
| [`pigeon`](crates/pigeon) | The `pigeon` program: startup, menus, windows, Quick Look, notifications, sleep and wake |
| [`pigeon-ui`](crates/pigeon-ui) | Mail, calendar, composer, onboarding and settings views, and the sandboxed web view |
| [`noon`](crates/noon) | The design system: tokens, icons, components, and a linter for its rules. A Rust port of [Noon](https://github.com/luvxxxu/noon) |
| [`pigeon-core`](crates/pigeon-core) | Domain models, MIME and HTML cleaning, threading, iCalendar, repeating events, invitations |
| [`pigeon-store`](crates/pigeon-store) | The SQLite database, full-text search, outbox, message files, and Keychain access |
| [`pigeon-connector`](crates/pigeon-connector) | IMAP, SMTP and CalDAV sync, account checks, and the remote image proxy |
| [`pigeon-updater`](crates/pigeon-updater) | Signed self-updates, and the `pigeon-release-signer` command |

The interface reads only the local database. Each account has a background task that syncs with its servers. An action such as Mark Done changes the local database at once and waits in an outbox until the server has it.

Five crates forbid `unsafe` code. `pigeon-ui` and `pigeon` allow it only in macOS bindings, where each block states why it is safe.

[`docs/02-connector-and-architecture.md`](docs/02-connector-and-architecture.md) has the details.

### Known limits in 0.0.1

- There is no Microsoft OAuth sign-in. Outlook.com, Hotmail, Live and MSN addresses cannot connect, and most Microsoft 365 accounts cannot either. Google (Gmail & Google Workspace) supports 1-click Desktop Loopback OAuth for Mail and Calendar, with App Password as a fallback.

---

## Build from source

You need macOS 14 or later, the Xcode command line tools, and [rustup](https://rustup.rs). [`rust-toolchain.toml`](rust-toolchain.toml) pins `rustc 1.100.1`, and rustup installs it on the first build. You do not need the Metal toolchain, because the shaders compile when the app starts.

```bash
git clone https://github.com/minge0n/pigeon.git
cd pigeon
cargo run --bin pigeon            # your own accounts
cargo run --bin pigeon -- --demo  # sample data, no network
```

macOS notifications need the packaged app.

### Package `Pigeon.app`

```bash
./scripts/package-macos-app.sh
open target/release/bundle/Pigeon.app
```

The script builds the release binary, assembles the app from [`bundle/Info.plist`](bundle/Info.plist), signs it, verifies the signature, and starts it once to check it. It signs with the first of these that exists:

1. The certificate in `PIGEON_CODESIGN_IDENTITY`: a name, a SHA-1, or `-` for an ad-hoc signature.
2. A `Developer ID Application` certificate in your Keychain. This also turns on the hardened runtime, which Apple requires for notarization.
3. An `Apple Development` certificate in your Keychain.
4. An ad-hoc signature, only if you set `PIGEON_ALLOW_ADHOC_SIGN=1`. Such a build runs on your own Mac.

The top of the script lists every variable. The app icon is `bundle/AppIcon.icns`. If you change `PigeonMark`, run `swift scripts/generate-macos-icon.swift`.

### Check your changes

```bash
./scripts/check.sh               # format, lints, design rules and all tests
./scripts/check.sh --pre-commit  # the same without the full test run
./scripts/install-git-hooks.sh   # run the fast check before each commit
cargo run --example storybook -p noon  # browse the components
```

[`ci.yml`](.github/workflows/ci.yml) runs `./scripts/check.sh` for every pull request and every push to `main`. [`AGENTS.md`](AGENTS.md) has the rules for contributors and coding agents.

---

## Updates

Pigeon looks for a new version on [GitHub Releases](https://github.com/minge0n/pigeon/releases) 15 seconds after launch and then every 6 hours. You can turn that off in **Settings → General**. To check now, choose **Pigeon → Check for Updates…**.

An update replaces the app only when it passes every check:

1. Its version is newer than the running one. The only exception is the [switch from Alpha to Stable](#release-channels).
2. Its Ed25519 signature matches the public key inside the running app.
3. The download has exactly the signed size and SHA-256.
4. `codesign --verify --deep --strict` accepts the new app, and the app is Pigeon by its bundle identifier.
5. If the running app has a certificate signature, Apple issued the certificate of the new one too.
6. It can open the mailbox on this Mac. A newer build can upgrade the mailbox to a format that an older release does not know.

The Ed25519 key authorizes a release, not the Apple team. The project can therefore move to another Apple Developer team, and installed copies still update.

Pigeon cannot replace itself when it runs from a disk image or a read-only folder. It links to the download page instead.

### Release channels

| Channel | Builds | Feed |
|---|---|---|
| **Stable** | Every `v*` tag, such as `0.0.2` | [`releases/latest`](https://github.com/minge0n/pigeon/releases/latest) |
| **Alpha** | Commits on `main` that passed every check, such as `0.0.2-alpha.150` | The prerelease [`alpha`](https://github.com/minge0n/pigeon/releases/tag/alpha), and the Stable feed |

An alpha version is the next patch version plus the number of commits: `0.0.1` < `0.0.2-alpha.150` < `0.0.2-alpha.151` < `0.0.2`. An alpha build follows Alpha and takes the highest version of both feeds, so it also gets each new Stable release. A Stable build follows Stable.

To change the channel, open **Settings → General → Update Channel**. Pigeon checks the new channel at once. An alpha build shows the badge `ALPHA` next to its version.

When you choose Stable in an alpha build, the button **Switch to Stable `<version>`** downloads, checks and installs the latest Stable release in one step, even when its version is lower. All other checks still apply. If the alpha build already upgraded your mailbox to a format that this Stable release cannot open, Pigeon says so and stays on the alpha build until a Stable release can.

### Publish a release

The public key is `DEFAULT_UPDATER_PUBLIC_KEY` in [`updater.rs`](crates/pigeon-updater/src/updater.rs). Its private key is never in this repository. The release machine keeps it in `~/.config/pigeon/updater-signing.key`, and GitHub Actions reads it from the secret `PIGEON_UPDATER_SIGNING_KEY`.

> **Keep a backup of the private key.** Without it, installed copies cannot accept another update. Never make a new key after the first release.

1. Raise `version` in the root `Cargo.toml` and commit.
2. Push a tag such as `v0.0.2`.

[`release.yml`](.github/workflows/release.yml) then tests, builds, signs, notarizes via the App Store Connect API Key (`APPLE_NOTARY_KEY_P8`, `APPLE_NOTARY_KEY_ID`, `APPLE_NOTARY_ISSUER_ID`), and publishes `Pigeon-<version>-macos-aarch64.dmg` (the primary macOS installer) alongside `Pigeon-<version>-macos-aarch64.zip` and `latest.json` (for the self-updater). Only a build with a `Developer ID Application` signature that Apple notarized becomes the latest release. Any other build becomes a prerelease, and installed copies are not offered it.

Nobody publishes an alpha by hand. On every push to `main`, [`release.yml`](.github/workflows/release.yml) first runs a zero-secret `verify` job (`./scripts/check.sh`) and then enters the GitHub protected `release` environment (restricted server-side to `main` and `v*` tags) to compile, sign, notarize, and publish using a non-destructive dual-layer layout: each alpha build gets its own permanent prerelease tagged `alpha-<version>` holding its `.dmg` and `.zip` alongside a categorized full-range changelog since the previous published release, and the rolling `alpha` prerelease updates only `latest.json` (pointing directly to the immutable `alpha-<version>` `.zip` archive) so historical alphas never disappear. [`ci.yml`](.github/workflows/ci.yml) runs with read-only permissions and zero secrets, so pull requests can never access signing or release secrets. It publishes nothing when a secret is missing, when Apple did not notarize the build, or when the prerelease already has the same or a newer version. When commits arrive faster than builds finish, GitHub skips intermediate builds, and the next published alpha automatically lists every commit in between.

To build the same files on your own Mac, run `./scripts/package-update-release.sh`. For an alpha build, set `PIGEON_RELEASE_CHANNEL=alpha`. The script stops when the private key does not belong to the public key in the app.

### Ship your own fork

Make your own key, and give the packaging scripts your own values:

```bash
cargo run -p pigeon-updater --bin pigeon-release-signer -- keygen --out ~/my-updater.key
export PIGEON_UPDATER_SIGNING_KEY_FILE=~/my-updater.key
export PIGEON_UPDATER_PUBKEY="<the public key that keygen printed>"
export PIGEON_UPDATE_FEED_URL="https://example.com/latest.json"
export PIGEON_ALPHA_UPDATE_FEED_URL="https://example.com/alpha/latest.json"
export PIGEON_RELEASE_DOWNLOAD_URL="https://example.com/downloads"
./scripts/package-update-release.sh
```

`PIGEON_BUNDLE_ID` changes the bundle identifier, the data folder and the Keychain service of one build. The updater accepts only the identifiers in `TRUSTED_BUNDLE_IDS` in [`app_identity.rs`](crates/pigeon-core/src/app_identity.rs), so add yours there. `PIGEON_TRUSTED_TEAM_IDS` limits later updates to the Apple teams that you list.

### Data from an earlier build

Earlier builds used another bundle identifier. On the first launch, Pigeon copies the old data folder to the new one and keeps the original as a backup. It copies each password when it first needs it, and macOS can ask you to allow that once per password. macOS also asks again for permission to send notifications.

---

## Configuration

You do not need any key or environment variable to build or run Pigeon. **Settings → General** (`Cmd+,`) has:

- **Software Update**: the update channel, and automatic checks.
- **Display**: appearance, thread list density, and what the inbox opens on.
- **Notifications**: see below.
- **Undo Send**: off, 5, 10, 20 or 30 seconds. The default is 10.

Pigeon also remembers the window position, the sidebar, closed folders, and My Day.

### Notifications

| Setting | What it does |
|---|---|
| **Mail Notifications** | New unread mail in your inbox, and snoozed mail that comes back. Muted conversations stay quiet |
| **Calendar Reminders** | Reminders for events. When it is off, alarms that come with an event stay silent too |
| **Default Reminder** | For events without an alarm of their own: none, at the time of the event, or 5, 10, 15, 30 or 60 minutes before |
| **Notification Sound** | For all of the above |
| **Unread count on the Dock icon** | Works on its own, also when notifications are off |

An event that has its own alarms (`VALARM`) reminds you at those times, and not at the default. Pigeon leaves alarms that send an email to your calendar server. A click on a notification opens that conversation or that event, wherever it is now.

These optional variables exist mostly for development:

| Key | Meaning |
|---|---|
| `PIGEON_DATA_DIR` | Folder for the database, blobs, `preferences.json`, and the second `.env` file. With `--demo`, only preferences are saved there |
| `PIGEON_MEMORY_VAULT` | `1` keeps app passwords in memory, not in the Keychain. You sign in again after each launch |
| `PIGEON_QA_BACKGROUND` | `1` (or the `--qa-background` flag) keeps every window hidden and never takes the focus. Use it for checks on a Mac that someone is using |
| `PIGEON_QA_SCREENSHOT` | `1` together with `PIGEON_QA_BACKGROUND` shows the windows on a secondary display, still without the focus. `scripts/capture-window-screenshot.sh` sets it. On a Mac with one display the windows stay hidden |
| `RUST_LOG` | Log filter. The default is `info` |
| `TZ` | Display time zone, such as `Asia/Seoul`. Read from the process environment only |
| `PIGEON_UPDATE_FEED_URL` | Another `https` address for the Stable `latest.json`, to test a release before you publish it |
| `PIGEON_ALPHA_UPDATE_FEED_URL` | The same for the Alpha `latest.json` |
| `PIGEON_CURRENT_VERSION` | The version that the updater takes for the running one, to test an update. Default: the version of `Pigeon.app` |
| `PIGEON_GOOGLE_CLIENT_ID` | Optional compile-time Google Desktop OAuth client ID for source builds and forks. Embedded into the binary at build time only; never committed to git or written to `Info.plist` |
| `PIGEON_GOOGLE_CLIENT_SECRET` | Optional compile-time Google Desktop OAuth client secret paired with `PIGEON_GOOGLE_CLIENT_ID`. Embedded into the binary at build time only; never committed to git or written to `Info.plist` |
| `PIGEON_MICROSOFT_CLIENT_ID` | Optional Microsoft Entra ID Desktop public client ID (RFC 8252 loopback PKCE, no client secret required) for Outlook.com / Hotmail / Live and Microsoft 365 via Microsoft Graph v1.0. Compiled in or read from `.env`; never committed to git or written to `Info.plist` |

Apps you open from Finder do not see the variables you export in your shell, so Pigeon also reads `.env` files. The first source that sets a key wins: the process environment, then `./.env`, then `$PIGEON_DATA_DIR/.env` (by default `~/Library/Application Support/me.mingeon.pigeon/.env`). [`.env.example`](.env.example) is a template.

---

## Connecting Accounts

When Pigeon has no account, it opens a small onboarding window:

1. Enter your email address. Pigeon knows the servers of the providers in the table below. For any other domain it asks DNS (`MX`, `SPF`, and `SRV` records) and goes straight to the service that hosts it, such as Google Workspace. If DNS does not say, choose the service or enter the servers yourself.
2. For Gmail and Google Workspace, choose **Sign in with Google**, which connects mail and calendar together, or **Use App Password instead**, which connects mail only.
3. For every other service, enter an **app password**. Pigeon signs in to IMAP, SMTP, and CalDAV before it saves anything, and names the server and the reason if one of them refuses.

To add more accounts later, press `Cmd+Shift+A`. In **Settings → Accounts** you can sync, edit, or remove an account, and write its signature. When a server rejects a saved password, choose **Update Password…**. When a Google sign-in expires, choose **Reconnect Google…**. A Gmail account with an app password can add its calendar with **Connect Google Calendar…**. Your local mail stays.

An app password is a separate password that you create for one app. Pigeon stores it in the macOS Keychain.

| Provider | Create the app password | IMAP | SMTP | CalDAV |
|---|---|---|---|---|
| **Gmail** | [myaccount.google.com/apppasswords](https://myaccount.google.com/apppasswords) (needs 2-Step Verification; spaces optional) | `imap.gmail.com` : `993` | `smtp.gmail.com` : `465` | Optional 1-click Desktop Loopback OAuth (`CalDAV v2` at `apidata.googleusercontent.com`) |
| **iCloud** | [account.apple.com](https://account.apple.com) | `imap.mail.me.com` : `993` | `smtp.mail.me.com` : `587` | `https://caldav.icloud.com/` |
| **Fastmail** | Settings → Privacy & Security | `imap.fastmail.com` : `993` | `smtp.fastmail.com` : `465` | `https://caldav.fastmail.com/` |
| **Naver** | Naver ID → Security → 2-Step Verification. Turn on IMAP in Naver Mail too | `imap.naver.com` : `993` | `smtp.naver.com` : `465` | None |
| **Kakao / Daum** | Kakao Account → Security → 2-Step Verification. Turn on IMAP in the mail settings too | `imap.kakao.com` / `imap.daum.net` : `993` | `smtp.kakao.com` / `smtp.daum.net` : `465` | None |
| **Yahoo** | Account Security | `imap.mail.yahoo.com` : `993` | `smtp.mail.yahoo.com` : `465` | `https://caldav.calendar.yahoo.com/` |
| **Zoho** | [accounts.zoho.com](https://accounts.zoho.com/home#security/app_password) | `imap.zoho.com` : `993` (own domain: `imappro.zoho.com`) | `smtp.zoho.com` : `465` (own domain: `smtppro.zoho.com`) | None |
| **Migadu** | Use the mailbox password | `imap.migadu.com` : `993` | `smtp.migadu.com` : `465` | `https://cdav.migadu.com/` |
| **Purelymail** | Only with two-factor authentication | `imap.purelymail.com` : `993` | `smtp.purelymail.com` : `465` | `https://purelymail.com/webdav/` |
| **Microsoft 365** | Only if your organization still allows password sign-in | `outlook.office365.com` : `993` | `smtp.office365.com` : `587` | None |
| **Other** | Depends on your provider | Your server | Your server | Your server, optional |

Notes:

- **Google (Gmail & Google Workspace)**: Sign in directly with **Sign in with Google** (local loopback PKCE OAuth2 — no backend server; tokens stay in the macOS Keychain) to connect Mail (`IMAP/SMTP XOAUTH2`) and Calendar (`CalDAV v2` at `https://apidata.googleusercontent.com/caldav/v2/<email>/user`) together, or use an **App Password** as a fallback (with optional 1-click Google Calendar OAuth or mail-only `.ics` RSVP).
- **Outlook.com, Hotmail, Live and MSN**: these addresses accept only Microsoft's own sign-in (OAuth), which Pigeon does not support. Pigeon says so when you type the address, before it asks for a password. Microsoft has also turned off password sign-in for most Microsoft 365 organizations.
- **Proton Mail**: it connects through Proton Mail Bridge on this Mac (`127.0.0.1`). Set the IMAP connection mode of Bridge to SSL, because Pigeon uses implicit TLS on port `1143`.
- **TLS**: IMAP uses implicit TLS on every port except `143`, which uses `STARTTLS`. SMTP uses implicit TLS on port `465` and `STARTTLS` on every other port.
- **Usernames**: Pigeon signs in with your email address. An iCloud+ custom domain needs your iCloud Mail address, and Kakao needs the mail ID alone. You can change the username in the server settings.
- **Archive-Backed `Done`**: Pressing `e` moves messages between `INBOX` and your RFC 6154 `\Archive` folder (Gmail: All Mail). If there is none, Pigeon creates `Archive`. It uses RFC 6851 `UID MOVE` + RFC 4315 `[COPYUID]`, and falls back to `UID COPY` + `\Deleted` + `UID EXPUNGE`. On a server without `UIDPLUS`, Pigeon marks the old copy as deleted and never expunges the folder.
- **Invitations without a calendar**: An account that only has mail can answer invitations too. Pigeon sends the `METHOD:REPLY` email to the organizer and keeps your answer on the invitation.
- **Dual-Path Calendar RSVP**: `CalDavConnector` probes `DAV:` `calendar-auto-schedule` (RFC 6638). When supported, accepting/declining an invite performs an `If-Match` CalDAV `PUT` only; when unsupported, Pigeon patches the CalDAV calendar resource **and** transmits a standards-compliant RFC 6047 `METHOD:REPLY` email to the `ORGANIZER` over SMTP. Guests of your own events are invited, updated and cancelled the same way: by the server when it schedules, by `METHOD:REQUEST` and `METHOD:CANCEL` email when it does not.

---

## Keyboard Shortcuts

The menu bar lists every command with its `Cmd` shortcut. The **Settings → Shortcuts** tab lists the keys for navigation, triage, writing, and the calendar. Single-key shortcuts work whenever no text field, palette, modal, or composer has the focus, so they never fire while you type or compose Hangul.

### Everywhere

| Shortcut | Action |
|---|---|
| `Cmd+N` or `c` | New message |
| `Cmd+Shift+N` | New calendar event |
| `Cmd+K` | Command Palette (English, Korean, or Choseong such as `ㅋㄹㄷ`) |
| `Cmd+,` | Settings |
| `Cmd+Shift+A` | Add an account |
| `Cmd+1` / `Cmd+2` | Mail / Calendar |
| `Cmd+\` | Show or hide the sidebar |
| `Cmd+Shift+D` | Show or hide **My Day** |
| `Cmd+Shift+L` | Compact or Ultra-Dense thread list |
| `Cmd+Shift+T` | Light or dark theme |
| `Cmd+F` or `/` | Search mail with prefix matching, Hangul substring matching, and operators (`from:`, `subject:`, `before:`, `after:`, `in:`, `is:done`, `is:unread`, `has:attachment`, `has:invite`). `in:trash` and `in:all` look in Trash too |
| `Cmd+R` | Sync now |
| `Cmd+Z` | Undo the last mail or calendar action, bring back a discarded draft, or cancel a send and reopen the message. In a text field: undo typing (`Cmd+Shift+Z` redoes it) |
| `Esc` | Close the open menu, overlay, composer, or search, cancel a calendar drag, or clear the selection |
| `Cmd+0` | Bring back the main window |
| `Cmd+W` / `Cmd+H` | Hide Pigeon. Mail keeps syncing |
| `Cmd+Q` | Save the open draft, send held messages, and quit. If a server does not answer, Pigeon says how many messages are unsent and keeps them for the next launch |

### Mail

| Shortcut | Action |
|---|---|
| `j` / `Down`, `k` / `Up` | Next or previous thread |
| `Shift+j` / `Shift+Down`, `Shift+k` / `Shift+Up` | Grow or shrink the selection. `Cmd+Click` picks single threads, `Shift+Click` picks a range, and `Cmd+A` picks all threads. The commands below then apply to every picked thread, with one undo |
| `Enter` | Move focus to the list. In Drafts: continue the draft |
| `e` or `Cmd+Shift+E` | **Mark Done** (archive), or reopen |
| `d` or `Cmd+Shift+I` | Cycle **Active → Done → Inline → All**. All also lists snoozed and sent mail, and mail in your own folders |
| `h` or `Cmd+Shift+H` | Snooze: later today, tomorrow, this weekend, next week, or any date and time |
| `p` / `s` / `m` / `u`, or `Cmd+Shift+P` / `S` / `M` / `U` | Pin / star / mute / read or unread |
| `v` or `Ctrl+Cmd+M` | Move to a folder. Type to find it. You can also drag threads onto a folder in the sidebar |
| `!` or `Cmd+Shift+J` | Mark as Spam. In Spam: Not Spam |
| `#`, `Backspace`, or `Cmd+Backspace` | Move to Trash |
| `Option+Cmd+Backspace` | Delete forever, in Trash and Spam. Pigeon asks first |
| `Cmd+Shift+Backspace` / `Option+Cmd+J` | Empty Trash / Empty Spam. Pigeon asks first |
| `r` or `Cmd+Shift+R` | Reply |
| `a` or `Cmd+Option+R` | Reply all |
| `f` or `Cmd+Shift+F` | Forward |
| `Cmd+Shift+O` | Switch between original HTML and Simplified text view |
| `x` or `Cmd+Option+X` | Show or hide the quoted text of the newest message, or of the one you opened last |
| `Space` or `Cmd+Y` | Quick Look the first attachment |
| `Cmd+S` | Export the raw message as an `.eml` file |

To copy a part of a message, drag over it. A double-click selects a word and a triple-click a paragraph. After a click in the text, `Cmd+A` selects the whole message. `Cmd+C` copies.

When a server cannot be reached, a bar at the bottom says **Outbox paused**, with the account, the reason, and the time of the next try. It goes away when your changes are sent.

Right-click a thread, a folder, a name, a link, a message header, or an attachment for more commands. They include **Mark All as Read**, **Copy Email Address**, **Save Attachment As…**, and **Export Message…** (the raw `.eml`).

Pigeon blocks remote images until you choose **Load Images** for one message or **Always Allow** for its sender.

### Composer

| Shortcut | Action |
|---|---|
| `Cmd+Enter` | Send. `Cmd+Z` takes the message back for as long as **Settings → General → Undo Send** says |
| `Cmd+B` / `Cmd+I` / `Cmd+Shift+X` / `Cmd+E` | Bold / italic / strikethrough / code |
| `Cmd+Shift+K` | Link |
| `Cmd+Shift+7` / `Cmd+Shift+8` / `Cmd+Shift+.` | Numbered list / bulleted list / quote |
| `Cmd+Shift+P` | Switch between **Write** and **Preview** |
| `Cmd+Shift+U` | Attach files, up to 25 MB in total. You can also drop or paste them |
| `Enter`, `Tab`, or `,` | Turn the typed address into a recipient. `Up` / `Down` choose a suggestion |
| `Backspace` | Remove the last recipient when the field is empty |
| `Tab` / `Shift+Tab` | Next or previous field. In a list: nest the item, or move it back out |
| `Esc` | Close the suggestions, then save the draft and close |

Pigeon saves the draft about 1.5 seconds after you stop typing. It also opens `mailto:` links from other apps. To use it for all of them, choose Pigeon as the default email app in Apple Mail → Settings → General.

### Calendar

| Shortcut | Action |
|---|---|
| `t` | Today |
| `[` / `]` | Previous / next range |
| `1` / `2` / `3` / `4` | Day / Work Week / Week / Month |
| Click or drag on a day | Create an event. Drags snap to `15m`, or to `5m` while you hold `Option` |
| Drag an event | Move it to another time or day. In Month view it keeps its time |
| Drag the bottom edge of an event | Make it longer or shorter |
| Click an event | Edit it, or reply to the invitation |
| Right-click an event | Edit, join the meeting, reply, duplicate, or delete |
| `Esc` during a drag | Leave the event where it was |
| `Cmd+Z` | Undo the last calendar change |

When you change, move, or delete a repeating event, Pigeon asks if you mean **this event only** or **all events in series**. It saves a change to one event as an RFC 5545 `RECURRENCE-ID` override, and a deletion as an `EXDATE`.
