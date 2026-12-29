# 02 — Connector and Architecture

This document describes what Pigeon 0.0.1 runs. Pigeon is a local-first mail and calendar app for macOS. It speaks only open protocols: IMAP and SMTP for mail, and CalDAV with iTIP/iMIP for calendars.

## 1. Principles

- **No server in between.** Pigeon connects from your Mac directly to your mail and calendar servers. There is no relay, no account with us, and no API key.
- **Direct OAuth for Google; app passwords for other providers and fallback.** Google (Gmail and Google Workspace) supports RFC 8252 desktop loopback PKCE OAuth2 with zero backend server for both Mail (`IMAP/SMTP XOAUTH2`) and Calendar (`CalDAV v2`), with App Password kept as a fallback. Other providers sign in with an app password.
- **The local database is the source for the UI.** Views read SQLite and never wait for the network.
- **`Done` is Archive.** A thread is **Active** while one of its messages is in `INBOX`. Marking it Done moves it to the Archive folder. There are no automatic categories.

## 2. Crates

```mermaid
flowchart TB
    app["gpui-mail (binary: pigeon)<br/>startup, menus, Quick Look, notifications"]
    ui["pigeon-ui<br/>mail, calendar, composer, settings"]
    noon["noon<br/>design tokens and components"]
    connector["pigeon-connector<br/>IMAP, SMTP, CalDAV, image proxy"]
    store["pigeon-store<br/>SQLite, blobs, Keychain"]
    core["pigeon-core<br/>MIME, threading, iCalendar, app identity"]
    updater["pigeon-updater<br/>signed updates"]

    app --> ui
    ui --> noon
    ui --> connector
    ui --> store
    ui --> updater
    connector --> store
    store --> core
```

`pigeon-core` does no network or database work. `pigeon-connector` and `pigeon-store` do not know about the UI. `pigeon-updater` stands alone.

## 3. Data flow

1. Each account has one `AccountCoordinator`, a Tokio task that owns its mail driver and its calendar driver.
2. The coordinator pulls changes, and the store writes them on one dedicated writer thread. Readers use a separate pool of read-only connections.
3. The coordinator then tells the UI which threads or events changed, and the views load those rows again.
4. An action in the UI, such as Mark Done, changes the local rows at once and adds an entry to an outbox table in the same transaction.
5. The coordinator sends outbox entries to the server. While an entry waits, also through a long time offline, a sync does not overwrite the local change.

## 4. Mail

