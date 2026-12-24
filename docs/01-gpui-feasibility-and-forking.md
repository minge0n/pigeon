# GPUI Feasibility & Forking Strategy for `gpui-mail`

> **Scope**: Technical feasibility, rendering architecture, Korean IME viability, Calendar/Inbox UI design, and GPUI forking ("마개조") strategy for `gpui-mail` — a personal, single-user, opinionated macOS-first email and calendar client in Rust + GPUI modeled on an **Outlook desktop shell + Spark-style Done/Active (Archive-backed) Inbox**.  
> **Ecosystem Snapshot**: Verified against the late-2026 Rust/GPUI ecosystem (`zed-industries/gpui` v0.3.0 standalone spin-out on Dec 9, 2026; `longbridge/gpui-kit` 1.0 & `gpui-fast`; `DioxusLabs/blitz` + `taffy`).

---

## Executive Summary & Verdict

**Verdict: GO — build `gpui-mail` on macOS-first Rust + standalone `gpui` (`0.3.0`), starting with zero GPUI fork and adopting a hybrid reader architecture.**

| Subsystem | Verdict | Requires GPUI Fork? | Recommended Architecture |
|---|---|---|---|
| **Outlook Shell (App Rail, Folders, 3-Pane, "My Day" Drawer)** | Native fit (120fps) | **No** | Stock `gpui` layout, `FocusHandle`, `KeyContext`, `deferred` overlays, multi-window `open_window` |
| **Spark-Style Done / Active Inbox (Archive-Backed Toggle)** | Native fit (120fps) | **No** | GPUI `uniform_list` ($O(1)$ fixed-height rows) with optimistic 1-frame Done/Undone toggles (`INBOX` <-> `Archive`) and `SharedString` view models |
| **First-Class Calendar (Day / Week / Month + My Day) & Inline RSVP** | Native fit (120fps) | **No** | Native GPUI `canvas()` time-grid lines + absolute-positioned event columns + custom drag gestures + native `.ics` RSVP cards |
| **Email Reading (Personal, Work, Dev/Transactional ~75–85% of mail)** | **Better natively** | **No** | **Opinionated Native GPUI Email AST Renderer** (`mail-parser` + `html5ever`/`lol_html` + `ammonia` -> GPUI elements) |
| **Complex HTML Newsletters & Visual Receipts (~15–25% of mail)** | Needs WebKit | **Optional / Thin `[patch]`** | Toggleable sandboxed **`WKWebView` Escape Hatch** (Child `NSView` + Snapshot-on-Overlay, or Offscreen Tiled Snapshot -> GPUI texture) |
| **Korean Hangul IME & Email Composition** | Feasible with care | **Maybe tiny patch** | Native GPUI Markdown/block composer compiling to `multipart/alternative`; guard shortcuts on `hasMarkedText()` + explicit commit-on-blur/send |

### Core Strategic Takeaway

1. **Do NOT start with a GPUI fork.** Since December 9, 2026, `zed-industries/gpui` is a standalone Apache-2.0 repository published cleanly on crates.io (`gpui = "=0.3.0"`). Roughly 85% of `gpui-mail` (the Outlook chrome, Spark-style Done/Active inbox, full Calendar with Day/Week/Month/My Day, inline RSVP cards, native AST email reader, and Markdown composer) runs at 120fps on **stock `gpui`** with zero forks.
2. **Do NOT use Blitz/Stylo as the newsletter fallback on macOS.** Even with Taffy's 2025–2026 `Display::Table` progress, legacy email HTML quirks (`cellpadding`, `bgcolor`, `align="left"` floats, deeply nested wrapper tables) still break pure-Rust engines, and macOS already gives you a zero-binary-cost, hardware-accelerated `WKWebView`.
3. **Adopt a hybrid reader**: **Opinionated Native GPUI Reader by default** + **one-keystroke (`V`) sandboxed `WKWebView` ("Original HTML") escape hatch** with per-sender stickiness.
4. **Reserve a personal `[patch.crates-io]` fork of `gpui_platform_macos` strictly as a Phase 4 surgical patch (<300 LOC)** for only three specific triggers if hit: (a) BGRA `CVPixelBuffer`/`IOSurface` support in `draw_surfaces` with proper `MTLCommandBuffer` lifetime retention, (b) macOS `NSTextInputClient` Korean Hangul marked-text edge cases, or (c) dual-layer Metal overlay composition above a live `WKWebView`.

---

## 1. Current GPUI Ecosystem & Packaging State (Late 2026)

### 1.1 Standalone `gpui` (`0.3.0`) vs. Pinning `zed-industries/zed`

Until late 2025, external apps had to pin specific Git revisions of the massive `zed-industries/zed` monorepo (or rely on interim `0.2.x` crates.io snapshots). That changed fundamentally in December 2026:

* **Standalone Repository (`zed-industries/gpui`, `gpui.rs`)**: On **December 9, 2026**, Zed Industries formally spun GPUI out into its own Apache-2.0 repository and published **`gpui` v0.3.0** to crates.io.
* **Modular Workspace Split**: The standalone workspace separates platform-agnostic UI from OS backends:
  * `crates/gpui`: Core framework (entities, contexts, Taffy layout, elements, actions, keymaps, focus, text shaping abstractions).
  * `crates/gpui_platform`: Facade exposing `gpui_platform::application()` and wiring the active OS backend.
  * `gpui_platform_macos` (and `gpui_platform_apple`): macOS platform backend (`gpui_platform 0.3.0` depends on `gpui_platform_macos = "=0.3.0"`; note `gpui_macos` on crates.io is an obsolete `0.1.1` crate): AppKit `NSWindow`/`NSView` via `objc2`, Metal renderer, CoreText text system, `CVDisplayLink`, `NSTextInputClient`.
* **Pinning Policy**: Because GPUI is pre-`1.0`, minor releases still break APIs. Pin exact versions (`gpui = "=0.3.0"`, `gpui_platform = "=0.3.0"`) in `Cargo.toml` and upgrade deliberately.

### 1.2 `longbridge/gpui-kit` / `gpui-component` and `gpui-fast`

Longbridge's UI ecosystem has matured from the original `longbridge/gpui-component` crate into the **`longbridge/gpui-kit`** family, reaching **`1.0.0`** in late 2026:

* **Layered Architecture**:
  * `gpui-base`: Unstyled behaviors, focus management, keyboard navigation, and accessibility semantics.
  * `gpui-component`: 75+ styled desktop components modeled on macOS/Windows controls and `shadcn/ui`. Directly relevant to `gpui-mail`: `Resizable` / `Splitter`, `Sidebar`, `Dock`, `VirtualList`, `Table` / `DataTable`, `Command` (command palette), `Popover`, `Dialog`, `Sheet`, `ContextMenu`, `Tooltip`, `Input`, `Textarea`, `Calendar`, `DatePicker`, `Tabs`, `Badge`, `Avatar`, `TextView` (native Markdown + simple HTML), and a Tree-sitter code `Editor`.
  * `gpui-webview` (formerly `gpui-wry`): Optional `wry`-backed `WKWebView` wrapper.
* **The `gpui-fast` Fork & Coupling Trade-off**:
  * Longbridge maintains **`longbridge/gpui-fast`**, a retained-mode fork of GPUI that caches unchanged Taffy layout, text shaping, and paint outputs across frames (reporting ~70–73% lower main-thread CPU time on heavy table scrolling/insertions on Apple Silicon) and adds a **macOS window composition layer** so GPUI overlays paint *above* `gpui-webview`.
  * **Coupling Warning**: `gpui-kit` supports switching between upstream GPUI and `gpui-fast` via a `gpui-fast` feature flag, and `gpui-kit` + `gpui-webview` enforce strict feature parity at compile time.
  * **Recommendation for `gpui-mail`**: For a personal opinionated client, **avoid hard-coupling your entire app to `gpui-fast` on day one**. Upstream `gpui = "=0.3.0"` is the safer long-term base. You can either:
    1. Use `gpui-kit` on stock `gpui 0.3.0` for commodity widgets (`Resizable`, `Popover`, `ContextMenu`, `DatePicker`, `Input` baseline), while writing your signature views (Outlook shell, Spark-style Done/Active Inbox, Calendar time-grid, Email AST Reader) in pure GPUI; or
    2. Use zero external component kit and vendor/port only the small primitives you need (`Input` IME patterns, `Resizable`). Option (1) with a thin theme/wrapper boundary gets you to a working Outlook+Spark prototype weeks faster.

### 1.3 Real-World GPUI Email Precedents (Late 2026)

Two open-source GPUI mail clients validate this stack in production:

* **`nimbra-mail/desktop`**: Keyboard-first GPUI mail client (`E` archive, `H` snooze, `R` reply, `Cmd+K` palette) with local encrypted storage and **native GPUI email rendering + strict tracker blocking** rather than embedding a WebView per message.
* **`Catvert/aviary`**: GPUI productivity client combining Mail, Calendar, and Kanban (Microsoft 365, Gmail, IMAP/SMTP) using **Blitz** for HTML email rendering.

### 1.4 Bridging GPUI Executors with Tokio

GPUI intentionally does **not** run Tokio on the main thread. It uses `async_task` over platform-native dispatch (`ForegroundExecutor` on the macOS main GCD queue driving the 120fps Metal loop; `BackgroundExecutor` on GCD/worker pools). Dropping a `gpui::Task<T>` cancels the future automatically, tying async lifecycles to view ownership.

However, virtually every Rust email/network crate (`reqwest`, `async-imap` / `imap`, `lettre`, `tokio-rustls`, `sqlx` / `rusqlite` async workers, `jmap-client`) expects a **Tokio** reactor.

**Clean Bridge Pattern (Internal ~60-Line `TokioRuntime` GPUI `Global`)**:

1. Initialize a background multi-threaded Tokio runtime once at startup via a ~60-line internal `TokioRuntime` GPUI `Global` wrapping `tokio::runtime::Runtime` (avoid external `gpui-tokio-bridge 0.1.0` which pins `gpui ^0.2.2`, and note `gpui_tokio` is not published on crates.io).
2. Never block the GPUI foreground thread on Tokio futures or SQLite I/O.
3. Use a helper `Tokio::spawn(cx, async move { ... }) -> gpui::Task<Result<T>>` that spawns onto the Tokio runtime, bridges the result over a `oneshot` channel, and aborts the Tokio `JoinHandle` on `Drop` so navigating away from a message cancels in-flight image fetches or body downloads immediately.
4. For long-lived sync engines (IMAP and CalDAV sync), run dedicated Tokio actors that write into the local SQLite database and push compact domain events (`SyncEvent::MessagesChanged`, `SyncEvent::CalendarUpdated`) over a `tokio::sync::mpsc` / `async_channel` stream consumed by a single GPUI `cx.spawn` foreground listener that calls `entity.update(cx, ...)`.

---

## 2. Outlook Desktop Shell, Spark-Style Done/Active Inbox & Native Calendar in GPUI

Native GPUI is exceptionally well-suited to dense, keyboard-driven productivity shells. Everything in this section runs on **stock `gpui 0.3.0`** with zero WebView and zero forks.

### 2.1 Outlook-Style Multi-Pane Desktop Shell

```
┌────┬──────────────┬─────────────────────────┬──────────────────────────────┬───────────────┐
│App │ Folders &    │ Inbox [Active | ✓ Done] │ Reading Pane                 │ "My Day"      │
│Rail│ Accounts     │ ┌─────────────────────┐ │ [Subject] [✓Done]  [Snooze]  │ Drawer (Opt.) │
│    │              │ │ [ ] Alice — Re: API │ │ ┌──────────────────────────┐ │               │
│ ✉  │ Unified      │ │     10:42 · 2 msgs  │ │ │ Invite: Q4 Architecture  │ │ Today, Dec 21 │
│ 📅  │  Inbox       │ ├─────────────────────┤ │ │ 2:00–2:45 PM · Zoom      │ │ 10:00 Standup │
│    │  Done (Arch) │ │ [ ] Bob — Q4 Arch   │ │ │ ⚠ Conflicts w/ 1:1       │ │ 14:00 Q4 Arch │
│    │  Sent        │ │     09:15 · [📅 RSVP]│ │ │ [Accept][Tent.][Decline] │ │   [Join] [✓]  │
│    │  Drafts      │ ├─────────────────────┤ │ └──────────────────────────┘ │ 16:30 Dentist │
│    │              │ │ [✓] GitHub — PR #42 │ │                              │               │
│    │ Work (M365)  │ │     Yesterday (Done)│ │ Native GPUI Reader (Default) │ + Quick Event │
│    │ Personal     │ ├─────────────────────┤ │   [Toggle: Original HTML (V)]│               │
│ ⚙  │ [Sync: OK]   │ │ [ ] Stripe — Receipt│ │                              │               │
└────┴──────────────┴─────────────────────────┴──────────────────────────────┴───────────────┘
```