| Topic | Behavior |
|---|---|
| Sync | Changes go both ways: reads, stars, moves and deletions from other devices arrive with the next sync. For each folder Pigeon remembers `UIDVALIDITY` and its position, and uses `QRESYNC` or `CONDSTORE` when the server has them. The store keeps one row per server copy, so a message in two folders is downloaded once |
| New mail | One open connection waits in `IDLE` on `INBOX`, and asks for the `STATUS` of the other folders at an interval. A server without `IDLE` is polled |
| Older mail | The first sync gets the newest 200 messages of each folder with their text. Pigeon then adds the headers of all older mail in the background, and downloads a message's text or attachment when you open it. A search also asks the server |
| Changed `UIDVALIDITY` | Pigeon drops the folder's old UIDs and matches the messages again, so no message is stored twice |
| Archive | The RFC 6154 `\Archive` folder, else `\All` (Gmail's All Mail), else a folder that Pigeon creates |
| Moves | RFC 6851 `UID MOVE` with the RFC 4315 `COPYUID` answer. Without `MOVE`: `UID COPY`, `\Deleted`, `UID EXPUNGE`. Without `UIDPLUS`, the old copy is only marked as deleted |
| Offline | While the server cannot be reached, the outbox waits and uses up no attempts. A change is undone only when the server refuses it 5 times, or refuses it for good. A pause that lasts shows as **Outbox paused** in the main window |
| Long lists | The thread list loads pages of 500 from the local index, away from the main thread, before you reach the end. At the end of what is on this Mac, it asks the servers for older mail |
| Threads | JWZ threading over `Message-ID`, `In-Reply-To` and `References`, across folders |
| Search | FTS5 full-text search with per-term prefix matching, overlapping Hangul character-pair indexing, and `from:`, `subject:`, `before:`, `after:`, `in:`, `is:done`, `is:unread`, `has:attachment`, `has:invite` operators. Trash is left out unless the search has `in:trash` or `in:all`. Pigeon checks every operator on what a server finds too, because servers only search the text and the addresses |
| Snooze | The time is stored with the thread. The coordinator wakes it on time without a server, and right after launch if the time passed while Pigeon was closed |
| Sending | A message waits in the outbox during Undo Send (0 to 30 seconds). Pigeon then sends it over SMTP and appends it to Sent, unless the server already did |
| TLS | IMAP uses implicit TLS, except on port `143`, which uses `STARTTLS`. SMTP uses implicit TLS on port `465` and `STARTTLS` on every other port |

## 5. Calendar

- Pigeon finds calendars through CalDAV discovery and syncs them with WebDAV sync tokens.
- It keeps each `.ics` file as the server sent it, and changes only the lines that an edit needs. Properties that it does not know survive.
- It expands `RRULE`, `RDATE` and `EXDATE` locally, in the time zone of the event.
- Every change to an existing event carries `If-Match`, so a change on another device is never overwritten without a conflict.
- To answer an invitation, Pigeon updates the event on the CalDAV server. If the server does not send scheduling mail itself (RFC 6638 `calendar-auto-schedule`), Pigeon also sends an RFC 6047 `METHOD:REPLY` mail to the organizer.
- On such a server, Pigeon also mails the guests of your own events. A new or changed event sends `METHOD:REQUEST`. A deleted event, a skipped occurrence or a removed guest sends `METHOD:CANCEL`. A guest's answer goes into the event on the server.
- An account without a calendar that you can edit answers by mail alone. Pigeon keeps the answer on this Mac and asks again when the organizer sends a newer `SEQUENCE`. Gmail and Google Workspace accounts can connect full two-way Google Calendar sync (`CalDAV v2` at `apidata.googleusercontent.com`) via optional 1-click Desktop Loopback PKCE OAuth2 (auto-refreshing Bearer tokens stored in the macOS Keychain), or stay mail-only and use `.ics` email RSVP.
- A calendar is read-only when the server does not grant write access (`current-user-privilege-set`), or when it holds no events (`supported-calendar-component-set`). Pigeon refuses a change there before it sends anything.

## 6. Reading mail safely

- HTML mail opens in its original layout by default inside one sandboxed `WKWebView` with JavaScript off, a strict content security policy, no persistent storage, and no navigation. It keeps the sender's styles and safe inline SVGs while stripping scripts, forms, and tracking pixels.
- In **Dark** (`#17171C`) and **True Black** (`#000000`) themes, messages that declare native dark styles (`@media (prefers-color-scheme: dark)` or `light-dark()`) use them directly; light-only mail is adapted non-destructively by mapping surfaces and text contrast without inverting images or brand colors, with an original-light toggle in the reader header.
- Plain-text (`text/plain`) messages and the optional **Simplified** text view (`Cmd+Shift+O`) render natively with GPUI from `EmailAst`.
- Remote images stay blocked until you allow them. Pigeon then fetches them itself, without cookies or a referrer, and refuses addresses inside private networks.

## 7. Around the windows

The code is in [`lifecycle.rs`](../crates/pigeon-ui/src/lifecycle.rs), [`notifications.rs`](../crates/pigeon-ui/src/notifications.rs), [`reminders.rs`](../crates/pigeon-ui/src/reminders.rs), [`external_urls.rs`](../crates/pigeon-ui/src/external_urls.rs) and [`alert_window.rs`](../crates/pigeon-ui/src/alert_window.rs).

- **Launch.** The store opens first. If it cannot open, a window says why, and nothing on disk changes. If the Keychain does not answer, Pigeon asks before it keeps passwords only in memory. Accounts start last, so that a snooze that is already due finds someone who listens.
- **Links.** `mailto:` links wait in a queue until the main window is open, also during onboarding. Pigeon reads them as RFC 6068 defines them.
- **Sync pace.** Accounts sync fastest while a Pigeon window is in front, slower behind other apps, and slowest in Low Power Mode and while the Mac goes to sleep.
- **Quit.** Pigeon sends held messages first. After 0.7 seconds it says what it waits for. If a server does not answer, it asks, and the messages stay in the outbox for the next launch.
- **Notifications.** One background task compares the mailbox with what it saw before. It gives new mail and ended snoozes to Notification Center, and sets the Dock badge in the same step. GPUI owns the only `UNUserNotificationCenterDelegate`, and reports clicks from there.
- **Notification visits.** A click that opens a viewer leaves the main window hidden, minimized or behind the other apps. [`visit.rs`](../crates/pigeon-ui/src/visit.rs) follows the windows used after the click, and the app from before the click comes back to the front before the last of them closes. AppKit would otherwise bring the main window forward. [`desktop.rs`](../crates/pigeon/src/desktop.rs) is the AppKit side, and stays off in background checks.
- **Windows and Linux.** [`platform_text.rs`](../crates/pigeon-ui/src/platform_text.rs) names the password store, the file manager, and the computer. `Kbd` in Noon writes each shortcut the way the system does. GPUI only places a web view into the windows of macOS, so HTML mail opens in the native reader elsewhere, and `preferences.json` keeps the choice for a Mac. Nothing brings a hidden app back there, so the main window closes, and Pigeon quits with its last window. GNOME draws no title bar for Wayland windows, so [`window_frame.rs`](../crates/pigeon-ui/src/window_frame.rs) does.
- **Reminders.** A plan of the next 31 days comes from the `VALARM` parts of each calendar file, or from the default reminder. Relative alarms count from the start or the end of an event. `ACTION:EMAIL` is the server's job. Pigeon announces each alarm once, also after a restart. It never changes the alarms in the file.

## 8. What is on disk

Everything is in `~/Library/Application Support/me.mingeon.pigeon/`:

| Item | Content |
|---|---|
| `pim.sqlite3` | Accounts, folders, threads, events, outboxes, and the FTS5 search index, in WAL mode |
| `blobs/` | Raw messages and calendar files, compressed with `zstd` and named by their SHA-256 |
| `preferences.json`, `updates.json` | Settings |
| `.env` | Optional developer settings |

Passwords are only in the macOS Keychain, under the service `me.mingeon.pigeon.credentials`.

An earlier build used another bundle identifier. On the first launch, Pigeon copies that build's data folder to the new one and keeps the original as a backup. It copies each password to the new Keychain service when it first needs it. The code is in [`app_identity.rs`](../crates/pigeon-core/src/app_identity.rs) and [`keychain.rs`](../crates/pigeon-store/src/keychain.rs).

## 9. Releases and updates

macOS releases ship `Pigeon-<version>-macos-aarch64.dmg` as the primary drag-to-Applications installer, alongside `Pigeon-<version>-macos-aarch64.zip` and `latest.json` for the built-in self-updater. CI notarizes both the `.app` and `.dmg` with Apple's `notarytool` using an App Store Connect API Key (`APPLE_NOTARY_KEY_P8`, `APPLE_NOTARY_KEY_ID`, `APPLE_NOTARY_ISSUER_ID`).

Pigeon follows the key-continuity model of Sparkle 2. The Ed25519 release key authorizes an update. The Apple certificate does not, so the project can move to another Apple team without stranding installed copies.

There are two channels:

- **Stable** reads `releases/latest/download/latest.json`, which only a notarized `v*` release can become.
- **Alpha** reads `releases/download/alpha/latest.json` and the Stable feed. It drops a manifest with a wrong signature and offers the highest version that this Mac can install. One broken feed does not hide the other.

A build follows the channel it came from until the user chooses another one in Settings. The choice is `update_channel` in `preferences.json`. A new choice drops what the old channel offered and checks again at once.

CI builds an alpha from each green commit on `main`. Its version is `<major>.<minor>.<patch + 1>-alpha.<number of commits>`, so it is higher than the last Stable release and lower than the next one. Each published alpha stores its `.dmg` and `.zip` permanently on an immutable `alpha-<version>` prerelease with a full-range Conventional Commits changelog covering every commit since the previous published release, while the rolling `alpha` prerelease hosts `latest.json` targeting that immutable `.zip` URL. The running version comes from `CFBundleShortVersionString`, because the program itself only knows the version in `Cargo.toml`.

An update replaces the app only when all of these are true:

1. Its version is greater than the running version. There is one exception: a prerelease build that follows Stable may go back to the latest Stable release.
2. The Ed25519 signature over the version, target, SHA-256 and size matches the public key in the running app.
3. The download has exactly the signed size and SHA-256.
4. `codesign --verify --deep --strict` accepts the new app, and its identifier is one that Pigeon trusts.
5. If the running app has a certificate signature, the new app has one that Apple issued. An ad-hoc signature is not enough, whatever team it claims.
6. If the running app pins Apple teams (`PIGEON_TRUSTED_TEAM_IDS` at build time), one of those teams signed the new app.
7. The new app can open the database on disk. Packaging writes `SCHEMA_VERSION` to `PigeonMaxSchemaVersion` in `Info.plist` (on macOS), into embedded release metadata in the binary (on Windows and Linux), and into `latest.json` as top-level `max_schema_version` plus per-artifact `max_schema_version` with an Ed25519 `max_schema_signature` (`schema_signing_payload`). A release without it counts as schema 3. The top-level `max_schema_version` in `latest.json` is an unsigned pre-download hint; the signed artifact `max_schema_signature` and the staged app metadata (`Info.plist` or embedded binary metadata) decide before install.

Pigeon checks points 4 to 6 again just before it swaps the app, and it puts the old app back if the swap fails. The code is in [`crates/pigeon-updater`](../crates/pigeon-updater/src).