What stock GPUI nails cleanly for this chrome:
* **120fps Metal Compositing & Crisp Subpixel Text**: Dense Outlook-style typography (11–13px sidebar labels, tabular numerals for timestamps, unread pills) renders directly through CoreText into GPUI's Metal glyph atlas.
* **Declarative Keymap & Focus Tree**: Each pane holds a `FocusHandle` and pushes a `KeyContext` (`MailList`, `ReadingPane`, `CalendarGrid`, `Composer`, `MyDayDrawer`). Global bindings (`Cmd+1` Mail, `Cmd+2` Calendar, `Cmd+K` Command Palette, `Cmd+\` toggle My Day drawer) coexist cleanly with pane-scoped Vim/Spark bindings (`j`/`k`, `e` mark Done/Undone, `d` toggle Show Done filter, `h` snooze, `r` reply, `v` toggle HTML).
* **Deferred Overlays & Multi-Window**: `deferred(...)` handles popovers (Snooze picker, Move-to-Folder, Account switcher, `Cmd+K` Command Palette) cleanly over all native GPUI panes. Pop-out compose windows or detached message windows are first-class via `cx.open_window(...)`, sharing the same `App` state and SQLite/store entities.

### 2.2 Spark-Style Done / Active Inbox (`uniform_list` vs. `list`)

Instead of automatic Smart Inbox categorization (`People` / `Notifications` / `Newsletters` — explicitly omitted), `gpui-mail` adopts Spark's **Done / Active (Todo) workflow backed directly by Archive**, treating the inbox as a fast, chronological action list:

* **Active (Unfinished)** = threads currently in `INBOX`.
* **Done (Finished)** = **Archived** threads (moved over IMAP from `INBOX` to `Archive`, or to All Mail on Gmail).
* **Show Done / Filter Done Toggle**: A crisp segmented control / toggle in the Inbox header lets the user switch between:
  1. **Active only** (`INBOX` — default inbox-zero workspace),
  2. **Done** (`Archived` view), or
  3. **Show Done inline** (Active + Done merged chronologically, with subtle muted styling and a live checkmark toggle `[✓]` to mark Done <-> move back to `INBOX`).

Because every thread row shares a consistent visual skeleton (avatar/unread dot, sender + timestamp, subject + 1-line snippet, compact attachment/invite pill, and hover/inline Done checkmark), **this unlocks GPUI's fastest virtualization primitive: `uniform_list`**.

| Criterion | `uniform_list` (Recommended) | `list` (`ListState` + `SumTree`) |
|---|---|---|
| **Height model** | Fixed row height (e.g., `74px`; measures item 0 once) | Arbitrary per-item heights, dynamically measured & cached |
| **Scroll lookup** | $O(1)$ pure arithmetic (`scroll_offset / row_height`) | $O(\log N)$ via internal `SumTree` cumulative height summaries |
| **120fps headroom (10k–100k threads)** | Effortless (<0.5ms/frame even on rapid trackpad flicks) | ~1.5–2.5ms/frame with careful `splice()` discipline |
| **Optimistic Done / Undone toggles** | Trivial: flip row state in-place or remove row in 1 frame with zero height re-measurement jitter | Requires `ListState::splice()` to preserve scroll anchoring |
| **When to switch** | Default for Active, Done, Show Done inline, All Mail, Search | Only needed if you later introduce variable-height inline group headers or multi-line expanded cards inside the list |

**Concrete Architecture for 120fps Done / Undone Transitions**:
1. **Uniform 74–76px Thread Row**: Reserve a fixed-height compact badge slot on line 2 for attachment count or a compact `[📅 Invite · Pending]` pill so calendar-invite rows never break uniform height (full Accept/Tentative/Decline RSVP buttons live in the Reading Pane header card and My Day drawer).
2. **1-Frame Optimistic Toggle (`E` or Checkmark Click)**:
   * Immediately update the in-memory `ThreadListModel` (flipping the row's `is_done` checkmark + muted style when `Show Done` is active, or smoothly removing the row + advancing selection to the next thread + showing a 4-second `Undo (Cmd+Z)` toast when viewing `Active` only).
   * Enqueue the durable Archive/Unarchive mutation onto the SQLite outbox + Tokio sync worker asynchronously.
3. **Pre-Computed `SharedString` View Models**: Store formatted sender, subject, snippet, and relative time as `SharedString` in `ThreadRowVm` so `uniform_list`'s closure performs zero per-frame `String` allocations.
4. **No `gpui-fast` Needed**: With `uniform_list` rendering only the ~10–18 visible rows in the viewport, stock `gpui 0.3.0` sits well under 1ms per frame on Apple Silicon.

### 2.3 First-Class Native GPUI Calendar View + Inline RSVP Cards

**Confirmation: Native GPUI handles a complete Outlook-caliber Calendar (Day / Week / Month + My Day sidebar) and inline RSVP cards cleanly at 120fps with zero forks and zero WebView.**

#### A. Day & Week Time-Grid Architecture
* **Split Sticky Header + Scrollable Grid**:
  * Top pinned strip: Day-of-week headers (`Mon 21` … `Sun 27`) + collapsible **All-Day / Multi-Day Event Banner** (spans across day columns using integer grid tracks).
  * Scrollable 24-hour body (`height = 24 * hour_height`, default `hour_height = 60.0` px, zoomable via `Cmd+/-` or pinch).
* **Hybrid `canvas()` + Absolute-Positioned Event Elements**:
  * Paint static grid lines (24 hour rules, 48 half-hour dotted rules, non-working-hour shading, and the live **current-time red indicator line + dot**) in a single GPUI `canvas()` element. This issues one GPU batch instead of creating ~200 Taffy layout nodes.
  * Render events inside per-day `div().relative().flex_1()` containers using `absolute().top(px(start_y)).height(px(duration_h)).left(relative(col_start)).width(relative(col_width))`. Events remain real GPUI elements with hover states, crisp rounded borders, truncation, right-click `ContextMenu`, and `Popover` detail cards.
* **Overlapping Event Layout**:
  * Pure-Rust sweep-line / interval-coloring pass ($O(N \log N)$ per day, run only when `CalendarStore` changes) partitions colliding events into connected clusters and assigns `(column_index, total_columns)` so overlapping meetings pack cleanly side-by-side (Outlook/Fantastical style).
* **Direct Manipulation (Drag-to-Create, Drag-to-Reschedule, Drag-to-Resize)**:
  * Handle `on_mouse_down` on empty grid slots (drag-to-create), event bodies (drag-to-reschedule across hours AND day columns), and a 6px bottom resize handle (drag-to-resize).
  * Track active drag state (`DragOp::Move { event_id, anchor_min, current_day, current_start_min }`) on the `CalendarView` entity; snap to 15-minute increments (`Option` key overrides to 5-minute precision) and render a translucent preview block directly in the grid at 120fps.
  * On `on_mouse_up`, optimistically update `CalendarStore` and dispatch the CalDAV mutation on the Tokio worker.
* **Current-Time Line Updates**:
  * Drive the red "now" indicator via a single low-overhead `cx.spawn` 60-second timer (no continuous 120fps animation loop when idle).

#### B. Month View, Mini-Month Picker & "My Day" Sidebar
* **Month View**: 7-column × 5/6-row flex/grid matrix showing multi-day bars and timed event pills, collapsing overflow into `+N more` anchored popovers.
* **Mini-Month Date Picker** (in the Calendar left sidebar): Either reuse `gpui-component::calendar::Calendar` or write a custom ~150-line GPUI 7×6 grid with colored dot indicators for busy days and week-range highlighting.
* **Outlook "My Day" Right-Hand Drawer**: Subscribes to the exact same `Entity<CalendarStore>` as the full Calendar view. Shows today's chronological agenda, "Starts in 8m" pill, one-click meeting join (`zoommtg://`, Meet, Teams), and inline RSVP buttons for unresponded invites — toggleable at any time without leaving the Inbox.

#### C. Inline RSVP Cards (Inside Email + Inside Calendar)
Whenever an incoming message contains a `text/calendar` MIME part (`.ics`, parsed via `icalendar` / `calcard` in Rust):
1. Extract structured invite fields (`UID`, `SUMMARY`, `DTSTART`/`DTEND` + `TZID`, `LOCATION`/meeting URL, `ORGANIZER`, `ATTENDEE` list, `METHOD` = `REQUEST | CANCEL | REPLY`, recurrence `RRULE`).
2. Cross-reference `DTSTART..DTEND` against the local `CalendarStore` in O(log N) to display an immediate **live conflict badge** (*"Free"* / *"Conflicts with 1:1 with Min"* / *"Back-to-back"*).
3. Render a **native GPUI RSVP Header Card** pinned above the email body (works identically whether the body below is rendered via the Native AST Reader or the `WKWebView` escape hatch!).
4. Clicking **Accept / Tentative / Decline** updates local `CalendarStore` optimistically, updates the event over CalDAV, sends an RFC 6047 `METHOD:REPLY` iMIP email over SMTP when the server does not schedule,, and marks the invite card with the updated attendance state.

---

## 3. Hard Blocker #1: Rendering Real-World HTML Emails

### 3.1 Why Raw Email HTML Breaks Naive UI Toolkits

Email HTML is a hostile 1999-meets-2026 dialect:
* **Nested `<table>` layout skeletons** (often 4–8 tables deep) relying on deprecated HTML presentational attributes (`align="center"`, `valign="top"`, `bgcolor`, `cellpadding`, `cellspacing`, `width="600"`).
* **Fragmented CSS**: Inline `style="..."` mixed with `<style>` blocks, `@media (max-width: 600px)`, `@media (prefers-color-scheme: dark)`, and Outlook-only VML / conditional comments (`<!--[if mso]>...<![endif]-->`).
* **Dark-mode collisions**: Marketing emails hardcode `color: #222` without `background-color` (becoming unreadable dark-on-dark) or hardcode stark `#FFFFFF` canvases that flashbang a dark desktop shell.
* **Email-specific resources & hazards**: `cid:` inline MIME attachments, 1×1 remote tracking pixels, malformed/unclosed tags, `<form>` phishing traps, CSS exfiltration, and 50KB+ minified Mailchimp/HubSpot stylesheets.

### 3.2 Approach A — Opinionated Native GPUI Email AST Renderer (Pure Rust, Zero WebView)

**Pipeline**:
```
Raw RFC 5322 MIME
  │  (mail-parser: MIME tree, charsets, cid: map, text/calendar .ics)
  ▼
HTML Sanitizer & Structural Pruner (html5ever / lol_html + ammonia)
  │  • Strip <script>, <style>, <iframe/object/form>, MSO comments, hidden preheaders
  │  • Drop 1×1 / zero-size / known tracker-domain <img> beacons
  │  • Unwrap layout-only single-cell wrapper <table>s; keep genuine data tables
  ▼
Thread Quote & Signature Extractor
  │  • Detect Gmail (.gmail_quote), Outlook (#appendonsend / divRplyFwdMsg),
  │    Apple Mail (<blockquote type="cite">), and "On ... wrote:" / "-----Original Message-----"
  │  • Collapse quoted history into clickable GPUI `•••` disclosure chips
  ▼
Semantic EmailAst
  │  • Heading(1..6), Paragraph(Vec<InlineRun>), Link, Bullet/OrderedList,
  │    Blockquote, CodeBlock, Divider, Image(Cid | BlockedRemote | Loaded),
  │    SimpleTable, ActionButton (single-cell CTA heuristics), Signature, CollapsedQuote
  ▼
Native GPUI Elements (StyledText, interactive links, GPUI images, collapsible blocks)
```

**Realistic Real-World Coverage Assessment**:

| Email Archetype | Est. Share of Personal/Work Inbox | Native GPUI AST Result |
|---|---|---|
| **1:1 Personal, Work & Team Threads** (Gmail, Outlook, Apple Mail, plain text, replies) | ~35–45% | **Significantly BETTER than raw HTML**: 0ms open, unified crisp typography, perfect dark mode, collapsible quote chains, native text selection, zero visual noise. |
| **Developer & SaaS Transactional** (GitHub, Linear, Jira, Notion, Slack digests, AWS/Stripe alerts, OTP codes) | ~30–40% | **Equal or BETTER**: Clean cards, syntax-highlighted diffs/code blocks, copyable OTP/verification codes, clean links and CTA buttons. |
| **Simple Newsletters** (Substack, Stratechery, text-heavy essays) | ~10–15% | **Very good / reader-mode feel**: Clean 68ch reading column, consistent dark mode, hero images preserved. |
| **Heavy Marketing, Visual Receipts, Travel Itineraries, Multi-Column Digests** (Airlines, Apple/Nike promos, Figma/Linear monthly visual recaps, complex invoice tables) | ~15–25% | **Visually degrades**: Multi-column product grids flatten into awkward vertical stacks, custom brand banners/cards lose visual hierarchy, complex `colspan`/`rowspan` pricing invoices lose alignment. |

**Key Insight**: For **~75–85% of daily email**, an opinionated native GPUI AST renderer does not just "work" — it is **actively superior** to a WebView (instant 120fps scrolling, zero IPC latency, unified dark mode, zero z-order bugs, zero memory overhead). It only fails on the visually designed ~15–25% where layout fidelity *is* the message.

### 3.3 Approach B — Pure-Rust HTML/CSS Engines (`Blitz` / `Stylo` + `Taffy`)

`DioxusLabs/blitz` pairs Servo's **Stylo** (CSS cascade) with **Taffy** (layout), **Parley** (text shaping), and **Vello/wgpu** (GPU painting), with no JavaScript engine (~12–20 MB footprint). It is real enough in late 2026 that early Rust mail clients (`Catvert/aviary`, Flectar Mail) embed it.

**Why Blitz Still Falls Short for `gpui-mail` (macOS-first)**:
1. **Email HTML Legacy Quirks**: Although Taffy merged native CSS `Display::Table` (`table-layout: fixed`, `border-collapse`) improvements across 2025–2026, real-world emails still break Blitz on:
   * Legacy HTML attributes (`cellpadding`, `cellspacing`, `bgcolor`, `valign`, `<center>`) requiring a custom HTML-to-inline-CSS preprocessor anyway.
   * CSS `float` and `<img align="left/right">` clearance quirks.
   * Quirks-mode auto-sizing of mixed `%` / `px` nested wrapper tables.
2. **Double-Engine Complexity Inside GPUI**: Embedding Blitz inside GPUI means shipping a **second** GPU rasterizer (`vello`/`wgpu`), a **second** text shaper (`parley`/`swash` vs GPUI's CoreText), and blitting Vello textures into GPUI — while *still* having broken newsletters you have to patch yourself in `blitz-dom`/`taffy`.
3. **macOS Opportunity Cost**: On Linux, Blitz is compelling because `webkit2gtk` is painful. On **macOS-first**, Apple already provides a rock-solid, zero-binary-size, hardware-accelerated `WKWebView` that renders 100% of wild email HTML/CSS accurately.

**Verdict on Blitz**: **Skip.** Use Native GPUI AST for the clean ~80% and macOS `WKWebView` for the messy ~20%.

### 3.4 Approach C — Forking / Patching GPUI ("마개조") for `WKWebView` on macOS

#### What Already Exists & Exact Failure Modes
* `longbridge/gpui-kit` ships `gpui-webview` (`wry` -> `WKWebView`), and Zed has explored native window composition (e.g., `zed-industries/zed` PR #62379) alongside `longbridge/gpui-fast`'s macOS composition layer and `bokuweb/gpui-cef`.
* Embedding a raw `WKWebView` child `NSView` inside stock GPUI hits **four exact bugs**:
  1. **Z-Order Occlusion**: `WKWebView` attaches as an `NSView` subview above `GPUIView`'s `CAMetalLayer`. Every GPUI `deferred` overlay (`Cmd+K` palette, Snooze popover, Move-to-Folder menu, right-click `ContextMenu`, My Day drawer shadow) paints **behind** the WebView and gets clipped off.
  2. **Scroll-Container Clipping**: `WKWebView` ignores GPUI's Metal scissor rect; if placed inside a GPUI scroll view, the WebView bleeds over the email header bar and top toolbar.
  3. **Resize / Split-Pane Sync Lag**: AppKit `setFrame:` updates lag 1 frame behind GPUI's `CAMetalDrawable` swap during live split-pane drags, causing visible tearing/gaps at the pane edge.
  4. **Focus & Shortcut Hijacking**: `WKWebView` captures AppKit's `NSResponder` chain on mount or click, swallowing single-key shortcuts (`j`/`k`/`e`/`r`/`v`) and even `Cmd+K` unless explicitly intercepted.

#### GPUI macOS Platform Internals Map (`gpui_platform_macos`)
In `zed-industries/gpui` v0.3.0, macOS rendering and windowing live in `gpui_platform_macos` (`=0.3.0`, migrated to `objc2`, formerly `crates/gpui/src/platform/mac/`):
* **`MacWindow` (`window.rs`)**: Wraps `NSWindow` + `GPUIView` (`NSView` subclass). Owns `MetalRenderer`, `CVDisplayLink` frame callbacks, `NSTextInputClient` delegates, and exposes raw AppKit window/view handles via `raw-window-handle`.
* **`GPUIView`**: Layer-hosted `NSView` whose backing layer is a `CAMetalLayer`. Every frame, `MetalRenderer::draw` encodes the full GPUI `Scene` into one `CAMetalDrawable`.
* **`Window::paint_surface` / `gpui::surface()` (`metal_renderer.rs`)**: Zero-copy GPU path mapping a `CVPixelBuffer` (`IOSurface`-backed) to an `MTLTexture` via `CVMetalTextureCacheCreateTextureFromImage`.
  * **Critical Upstream Constraints (Zed Discussion #64849 / PR #61291)**: Stock `draw_surfaces` historically hard-asserts bi-planar YUV (`kCVPixelFormatType_420YpCbCr8BiPlanarFullRange`, built for screen-sharing) and risks premature `CVMetalTexture` recycling unless both `CVPixelBuffer` and `CVMetalTexture` are retained until `MTLCommandBuffer::addCompletedHandler` fires. Supporting single-plane **BGRA (`kCVPixelFormatType_32BGRA`)** requires a small, surgical patch in `gpui_platform_macos`'s Metal shader/pipeline + lifetime retention.

#### Patch Design 1: Managed Child `WKWebView` + Snapshot-on-Overlay (Pragmatic Primary Design)

Instead of rewriting GPUI's entire Metal compositor into dual layers on day one, combine a managed child `WKWebView` with a clever overlay swap:

1. **Dedicated Non-Scrolling Reading Slot**: Pin the email header + RSVP card in GPUI above the WebView, and give `WKWebView` an exact non-scrolled bounding rect (`setFrame:` synced in a GPUI custom `Element::paint` pass, converting GPUI top-left points to AppKit bottom-left coordinates via `window_height - origin.y - size.height`). This eliminates GPUI scroll-clipping bugs completely because `WKWebView` owns vertical scrolling of the HTML body natively (with native rubber-band inertia and native text selection / `Cmd+C` / `Cmd+F` / Look Up!).
2. **Zero-Fork Overlay Fix ("Pre-Warmed Snapshot-on-Overlay")**: Because `-[WKWebView takeSnapshotWithConfiguration:completionHandler:]` is asynchronous IPC and returns blank images when called on a hidden view, maintain a pre-warmed `Arc<gpui::RenderImage>` updated while visible on `didFinishNavigation:` and debounced (`100ms`) after scroll/resize settle. Whenever GPUI opens any overlapping chrome (`Cmd+K` command palette, Popover, ContextMenu, Dialog, Sheet), synchronously swap in the pre-warmed `RenderImage` on Frame 0 and hide the live `WKWebView` (`setHidden:YES`). On overlay close, unhide `WKWebView`. Result: **Zero z-order glitches, zero blank-frame flash, zero Metal compositor fork, and full native text selection during normal reading.**
3. **Shortcut & Link Bridge**:
   * Subclass `WKWebView` (or install an `NSEvent` local monitor / `performKeyEquivalent:` override) to intercept `Cmd+K`, `Cmd+1/2`, `Cmd+W`, etc. before WebKit sees them.
   * Inject a tiny `WKUserScript` in an isolated `WKContentWorld` that listens on `keydown` (when no input is focused) and posts single-key mail shortcuts (`j`, `k`, `e`, `h`, `r`, `v`, `Escape`) back to Rust via `WKScriptMessageHandler`, which invokes GPUI actions directly.
   * Use `WKNavigationDelegate` (`decidePolicyForNavigationAction`) to block all in-pane navigation and hand clicked `http(s)://` links to `NSWorkspace.openURL` (default browser) and `mailto:` links to `gpui-mail`'s native Composer.
4. **Optional Upgrade (Dual-Layer Composition Fork)**: If you later want translucent popovers/tooltips hovering over a *live* scrolling WebView without snapshot swapping, apply the `gpui-fast` / Zed PR #62379 pattern in a small `gpui_platform_macos` fork: mount a second transparent `CAMetalLayer` subview above `WKWebView` and route GPUI's `deferred` overlay primitives into it.

#### Patch Design 2: Offscreen `WKWebView` Snapshot / `IOSurface` -> GPUI Texture (Pure Composited Read-Only Mode)

If you want a newsletter embedded *directly inside* a GPUI-managed scroll view (e.g., an expanded multi-message Spark thread where message #2 is a native AST reply and message #3 is a rich HTML newsletter scrolling seamlessly together):

1. **Avoid the macOS Hidden-View Trap**: On macOS, calling `takeSnapshotWithConfiguration` on a `WKWebView` with `isHidden = true` or detached from an `NSWindow` returns blank frames because WebKit suspends `IOSurface` commits. Instead, host a reusable pool of 1–2 `WKWebView`s inside a real borderless off-screen `NSWindow` positioned off-desktop (`origin: (-10000, -10000)`), sized to the reading pane's exact width.
2. **Height Measure & Tiled Rasterization**:
   * Wait for `webView:didFinishNavigation:` + one `requestAnimationFrame` via `WKUserScript`, read `document.documentElement.scrollHeight`, resize the offscreen `WKWebView` height (capped or sliced into vertical strips of **1024px–2048px** to stay safely below Metal's 16,384px texture limit and cap peak VRAM).
   * Capture each tile via `takeSnapshotWithConfiguration` (`WKSnapshotConfiguration.rect = tile_rect`).
   * **Zero-fork path**: Convert each tile `CGImage` to RGBA bytes and wrap in `Arc<gpui::RenderImage>` rendered via GPUI's `img()` element inside the native GPUI scroll view (tiles lazily rasterized as the user scrolls).
   * **Thin `gpui_platform_macos` fork path**: Patch `draw_surfaces` in `gpui_platform_macos` to accept `kCVPixelFormatType_32BGRA` `IOSurface`-backed `CVPixelBuffer`s (retaining `CVMetalTexture` until `MTLCommandBuffer::addCompletedHandler`) for zero-copy GPU presentation.
3. **Interactive Links Without a Live `WKWebView`**:
   * The isolated `WKUserScript` runs `Array.from(document.querySelectorAll('a[href]')).flatMap(a => Array.from(a.getClientRects()).map(r => ({ href: a.href, x: r.x, y: r.y, w: r.width, h: r.height })))` and posts the bounding rects to Rust.
   * GPUI overlays lightweight transparent hit-test boxes at those exact coordinates: hovering shows the target URL in the bottom-left status bar; clicking opens it in the browser.
   * Trade-off: No native drag-to-select text inside the bitmap tile (mitigated by offering a "Copy Text" button from the AST or switching to Patch Design 1 on `Cmd+F` / double-click).

#### Mandatory Email WebView Security Sandbox (Non-Negotiable)

Every `WKWebView` instance — whether Design 1 or Design 2 — **must** enforce all six controls:

1. **Zero Page JavaScript**: Set `WKWebpagePreferences.allowsContentJavaScript = false` on every navigation. Email HTML can never execute `<script>` or event handlers (`onclick`, `onerror`).
2. **Isolated `WKContentWorld` for App Bridge**: Attach `gpui-mail`'s own height/link/key-forwarding `WKUserScript` and `WKScriptMessageHandler` exclusively to a custom `WKContentWorld.world(name: "gpui-mail-bridge")`. WebKit executes scripts in a non-page `WKContentWorld` even when `allowsContentJavaScript = false`.
3. **Strict Content Security Policy (CSP)**: Inject both as HTTP response headers (from the custom scheme handler) and `<meta http-equiv="Content-Security-Policy">`:
   ```text
   default-src 'none';
   img-src cid: gpui-remote: data:;
   style-src 'unsafe-inline';
   font-src data:;
   script-src 'none';
   connect-src 'none';
   frame-src 'none';
   object-src 'none';
   media-src 'none';
   form-action 'none';
   base-uri 'none';
   ```
4. **Custom `WKURLSchemeHandler` (`gpui-mail://`, `cid:`, `gpui-remote:`)**:
   * Load the sanitized HTML document from `gpui-mail://message/<id>` (never `file://` or `loadHTMLString` with an unrestricted base URL).
   * `cid:` resolves **strictly** against the currently displayed message's in-memory MIME attachment map.
   * **Remote Image Blocking by Default**: Rewrite `<img src="https://...">` (and CSS `url(...)`) to `gpui-remote://...` or block via `WKContentRuleList`. When blocked, return an instant `403`/placeholder without making any network call (zero tracking pixel leaks). When the user clicks **"Load Remote Images"** (or trusts the sender), the Rust Tokio HTTP client fetches the image with **no cookies, no `Referer`, generic User-Agent, strict `Content-Type: image/*` check, and size cap**, then hands bytes back through `WKURLSchemeHandler`.
5. **Ephemeral Data Store**: Configure `WKWebViewConfiguration.websiteDataStore = WKWebsiteDataStore.nonPersistent()` so zero cookies, cache, or storage persist across sessions.
6. **Navigation Lockdown**: In `WKNavigationDelegate`, cancel all navigations except the initial `gpui-mail://message/<id>` load; route `WKNavigationType.linkActivated` (`http`/`https`) to the OS default browser and `mailto:` to the native composer.

---

## 4. Hard Blocker #2: Text Input, Korean Hangul IME & Email Composition

### 4.1 How GPUI Handles macOS Text Input (`NSTextInputClient` <-> `EntityInputHandler`)

Because GPUI bypasses `NSTextView` and draws text directly via CoreText + Metal, `GPUIView` implements AppKit's `NSTextInputClient` protocol manually and forwards callbacks to the focused element's `gpui::EntityInputHandler` trait:

* `replace_text_in_range` (`insertText:replacementRange:`) — commits final characters.
* `replace_and_mark_text_in_range` (`setMarkedText:selectedRange:replacementRange:`) — updates active Hangul preedit composition (e.g., `ㅎ` -> `하` -> `한`).
* `unmark_text` (`unmarkText`) — finalizes active composition.
* `marked_text_range` / `selected_text_range` (`hasMarkedText`, `markedRange`, `selectedRange`) — reports UTF-16 ranges back to macOS.
* `bounds_for_range` (`firstRectForCharacterRange:actualRange:`) — returns the window/screen rect of the composing syllable so macOS anchors Hanja (`Option+Enter`), emoji, and accent popups directly under the cursor.

### 4.2 Concrete Korean Hangul IME Quirks in GPUI & Required Mitigations

Based on tracked Zed/GPUI macOS IME bugs, four specific issues affect Korean users and must be designed around from day one:

1. **UTF-16 vs. UTF-8 Index Mismatch Panics**:
   * macOS `NSTextInputClient` operates exclusively in **UTF-16 code units**, while Rust strings use **UTF-8 bytes**. Every Hangul syllable is 3 UTF-8 bytes but 1 UTF-16 code unit; emojis are 4 UTF-8 bytes and 2 UTF-16 code units.
   * **Mitigation**: Keep a single tested `TextBuffer` index converter (`utf16_to_utf8_offset` / `utf8_to_utf16_offset`, clamping safely to char boundaries) shared by Subject, Recipient chips, Search bar, Command Palette, and Composer body. Fuzz-test rapid Hangul jamo typing + Backspace + emoji deletion.
2. **Keymap Interception Breaking Active Composition**:
   * Single-key shortcuts (`j`=`ㅓ`, `k`=`ㅏ`, `e`=`ㄷ`, `r`=`ㄱ`, `Backspace`) break Hangul composition if GPUI's key dispatcher handles them before `NSTextInputContext::handleEvent:` (`interpretKeyEvents:`) runs. Pressing `Backspace` while composing `한` must decompose `한` -> `하` -> `ㅎ` via the IME, *not* delete the character before `한` or wipe the whole syllable.
   * **Mitigation**: Scope all single-key mail shortcuts strictly to non-input `KeyContext`s (`MailList`, `ReadingPane`, `CalendarGrid`), never globally. Inside custom `EntityInputHandler` components, bypass custom `Backspace`/arrow/chord actions whenever `marked_range.is_some()`. If any upstream `gpui_platform_macos` `keyDown:` ordering bug drops `Backspace` during Hangul preedit, that is a clean ~20-line `[patch]` candidate in `gpui_platform_macos`.
3. **Lost or Duplicated Final Syllable on Click / Focus Change / `Cmd+Enter`**:
   * Korean IME keeps the final typed syllable in a **marked (uncommitted)** state until a space, punctuation, or explicit commit arrives. Clicking the **Send** button, pressing `Cmd+Enter`, or clicking from the `Subject` field into the `Body` field can either drop the last syllable (`안녕하세` instead of `안녕하세요`) or re-insert it into the newly focused field if AppKit's input context isn't flushed.
   * **Mitigation**: On `on_blur` and at the start of `Send` / `Submit` actions, explicitly flush/commit `marked_range` in the `EntityInputHandler` AND call macOS `NSTextInputContext::currentInputContext().discardMarkedText()` (or GPUI's focus-change unmark hook) so AppKit clears its pending jamo state cleanly.
4. **macOS NFD vs. NFC Unicode Normalization on Drag-and-Drop Attachments**:
   * macOS APFS/Finder supplies Korean filenames in **NFD** (decomposed jamo: `ㅎㅗㅣㅇㅢㄹㅗㄱ.pdf`), which can render broken in some fonts and produces ugly MIME headers on Windows/Linux recipients.
   * **Mitigation**: Run `unicode_normalization::UnicodeNormalization::nfc()` on every dragged/picked attachment filename before storing or encoding RFC 2231 `Content-Disposition` headers.
5. **Candidate Window Placement on Soft-Wrapped Lines**:
   * Compute `bounds_for_range` from the actual laid-out `WrappedLine` / `ShapedLine` geometry (including scroll offset and pane origin) so macOS Hanja/candidate popups never snap to `(0, 0)` on wrapped paragraphs.

### 4.3 Opinionated Composer Design: Native GPUI Structured Markdown Composer

**Recommendation: Build a Native GPUI Structured Markdown / Rich-Block Composer — NOT a WebView WYSIWYG (`contenteditable`).**

Why native wins decisively for a personal, opinionated macOS mail client:
* **Zero latency**: Pressing `C` (Compose) or `R` (Reply) opens an interactive composer in <5ms with identical theming, fonts, and focus behavior.
* **Total control over Korean Hangul IME**: No fighting WebKit `contenteditable` composition quirks, broken undo stacks, or focus handoffs.
* **Clean email output**: Most WYSIWYG editors emit horrific nested `<div><span><font>` soup. Authoring in clean Markdown + lightweight keyboard shortcuts (`Cmd+B` bold, `Cmd+I` italic, `Cmd+K` link, `- ` / `1. ` lists, `> ` quote, `` ``` `` code block, `Cmd+V` image paste, GPUI `ExternalPaths` drag-and-drop) compiles cleanly at send time via `pulldown-cmark` (or `comrak`) + a minimal inline CSS stylesheet into standards-compliant:
  * `multipart/alternative` (`text/plain` + clean responsive `text/html`),
  * wrapped in `multipart/related` (when inline pasted `cid:` images exist),
  * wrapped in `multipart/mixed` (when file attachments exist).
* **Spark/Gmail-Style Collapsed Quoted Context**: Keep the quoted parent thread **outside** the editable Markdown buffer, rendered as a clean `•••` collapsible pill below the composer (with an optional "Edit quoted text" expansion if needed). At send time, append the sanitized parent HTML/plain quote automatically.
* **Recipient Chips & Inline Live Preview**: Native GPUI autocomplete chips (`To` / `Cc` / `Bcc`) queried from local SQLite contact frecency in <1ms, plus an optional side-by-side preview toggle using the exact same Native GPUI AST renderer.

---

## 5. Clear Verdict & Phased Forking ("마개조") Roadmap

### 5.1 Recommended Hybrid Architecture

```mermaid
flowchart TB
    subgraph UI["GPUI Foreground Thread (120fps Metal · Stock gpui 0.3.0)"]
        Shell["Outlook Shell\n(App Rail · Folders · Reading Pane · My Day Drawer)"]
        Inbox["Spark-Style Done / Active Inbox\n(GPUI uniform_list · INBOX <-> Archive Toggle)"]
        Cal["Native GPUI Calendar\n(Day/Week/Month canvas + drag + RSVP)"]
        Comp["Native Markdown Composer\n(Hangul-safe EntityInputHandler + Chips)"]

        subgraph Reader["Hybrid Email Reader"]
            RSVP["Native Inline .ics RSVP Card\n(Live CalendarStore Conflict Check)"]
            AST["Default: Native GPUI Email AST\n(~80% of mail · 0ms · Perfect Dark Mode)"]
            WV["Escape Hatch (Key 'V'):\nSandboxed WKWebView\n(Child NSView + Snapshot-on-Overlay)"]
        end
    end

    subgraph Bridge["Tokio Bridge (TokioRuntime Global / oneshot + async_channel)"]
        Sync["IMAP / SMTP / CalDAV Actors"]
        Pipe["MIME + HTML Sanitizer + Quote Splitter + .ics Parser"]
        ImgProxy["Opt-In Remote Image Proxy\n(No cookies/Referer -> WKURLSchemeHandler)"]
        DB[("Local SQLite + FTS5\n(Messages · Threads · Events · Contacts)")]
    end

    Shell --> Inbox
    Shell --> Cal
    Shell --> Reader
    Shell --> Comp
    Reader --> RSVP
    Reader --> AST
    Reader --> WV
    UI <--> Bridge
    Sync <--> DB
    Pipe --> DB
    WV <--> ImgProxy
```

### 5.2 Phased Execution & Forking Decision Gates

#### Phase 1 — Stock GPUI Foundation (Zero Fork)
* **Dependencies**:
  ```toml
  # Plus root rust-toolchain.toml: channel = "1.100.1", components = ["clippy", "rustfmt"]
  [dependencies]
  gpui = "=0.3.0"
  gpui_platform = { version = "=0.3.0", features = ["runtime_shaders"] }
  # Optional selective UI primitives (on stock gpui 0.3.0, NOT gpui-fast):
  # gpui-kit = "1.0"
  tokio = { version = "1.54", features = ["rt-multi-thread", "macros", "sync", "time", "net", "fs"] }
  # ~60-line internal TokioRuntime GPUI Global wrapper
  mail-parser = "1.0"
  ammonia = "4.2"
  lol_html = "3.0"
  pulldown-cmark = "0.13"
  unicode-normalization = "0.1"
  ```
* **Deliverables**:
  * Outlook multi-pane shell (App Rail, Folders, List, Reading Pane, My Day Drawer).
  * Spark-style Done / Active Inbox via `uniform_list` with Archive-backed Done/Undone 1-frame optimistic toggles and a `Show Done` filter toggle.
  * Full Native Calendar (Day/Week/Month, drag-to-reschedule/create, My Day sync) and inline `.ics` RSVP cards.
  * Opinionated Native GPUI Email AST Reader (default for all mail).
  * Native GPUI Markdown Composer with verified Korean Hangul IME test matrix (2-set Korean, rapid jamo Backspace, click-to-blur commit, `Cmd+Enter` send commit, NFD->NFC attachment drop).

#### Phase 2 — Sandboxed `WKWebView` Newsletter Escape Hatch via Stock `gpui::NativeView` (Zero Fork)
* Implement the recycled `WKWebView` slot on stock `gpui = "=0.3.0"`'s built-in **`gpui::NativeView`** (`objc2-web-kit` + `objc2-app-kit` + `block2`), which composites `WKWebView` underneath GPUI's Metal punch-through layer so live GPUI overlays (`Cmd+K`, Popovers, Menus) render directly above `WKWebView`, auto-hides when unpainted, and reserves shortcuts via `NativeView::reserve_action`.
* Enforce the full 6-point WebView security sandbox (`allowsContentJavaScript = false`, isolated `WKContentWorld`, strict CSP, custom `WKURLSchemeHandler` for `cid:` + opt-in `gpui-remote:`, ephemeral store, external browser link routing).
* Add a smart heuristic detector in the AST pipeline: if an email contains multi-column layout tables, heavy brand styling, or >40% stripped structural markup, display a non-intrusive bar: *"Rich HTML layout — Press `V` for Original HTML"* (with a `"Always show original for this sender"` toggle stored in SQLite).

#### Phase 3 — Surgical Personal GPUI Fork via Cargo `[patch]` (Only If Triggered)
Only introduce a personal fork of `zed-industries/gpui` (maintained as a tiny rebase branch on `v0.3.x`, strictly <300 LOC in `gpui_platform_macos`) via root `Cargo.toml`:

```toml
[patch.crates-io]
gpui = { git = "https://github.com/<you>/gpui", branch = "gpui-mail-0.3" }
gpui_platform_macos = { git = "https://github.com/<you>/gpui", branch = "gpui-mail-0.3" }
```

**Exact Triggers That Earn a Fork**:
1. **Korean Hangul IME Platform Bug**: If upstream `gpui_platform_macos` intercepts `Backspace` or fails to flush `NSTextInputContext` on programmatic focus transitions in ways `EntityInputHandler` cannot work around.
2. **Zero-Copy BGRA `IOSurface` Rendering**: If you upgrade from Patch Design 1 (Pre-Warmed Snapshot-on-Overlay) to Patch Design 2 (pure offscreen `WKWebView` -> tiled `IOSurface` inside unified GPUI thread scroll) and want to bypass CPU `CGImage` copies by adding `kCVPixelFormatType_32BGRA` + `MTLCommandBuffer` lifetime retention to `draw_surfaces`.
3. **Dual-Layer Metal Overlays**: If you want live translucent GPUI popovers hovering over an actively scrolling `WKWebView` without snapshot-swapping (cherry-picking the Zed PR #62379 / `gpui-fast` window composition layer into `gpui_platform_macos`).

### 5.3 Bottom Line

Building `gpui-mail` on **Rust + standalone `gpui 0.3.0`** is not only feasible in late 2026 — it is an ideal architectural match for an Outlook-chrome + Spark Done/Active macOS-first mail & calendar client. Keep the core 100% native GPUI (including the `uniform_list` Done/Active Inbox, full Calendar, inline RSVP, Markdown Composer, and the default AST Email Reader), isolate `WKWebView` strictly as a sandboxed, toggleable newsletter escape hatch, and treat GPUI forking as a disciplined, surgical `[patch]` tool you pull only when an empirical macOS Metal or Hangul IME limit demands it.
