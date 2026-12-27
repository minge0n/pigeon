# 07 — `luvxxxu/noon` Deep Study, Idiomatic 1:1 Rust Port (`crates/noon`) & Pigeon Visual Overhaul Plan

> **Author**: Worker B (`luvxxxu/noon` Deep Study, Rust Port Architecture & Pigeon Visual Redesign Architect)  
> **Date**: December 21, 2026  
> **Branch**: `study/noon-rust-port` (off `main` @ `e215ba6`)  
> **Upstream Studied**: [`luvxxxu/noon`](https://github.com/luvxxxu/noon) (`noon-ui` v0.6.0, cloned read-only to `/tmp/noon-upstream`)  
> **Target Stack**: Rust `1.100.1` (`edition = "2024"`), stock `gpui = "=0.3.0"`, `gpui_platform = "=0.3.0"`, `#![forbid(unsafe_code)]` in `crates/noon`

---

## Executive Summary

User feedback after launching `Pigeon.app` identified two blockers: the interface looks amateur and cluttered, and text failed to render (debugged concurrently on `fix/text-rendering-root-cause`). The user explicitly directed us to port [`luvxxxu/noon`](https://github.com/luvxxxu/noon) to Rust and rebuild Pigeon's UI on top of it.

A complete file-by-file study of `luvxxxu/noon` reveals that **Noon (`noon-ui` v0.6.0)** is Obelisk's complete, highly opinionated UI design system: pure `#ffffff` / `#000000` bases separated by `1px` hairlines and faint alpha fills, monochrome primary controls, strict semantic-only color usage, a 10-step integer type scale, 98 custom `24×24` stroke-`1.75` SVG icons, 7 utility modules (including Hangul Choseong search, wall-clock calendar math, and a 2px pixel-dust `dissolve()` delete flourish), 28 base UI components, and 13 domain/task-planning components.

Crucially, **every core visual primitive Noon depends on already exists natively in our pinned `gpui = "=0.3.0"`**—inline rasterized SVG alpha masks tinted via `text_color` (`svg().data(&[u8])`), layered outset and inset `BoxShadow`, `anchored().snap_to_window_with_margin(...)`, `deferred(...)`, `container_query`, `FontFeatures` (`tnum`), `cx.reduce_motion()`, and `window.observe_window_appearance(...)`. That means we can port `luvxxxu/noon` 1:1 into a zero-unsafe workspace crate **`crates/noon`** using **zero new third-party dependencies**, and then systematically replace Pigeon's murky blue-grey surfaces, ASCII-art placeholder icons, fractional tiny fonts, ALL-CAPS kickers, and colored card stripes with calm, native macOS Noon craftsmanship.

---

## Part 1 — Exact Anatomy of `luvxxxu/noon` (`noon-ui` v0.6.0)

### 1.1 Identity, Stack & Design Philosophy

- **Package**: `noon-ui` v0.6.0 (`private: true`, Obelisk's design system synced via git subtree from `luvxxxu/noon`). The Rust port in `crates/noon` is open source under the MIT License, with permission from the Noon project. See [`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md).
- **Etymology**: "Noon" (정오) is the moment an obelisk—a sundial pillar—casts its shortest shadow. That metaphor defines the system's signature rule: **resting surfaces cast no shadow and are separated by `1px` hairlines; only floating layers cast shadows**.
- **Upstream Stack**: TypeScript `5.9.3`, React `19.3.1`, CSS Modules (`.module.css` with deterministic `noon-<Component>-<local>-<sha256_5>` class names), Vite `8.3.8` (`es2022`, modern CSS `light-dark()`, `color-mix()`, `:has()`), Storybook `10.6.9` with `@storybook/addon-a11y`, `@storybook/addon-docs`, and `@storybook/addon-themes`.
- **No-App-Knowledge Architecture**: Nothing in `src/` imports an app store, router, `fetch`, or `localStorage`. Every domain component is a **pure presentational view-model seam**: labels are pre-formatted, tones are pre-decided, clock/today comes in via props, and user actions bubble out through callbacks (`onToggle`, `onOpen`, `onMove`).

### 1.2 The Noon House Rules (The "No Slop" Spec)

Defined in `src/styles/tokens.css`, `CONTRIBUTING.md`, `docs/house-rules.mdx`, and demonstrated visually in `docs/blocks/HouseRules.tsx`:

1. **Pure Bases Only**: Light mode uses `#ffffff` everywhere (page, sidebar, cards, panels, popovers). Dark mode uses `#000000` everywhere. Never separate panes with muddy grey background ramps (`GreyBase` anti-pattern); separate surfaces with `1px` hairlines (`--border`) and faint alpha fills (`--surface-2`, `--surface-3`, `--tint`).
2. **Monochrome Primary, Meaning-Only Color**: Primary actions are `#0d0d0d` on light and `#f3f3f3` on dark. Color appears only for **4 semantic meanings** (`danger`, `warn`, `ok`, `info`) or **10 identity hues** (`--c-*`, e.g., projects/accounts/calendars). Never spray rainbow badges onto neutral metadata (`RainbowTags` anti-pattern).
3. **Hairlines for Resting Surfaces, Shadows Only for Floating Layers**: Cards, tables, tiles, and sidebars use `1px` `--border` and `box-shadow: none` (or `0 0 0 1px var(--border)`). Only popovers, menus, tooltips, modals, toasts, and actively dragged items cast shadows (`ShadowedCard` anti-pattern). Every floating shadow includes a `0 0 0 1px` hairline ring so layers remain legible on pure `#000000` dark bases.
4. **No Decorative Chrome**: Strictly zero gradients, glows, frosted glass (`backdrop-filter: blur`), neon borders, violet "AI" accents, sparkle icons (`SparkleButton`), colored left-edge card stripes (`StripeCard`), pill-with-dot status chips (`PillDot`), icon tiles above headings (`IconTileHeading`), giant empty-state icons (`> 24px`), or ALL-CAPS tracked-out kickers.
5. **Restrained Motion That Explains and Stops**:
   - No springs, bounces (`--ease-spring` is explicitly aliased to `--ease-out` with zero overshoot), sheens, pings, pulsing skeletons, count-ups, or hover lifts (`HoverCard` anti-pattern).
   - **One** looping animation is permitted: `Spinner` while real work is loading.
   - **Two** intentional flourishes are permitted: task completion (rim-to-center checkbox fill + tick draw + left-to-right title strike-through + ink fade over `600ms`) and permanent delete in Trash (`dissolve()` 2px pixel-dust sweep + slot collapse).
   - `prefers-reduced-motion: reduce` collapses all transitions/animations immediately without hiding static state cues.
6. **Plain, Specific Copy**: Concise active verbs for buttons, consistent date/delay phrasing, zero exclamation marks, zero emojis.

### 1.3 Complete Design Token Specification (`src/styles/tokens.css` & `base.css`)

#### Surface, Line, Text & Focus Tokens (`light-dark(light, dark)`)

| Token | Light | Dark | Role / Contrast Invariant |
| --- | --- | --- | --- |
| `--bg` | `#ffffff` | `#000000` | Page base |
| `--bg-sidebar` | `#ffffff` | `#000000` | Sidebar base (divided by `--border`, never grey) |
| `--surface` | `#ffffff` | `#000000` | Popover, dialog, floating panel |
| `--card-bg` | `#ffffff` | `#000000` | Resting card surface |
| `--surface-2` | `rgba(0,0,0,0.045)` | `rgba(255,255,255,0.075)` | Hover fill, muted button, `<kbd>`, segmented track |
| `--surface-3` | `rgba(0,0,0,0.075)` | `rgba(255,255,255,0.12)` | Pressed state, selected row, progress track, avatar disc |
| `--tint` / `--callout` | `rgba(0,0,0,0.025)` | `rgba(255,255,255,0.04)` | Wells, weekend columns, code block well, neutral alert |
| `--overlay` | `rgba(0,0,0,0.36)` | `rgba(0,0,0,0.70)` | Flat modal backdrop (no blur) |
| `--segment-bg` | `#ffffff` | `rgba(255,255,255,0.14)` | Active segmented control / tab thumb |
| `--border` | `rgba(0,0,0,0.08)` | `rgba(255,255,255,0.10)` | Default `1px` hairline |
| `--border-strong` | `rgba(0,0,0,0.14)` | `rgba(255,255,255,0.18)` | Hover card border, floating layer ring, month edge |
| `--input` | `rgba(0,0,0,0.13)` | `rgba(255,255,255,0.16)` | Boxed input / outline button border |
| `--text` | `#0d0d0d` | `#f3f3f3` | Primary ink (body, titles, controls) |
| `--text-2` | `#4f4f4f` | `#b4b4b4` | Secondary copy, descriptions, muted icons |
| `--text-3` | `#767676` | `#8c8c8c` | Short metadata (dates, counts); **guaranteed ≥ 4.5:1 on `--bg`** |
| `--text-4` | `#c2c2c2` | `#404040` | Placeholders and disabled glyphs only (never readable copy) |
| `--primary` / `--accent` | `#0d0d0d` | `#f3f3f3` | Monochrome primary fill, checked switch, tooltip bg |
| `--primary-hover` | `#333333` | `#d4d4d4` | Primary button hover |
| `--on-primary` | `#ffffff` | `#000000` | Text/icons on `--primary` |
| `--accent-soft` | `rgba(0,0,0,0.05)` | `rgba(255,255,255,0.08)` | Subtle selected tint |
| `--accent-softer` | `rgba(0,0,0,0.025)` | `rgba(255,255,255,0.04)` | Ultra-faint selected tint |
| `--ring-color` | `rgba(0,0,0,0.50)` | `rgba(255,255,255,0.55)` | Keyboard focus outline (`2px`) / boxed focus border (`1px`) |
| `--ring` | `0 0 0 3px rgba(0,0,0,0.08)` | `0 0 0 3px rgba(255,255,255,0.12)` | Soft 3px outer focus halo (`--focus-ring` = `1px` ring-color + `--ring`) |
| `--selection` | `rgba(10,108,255,0.18)` | `rgba(10,132,255,0.38)` | Text drag selection highlight |

#### Semantic Colors (v0.6.0 Vivid Inks ≥ 3:1 on Base, `-text` ≥ 4.5:1 on `-soft`)

| Meaning | Ink (`--<m>`) Light / Dark | Text (`--<m>-text`) Light / Dark | Soft (`--<m>-soft`) Light / Dark |
| --- | --- | --- | --- |
| `info` (in progress / unread / info) | `#0a6cff` / `#0a84ff` | `#0051d6` / `#7cbcff` | `rgba(10,108,255,0.08)` / `rgba(10,132,255,0.16)` |
| `danger` (overdue / conflict / destructive) | `#f0233b` / `#ff453a` | `#c8102e` / `#ff8a82` | `rgba(240,35,59,0.07)` / `rgba(255,69,58,0.15)` |
| `warn` (slipping / postponed / tentative) | `#f76300` / `#ff9500` | `#b84200` / `#ffbb5c` | `rgba(247,99,0,0.08)` / `rgba(255,149,0,0.14)` |
| `ok` (done / free / on track) | `#17a94a` / `#30d158` | `#0b7a33` / `#7ae895` | `rgba(23,169,74,0.08)` / `rgba(48,209,88,0.14)` |
| `danger-solid` (destructive primary button) | `#e0162f` (both themes) | `#ffffff` (4.9:1 contrast) | — |

#### 10 Identity Hues (`--c-<name>` for Projects, Accounts & Calendars)

| Name | Ink (`--c-*`) Light / Dark | Tag Bg (`-bg`) Light / Dark | Tag Text (`-text`) Light / Dark | Soft (`-soft`) Light / Dark |
| --- | --- | --- | --- | --- |
| `slate` | `#6b6b78` / `#9d9daa` | `rgba(107,107,120,0.12)` / `rgba(157,157,170,0.20)` | `#3b3b45` / `#dadae2` | `--tint` |
| `red` | `#f0233b` / `#ff453a` | `rgba(240,35,59,0.12)` / `rgba(255,69,58,0.20)` | `#c8102e` / `#ff8a82` | `--danger-soft` |
| `orange` | `#f76300` / `#ff9500` | `rgba(247,99,0,0.12)` / `rgba(255,149,0,0.20)` | `#b84200` / `#ffbb5c` | `--warn-soft` |
| `amber` | `#d99400` / `#ffcc00` | `rgba(217,148,0,0.16)` / `rgba(255,204,0,0.18)` | `#8f5c00` / `#ffdc5c` | `rgba(217,148,0,0.07)` / `rgba(255,204,0,0.13)` |
| `green` | `#17a94a` / `#30d158` | `rgba(23,169,74,0.12)` / `rgba(48,209,88,0.20)` | `#0b7a33` / `#7ae895` | `--ok-soft` |
| `teal` | `#00a4a0` / `#40d9d0` | `rgba(0,164,160,0.12)` / `rgba(64,217,208,0.18)` | `#00716d` / `#86f0ea` | `rgba(0,164,160,0.07)` / `rgba(64,217,208,0.13)` |
| `blue` | `#0a6cff` / `#0a84ff` | `rgba(10,108,255,0.12)` / `rgba(10,132,255,0.24)` | `#0051d6` / `#7cbcff` | `--info-soft` |
| `indigo` | `#5747ff` / `#6e6bff` | `rgba(87,71,255,0.12)` / `rgba(110,107,255,0.24)` | `#3f2fe0` / `#b0aeff` | `rgba(87,71,255,0.07)` / `rgba(110,107,255,0.13)` |
| `violet` | `#9b3df5` / `#bf5af2` | `rgba(155,61,245,0.12)` / `rgba(191,90,242,0.22)` | `#7a1fd0` / `#dca6ff` | `rgba(155,61,245,0.07)` / `rgba(191,90,242,0.13)` |
| `pink` | `#f02d8c` / `#ff4fa3` | `rgba(240,45,140,0.12)` / `rgba(255,79,163,0.20)` | `#c4106a` / `#ffa3cf` | `rgba(240,45,140,0.07)` / `rgba(255,79,163,0.13)` |

#### Scales (Typography, Controls, Spacing, Radii, Elevation, Motion, Layout)

- **Typography** (strict integers; zero half-pixel sizes):
  - `--fs-2xs: 11px` (kbd, counts) · `--fs-xs: 12px` (meta, tags, captions) · `--fs-sm: 13px` (secondary UI, dense rows, small buttons) · `--fs-base: 14px` (body, titles, controls, sidebar) · `--fs-md: 15px` (card/section titles) · `--fs-lg: 16px` (emphasized line) · `--fs-xl: 18px` (dialog/workspace title) · `--fs-2xl: 20px` (page section) · `--fs-3xl: 24px` (figures/stats) · `--fs-display: 28px` (page title).
  - **Weights**: `400` (body/meta), `500` (controls/labels/badges), `600` (headings/selected/figures). No `450`/`550`/`300`.
  - **Line-heights**: `1.25` (headings), `1.45` (UI rows/buttons), `1.6` (long-form prose/Korean reading).
  - **Tabular numerals**: `tabular-nums` (`tnum`) on every count, timestamp, duration, date grid, stat, and table column.
- **Control Heights**: `--control-xs: 24px`, `--control-sm: 30px`, `--control: 36px`, `--control-lg: 40px`.
- **Panel Insets**: `--inset-sm: 12px 16px` (alerts/strips), `--inset: 16px` (tiles), `--inset-lg: 20px` (cards).
- **Spacing Grid**: `2px` steps below 16 (`2, 4, 6, 8, 10, 12, 14`), `4px` steps from 16 up (`16, 20, 24, 28, 32, 40, 48`).
- **Radii & Concentricity**: `--radius-xs: 6px`, `--radius-sm: 8px`, `--radius: 10px`, `--radius-lg: 16px`, `--radius-xl: 20px`, `--radius-full: 999px`. Nested surfaces obey `inner_radius = outer_radius - padding` (e.g. Popover `16px` − `6px` padding = MenuItem `10px`).
- **Elevation**:
  - `--shadow-xs`: `none` · `--shadow-card`: `0 0 0 1px var(--border)`
  - `--shadow-md` / `--shadow-lg` (popovers, menus, tooltips, toasts, selection dock): `0 0 0 1px var(--border-strong)`, `0 8px 24px -6px light-dark(rgba(0,0,0,0.14), rgba(0,0,0,0.9))`, `0 2px 6px light-dark(rgba(0,0,0,0.04), rgba(0,0,0,0.6))`
  - `--shadow-lift` (dragging bar/card): `0 0 0 1px var(--border-strong)`, `0 12px 28px -8px light-dark(rgba(0,0,0,0.18), rgba(0,0,0,0.9))`
  - `--shadow-xl` (modals/dialogs): `0 0 0 1px var(--border-strong)`, `0 24px 56px -12px light-dark(rgba(0,0,0,0.22), rgba(0,0,0,0.95))`, `0 4px 12px light-dark(rgba(0,0,0,0.05), rgba(0,0,0,0.6))`
- **Motion**:
  - Durations: `--dur-fast: 120ms`, `--dur: 180ms`, `--dur-mid: 260ms`, `--dur-slow: 360ms`.
  - Curves: `--ease: cubic-bezier(0.2, 0, 0, 1)`, `--ease-out` / `--ease-spring`: `cubic-bezier(0.16, 1, 0.3, 1)`, `--ease-in-out: cubic-bezier(0.65, 0, 0.35, 1)`.
- **Layout**: `--sidebar-w: 260px`, `--header-h: 52px`, `--panel-w: 460px`, `--page-pad: 64px` (`40px` ≤ 1100px, `16px` ≤ 640px).

### 1.4 Complete Module Inventory of `luvxxxu/noon`

- **Icons (`src/icons/Icon.tsx`)**: **98** crisp `24×24` single-path stroke icons (`strokeWidth = 1.75`, `strokeLinecap = "round"`, `strokeLinejoin = "round"`, `fill = "none"`, tinted via `currentColor`), sizes `14` (dense meta), `16` (default controls), `18` (nav), max `24`, plus the 3-path filled `Logo` mark.
- **Helpers (`src/lib/`)**:
  1. `cx.ts` — conditional class joiner.
  2. `Slot.tsx` — `asChild` prop/handler/ref composition.
  3. `keys.ts` — `isEnter(e)` guarding Hangul/Kana IME composition (`!isComposing && keyCode !== 229`).
  4. `dismiss.ts` — `markDismissPress` / `closedSomething` (16ms timestamp window so an outside press closing a popover/menu does not clear selection underneath).
  5. `useDisclosure.ts` — `open` / `setOpen` / `close` / `toggle` state helper.
  6. `dates.ts` — wall-clock `ISODate` (`YYYY-MM-DD`) & `ISOTime` (`HH:MM`) calendar arithmetic (`toDay`, `fromDay`, `addDays`, `diffDays`, `weekday`, `startOfWeek`, `endOfMonth`, `todayIn`, `nowIn`, `clockIndex`, `minutesUntil`, `isPastDue`, `dateTimeKey`, `spanInOrder`) and Korean relative/short/time/range/duration formatters (`formatRelativeKo`, `formatShortKo`, `formatDaysKo`, `formatTimeKo`, `formatTimeRangeKo`, `formatDurationKo`).
  7. `dissolve.ts` — 4-stage pixel-dust delete animation (`paintOps` → 2px `particlesOf` capped at `MAX_PARTICLES = 7000` → left-to-right `sweep = duration * 0.42` drift canvas with upward ease-out + sinusoidal flutter → `fold` height collapse over `--dur-mid`; graceful fade/fold under `prefers-reduced-motion`).
- **28 Base Components (`src/components/`)**:
  `Alert` (+ `AlertTitle`, `AlertDescription`), `Avatar` (+ `AvatarStack`), `Badge` (+ `Chip`), `Button` (+ `IconButton`, `TextLink`), `Card` (+ `CardHeader`, `CardTitle`, `CardDescription`, `CardAction`, `CardContent`, `CardFooter`), `Checkbox` (round priority-tinted task checkbox with half-disc `doing`, rim-to-center fill + SVG path draw), `Combobox` (single/multi searchable picker with Hangul Choseong `ㅈㅍ` matching + `onCreate`), `Dot` (8px circle for status tone, 8px `2px`-radius square for project identity), `Field` (+ `Label`, `HelpText`), `Heading` (`page` 20px / `section` 15px), `Input` (+ `Select`, `Textarea`, `AutoTextarea`), `Kbd` (+ `KbdGroup`), `MenuItem` (+ `MenuHint`, `MenuSeparator`, `MenuLabel`), `Modal` (+ `ConfirmModal`, `ModalOverlay`, `ModalSurface` with focus trap & Esc), `Popover` (+ `PopoverSurface` with auto-flip & 8px viewport clamping), `Progress`, `RadioGroup` (+ `Radio` with thickening ring animation), `SegmentedControl` (+ `Segment` with sliding pill thumb), `Separator`, `SettingRow`, `Skeleton` (still, non-pulsing), `Spinner` (sole looping animation, 0.7s linear), `Stat`, `Switch` (`34×20` monochrome toggle), `Table` (+ `TableWrap`, `TableRow`, `TableHead`, `TableCell`), `Tabs` (+ `TabList`, `Tab`, `TabPanel` with `auto`/`manual` keyboard activation and 4px fade-rise on switch), `Truncate`, `Tooltip` (`tip()` + root `TooltipLayer` with 180ms hover delay, 400ms warm-switch instant show, hidden during drag).
- **13 Domain Components (`src/domain/`)**:
  `Page` (`760px` / `1200px` wide) + `PageHeader` + `TaskGroup` + `EmptyState`; `TaskRow` (`TASK_ROW_COMPLETE_MS = 600`, `@container (min-width: 480px)`, inline `TaskRowTitleInput`, `TaskRowMetaItem`); `Toast` + `ToastStack` (bottom-center, moves up when `SelectionBarDock` is active); `SelectionBar` + `SelectionBarButton` + `SelectionBarDock`; `QuickAdd` (`QuickAddComposer`, `QuickAddField`, `QuickAddChips`, `QuickAddJevRow`, `QuickAddSyntaxHelp`); `Signals` (`OddsBadge`, `PriorityPill`, `JevMark`, `Confidence`); `CodeBlock` + `CopyField`; `ContextMenu` + `DropdownMenu` (2-level submenus, panel-swap, IME physical keycode shortcut match, 80ms/180ms hover intent delay); `DatePickerPanel` + `TimePickerPanel` (natural-language phrase hook, quick picks, 6×7 month grid with range band, smart 12h/24h `TimeEntry` + 30-min scrollable slots); `ImpactView` (verdict well, project slips, indented elbow-connector ripple tree); `Timeline` + `geometry.ts` (Gantt view, 12 zoom stops `24..2880 px/day`, `HOUR_SCALE = 300`, drag move/resize, Shift+drag marquee box, dependency arrows, live ripple preview, fixed-date hatch); `WorkspaceMark` (`personal` / `org` / `all`); `PhotoEditor` (288px circular crop stage, pan/pinch/wheel zoom, 256px downsampled export).
- **Docs & Live Token Inspector (`docs/blocks/theme.ts`)**: WCAG 2.1 relative luminance & contrast ratio evaluator (`contrast(a, b)`), `light-dark()` parser, and interactive token/icon/house-rules gallery.

---

## Part 2 — Idiomatic 1:1 Rust Port Specification (`crates/noon`)

### 2.1 Crate Structure, Safety & Dependency Verification

We introduce one new workspace member crate **`crates/noon`** (`#![forbid(unsafe_code)]`) plus a runnable native Storybook gallery example (`crates/noon/examples/storybook.rs`).

**Verified Dependencies (Toolchain: `rustc 1.100.1`, `cargo 1.100.1`, Rust `edition = "2024"`)**:

`crates/noon` requires **zero new third-party crates** beyond dependencies already pinned in our root [Cargo.toml](../Cargo.toml) and verified in `Cargo.lock`:

| Crate | Workspace Version | Used For in `crates/noon` |
| --- | --- | --- |
| `gpui` | `=0.3.0` | `RenderOnce`, `Entity`, `svg().data(&[u8])`, `BoxShadow` (inset & outset), `anchored()`, `deferred()`, `container_query()`, `Animation`, `FontFeatures` (`tnum`), `WindowAppearance`, `cx.reduce_motion()`, `canvas()`, `AssetSource` |
| `chrono` | `0.4.46` (workspace `0.4`) | `NaiveDate`, `NaiveTime`, wall-clock date/time math (`dates.rs`, `timeline/geometry.rs`, `date_picker.rs`) |
| `chrono-tz` | `0.10.4` (workspace `0.10`) | Timezone-aware `today_in` / `now_in` / `is_valid_time_zone` parity with `src/lib/dates.ts` |
| `serde` | `1` (derive) | Serializable `ThemePreference`, `ProjectColor`, `TimelineSpan`, and `insta` snapshot parity tests |
| `gpui_platform` *(dev/example only)* | `=0.3.0` | Native macOS window runner for `examples/storybook.rs` |
| `gpui` (`features = ["test-support"]`, *dev*) | `=0.3.0` | Headless `#[gpui::test]` interaction & rendering verification |

No `resvg`/`usvg` direct dependency is needed: GPUI `0.3.0` embeds `resvg`/`usvg` internally and exposes `gpui::svg().data(&[u8])` with deterministic hash caching and monochrome alpha-mask tinting via `.text_color(...)`.

### 2.2 Deep-Module Layout (`crates/noon`)

Following `codebase-design`, each module exposes a small, ergonomic builder/props **interface** hiding GPUI layout, focus, clamping, reduced-motion, and accessibility details behind a clean **seam**:

```text
crates/noon/
  Cargo.toml
  src/
    lib.rs                      # #![forbid(unsafe_code)], public prelude & re-exports
    tokens/
      mod.rs                    # NoonTheme (GPUI Global), ThemeScheme, ThemePreference, observe_system_appearance()
      colors.rs                 # NoonColors (exact light/dark pairs), SemanticColor, ProjectColor (10 hues × 4 roles)
      scale.rs                  # TypeScale (10 steps), Weight (400/500/600), Leading (1.25/1.45/1.6), ControlHeight, Radius, Inset, Spacing
      elevation.rs              # Layered Vec<BoxShadow> matching --shadow-card/sm/md/lg/lift/xl, --ring, --focus-ring
      motion.rs                 # MotionDuration (120/180/260/360ms), cubic-bezier evaluators, reduce_motion helper
      typography.rs             # FontTokens, tabular_nums() -> FontFeatures([("tnum", 1)]), text style helpers
    icons/
      mod.rs                    # IconName (all 98 upstream icons + 6 Pigeon mail/cal additions), Icon (RenderOnce), Logo, PigeonMark
      paths.rs                  # Exact 24×24 SVG path strings (stroke="#000000", stroke-width="1.75", round caps/joins)
      assets.rs                 # NoonAssetSource (impl gpui::AssetSource) for optional path-based loading
    util/
      mod.rs
      dates.rs                  # 1:1 port of src/lib/dates.ts (NaiveDate/NaiveTime + Korean & English formatters)
      choseong.rs               # 1:1 port of Hangul Choseong search (initials(), contains_with_choseong())
      contrast.rs               # 1:1 port of docs/blocks/theme.ts WCAG 2.1 luminance & contrast ratio
      dismiss.rs                # Global outside-press dismissal tracker (16ms window parity with dismiss.ts)
      dissolve.rs               # GPUI canvas 2px dust-particle sweep + height collapse (reduced-motion safe)
      disclosure.rs             # DisclosureState (open/close/toggle) + focus restoration handle
    components/
      mod.rs
      alert.rs                  # Alert (tone: Neutral | Info | Ok | Warn | Danger), icon + title + description
      avatar.rs                 # Avatar (xs/sm/md/lg/xl, photo or initial + inner hairline), AvatarStack (+N overlap)
      badge.rs                  # Badge (7 tones, 20px, tabular-nums), Chip
      button.rs                 # Button (8 variants × 4 sizes, icon, block, kbd tint, 0.98 press), IconButton, TextLink
      card.rs                   # Card (resting hairline, optional interactive tint), CardHeader/Title/Desc/Action/Content/Footer
      checkbox.rs               # Checkbox (todo/doing/done/canceled, priority 0..3, rim fill + tick draw)
      combobox.rs               # Combobox (single/multi, Choseong search, on_create, keyboard ↑↓↵Esc)
      dot.rs                    # Dot (8px status circle or 8px 2px-radius project/account/calendar swatch)
      field.rs                  # Field (8px vertical stack), Label (13px/500), HelpText (12px, optional danger)
      heading.rs                # Heading (Page 20px / Section 15px, -0.01em tracking)
      input.rs                  # InputBox chrome wrapper, Select, Textarea chrome (integrates pigeon-ui's IME TextInput!)
      kbd.rs                    # Kbd (20px, radius-xs, surface-2 + hairline, tabular-nums), KbdGroup
      menu.rs                   # MenuItem (36px, radius 10px, active/selected/danger), MenuHint, MenuSeparator, MenuLabel
      modal.rs                  # Modal (overlay + focus trap + Esc + 20px radius + shadow-xl), ConfirmModal, ModalSurface
      popover.rs                # Popover (anchored + flip + 8px margin + dismiss tracking), PopoverSurface
      progress.rs               # Progress (sm 3px / md 4px / lg 6px track, 4 semantic tones + primary)
      radio_group.rs            # RadioGroup + Radio (18px thickening ring, label + description, inline)
      segmented.rs              # SegmentedControl + Segment (30/36px pill track, animated sliding thumb)
      separator.rs              # Separator (1px horizontal or 16px vertical hairline)
      setting_row.rs            # SettingRow (title + description left, control right, hairline between rows)
      skeleton.rs               # Skeleton (still surface-2 block, zero pulse)
      spinner.rs                # Spinner (16px GPU-animated 0.7s linear ring; pauses cleanly on reduce_motion)
      stat.rs                   # Stat (13px label, 24px/600 tabular value, 12px meta)
      switch.rs                 # Switch (34×20 monochrome pill toggle)
      table.rs                  # TableWrap, Table, TableRow, TableHead, TableCell
      tabs.rs                   # Tabs, TabList (reuses SegmentedControl), Tab, TabPanel (4px enter rise)
      text.rs                   # Truncate helper + typographic punctuation helpers
      tooltip.rs                # TooltipState (Global) + TooltipLayer (180ms delay, 400ms warm-switch, kbd + meta)
    domain/
      mod.rs
      page.rs                   # Page (760px / 1200px wide), PageHeader, TaskGroup, EmptyState
      task_row.rs               # TaskRow (TASK_ROW_COMPLETE_MS = 600, container_query 480px, meta slots)
      toast.rs                  # Toast (default/success/error, 2 actions, close), ToastStack (bottom-center, dock-aware)
      selection_bar.rs          # SelectionBar (inline / floating pill), SelectionBarButton, SelectionBarDock
      quick_add.rs              # QuickAddComposer, QuickAddField, QuickAddChips, QuickAddSyntaxHelp
      signals.rs                # OddsBadge, PriorityPill, JevMark, Confidence
      code_block.rs             # CodeBlock (quiet well + copy flash), CopyField
      context_menu.rs           # ContextMenu (2-level submenus, panel swap, physical key match), DropdownMenu
      date_picker.rs            # DatePickerPanel (quick picks, 6×7 month grid, range band), TimePickerPanel (smart 12/24h entry + 30m slots)
      impact_view.rs            # ImpactView (summary well, slips list, elbow-connector ripple tree)
      timeline/
        mod.rs                  # Timeline (Gantt grid, zoom stops 24..2880, drag/resize/marquee/arrows)
        geometry.rs             # 1:1 pure-Rust port of src/domain/Timeline/geometry.ts
      workspace_mark.rs         # WorkspaceMark (personal / org / all)
      photo_editor.rs           # PhotoEditor (circular crop geometry & zoom math; GPUI image stage)
  examples/
    storybook.rs                # Native GPUI Storybook gallery (Light/Dark switcher, Token & WCAG inspector, 98-icon gallery, House Rules Do/Don't, component catalog)
  tests/
    token_parity_and_contrast.rs
    dates_and_geometry_parity.rs
    choseong_parity.rs
    icons_svg_parse.rs
    components_gpui.rs
    house_rules_audit.rs
```

### 2.3 Key Rust / GPUI 0.3.0 Translation Decisions

1. **Exact SVG Rendering (`icons/mod.rs`)**:
   - Upstream uses `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" ...><path d="..." /></svg>`.
   - GPUI `0.3.0`'s `SvgRenderer::render_alpha_mask` rasterizes the SVG via `usvg`/`resvg` into an alpha mask and tints it with `style.text.color` at paint time.
   - Therefore, `crates/noon` generates cached static/OnceLock SVG byte slices with explicit `stroke="#000000"` (or `fill="#000000"` for `Logo`/`PigeonMark`), passes them to `gpui::svg().data(bytes).size(px(size)).text_color(color)`. This gives exact `currentColor` semantics at Retina sharpness with **zero runtime disk I/O** and **zero per-frame allocations** (cached in a static `OnceLock` table keyed by `(IconName, StrokeWidthBucket)`).
   - **Additional 6 Mail/Calendar Icons** (drawn on the exact same `24×24`, `1.75` stroke, round cap/join grid so Pigeon never falls back to Unicode glyphs): `Star`, `Paperclip`, `Reply`, `ReplyAll`, `Forward`, `VolumeOff` (bringing the library to 104 stroke icons: 98 upstream 1:1 + 6 mail/calendar additions clearly documented as extensions).
2. **`light-dark()` & System Appearance (`tokens/mod.rs`)**:
   - Upstream relies on CSS `light-dark()` + `color-scheme: light dark` + `<html data-theme="light" | "dark">`.
   - In GPUI, `NoonTheme` is a `Global` holding `preference: ThemePreference` (`System`, `Light`, `Dark`) and `resolved: ThemeScheme` (`Light`, `Dark`), updated via `window.observe_window_appearance(...)`. Calling `cx.noon()` returns `&NoonTokens` (`colors`, `shadows`, `type_scale`, `radii`, `motion`) already resolved for the active scheme.
   - Note: `color-mix(in srgb, base pct%, bg)` used in `Button.module.css` (`danger:hover`), `Checkbox.module.css`, and `Timeline.module.css` is implemented as a deterministic pure-Rust `mix_srgb(fg: Hsla, weight: f32, bg: Hsla) -> Hsla` helper in `tokens/colors.rs` so every tinted border/fill matches CSS 1:1.
3. **Layered Shadows & Focus Rings (`tokens/elevation.rs`)**:
   - GPUI `0.3.0`'s `BoxShadow` natively supports `color`, `offset`, `blur_radius`, `spread_radius`, and `inset: bool`.
   - Every Noon elevation token (`shadow_card`, `shadow_sm`, `shadow_md`, `shadow_lift`, `shadow_xl`, `focus_ring`) returns a `Vec<BoxShadow>` matching the exact CSS shadow stack (e.g., `shadow_md` pushes the `1px` `border_strong` ring shadow + `0 8px 24px -6px` ambient shadow + `0 2px 6px` contact shadow).
4. **Native IME Text Input Integration (`components/input.rs`)**:
   - Rather than discarding Pigeon's battle-tested macOS Korean/Japanese IME `TextInput` and `MultilineTextInput` (which already pass all `EntityInputHandler` marked-text tests), `noon::InputBox` wraps any `IntoElement` (or `Entity<TextInput>`) with Noon's exact `36px` height (`--control`), `10px` radius (`--radius`), `1px` `--input` border, `0 12px` horizontal padding, `--focus-ring` when focused, `--danger` border + `--danger-soft` ring when `invalid`, optional leading/trailing icons (e.g. `search`), and `0.5` opacity + `CursorStyle::OperationNotAllowed` when disabled.
5. **Animations, Sliding Thumb & Reduced Motion (`tokens/motion.rs`, `components/segmented.rs`, `components/spinner.rs`)**:
   - `Spinner` uses GPUI `svg().with_timed_transformation(TimedTransformation::rotation(Duration::from_millis(700), ...))`, which automatically checks `cx.reduce_motion()` and animates on the Metal compositor without triggering view re-renders.
   - `SegmentedControl` tracks previous/next active segment bounds and interpolates the thumb's `x` and `width` over `260ms` (`--dur-mid`) with `cubic_bezier(0.16, 1.0, 0.3, 1.0)` (`--ease-out`), jumping immediately when `cx.reduce_motion()` is true or on window resize (matching `Segmented.tsx` lines 35–65).
   - `dissolve` (`util/dissolve.rs`) runs as a GPUI overlay `canvas()` that samples the row's painted layout geometry (text glyph quads, border, avatar disc, icon bounds) into 2px particles (capped at `7000`), sweeps left-to-right over `duration * 0.42` with upward ease-out drift + sinusoidal wobble, then collapses height over `260ms`. Under `cx.reduce_motion()`, it runs a clean `120ms` opacity fade + height fold.
6. **Global Tooltips (`components/tooltip.rs`)**:
   - Mirrors `tip()` + `<TooltipLayer />` via a single `NoonTooltipOverlay` mounted once at the root of `MailWorkspace` (`deferred(...).priority(100)`). Hovering any `.noon_tooltip(...)` trigger arms a `180ms` timer (or `0ms` if another tooltip hid within `400ms`), renders a `--primary` pill (`--radius: 10px`, `--shadow-md`) with label, muted `meta`, and tinted `<Kbd>`, clamped 8px inside window bounds, and hides immediately on pointer down, key press, scroll, or active drag.

### 2.4 Automated Parity & Verification Test Suite (`crates/noon/tests/`)

1. **`token_parity_and_contrast.rs`**:
   - Asserts bit-exact hex/alpha parity of every light & dark token against `luvxxxu/noon` v0.6.0 `src/styles/tokens.css`.
   - Runs `noon::util::contrast::contrast_ratio` (WCAG 2.1) across every foreground/background pair:
     - `--text`, `--text-2`, `--text-3` on `--bg`: all **≥ 4.5:1** in both Light and Dark.
     - All 4 semantic `-text` tokens composited over their `-soft` fills on `--bg`: all **≥ 4.5:1**.
     - All 10 project `-text` tokens composited over their `-bg` fills on `--bg`: all **≥ 4.5:1**.
     - `--danger-solid` (`#e0162f`) with `#ffffff`: **≥ 4.9:1**.
     - Concentric radius check: `Radius::LG (16) - 6 == Radius::DEFAULT (10)`.
2. **`dates_and_geometry_parity.rs`**:
   - Golden test vectors ported directly from `src/lib/dates.ts` (`formatRelativeKo`, `formatShortKo`, `formatTimeKo`, `formatTimeRangeKo`, `formatDurationKo`, `isPastDue`, `spanInOrder`) and `src/domain/Timeline/geometry.ts` (`ZOOM_STOPS`, `stepScale`, `snapMinutes`, `hourStep`, `clockSpan`, `nextByDays`, `nextByMinutes`, `applySpan`, `spanLabel`).
3. **`choseong_parity.rs`**:
   - Verifies `"ㅈㅍㄹ"` matches `"제품 런칭"`, `"ㄱㅇ"` matches `"고객 인터뷰"`, `"제ㅍ"` matches `"제품 런칭"`, case-insensitive ASCII matching, and non-Hangul passthrough.
4. **`icons_svg_parse.rs`**:
   - Iterates every `IconName::ALL` variant (all 104 icons + `Logo` + `PigeonMark`), builds its SVG document bytes, and validates XML structure, `viewBox="0 0 24 24"`, `stroke-width="1.75"`, and non-empty rasterization via GPUI's `TestAppContext` / `SvgRenderer`.
5. **`components_gpui.rs`**:
   - Headless `#[gpui::test]` coverage for `Button`, `SegmentedControl`, `Tabs` keyboard navigation (`← → Home End`), `Modal` Esc & backdrop dismiss, `Popover` viewport clamping + `dismiss` suppression, `Combobox` Choseong filtering & create option, `Checkbox` states, `DatePickerPanel` / `TimePickerPanel`, and `TaskRow` `600ms` completion.
6. **`house_rules_audit.rs`**:
   - Static source-level guardrail scanning `crates/pigeon-ui/src/*.rs` (excluding `theme.rs` adapter and test modules) to fail CI if anyone re-introduces:
     - Hardcoded `rgb(0x...)` / `rgba(0x...)` color literals (account/calendar dynamic hues come via `ProjectColor` mapping).
     - Fractional `text_size(px(9.5 | 10.5 | 11.5 | 12.5))` or sub-11px sizes (`px(9.0)`, `px(10.0)`).
     - ASCII/emoji placeholder chrome icons (`"◷"`, `"◧"`, `"◨"`, `"✎"`, `"▲"`, `"📎"`, `"📅"`, `"🔇"`, `"○"`, `"✉"`).
     - ALL-CAPS section headers (`"UNIFIED"`, `"MY CALENDARS"`, `"TODAY'S AGENDA"`, `"INVITE SLOT PREVIEW"`).

---

## Part 3 — Using Rust `noon` to Make `Pigeon` Genuinely Beautiful

### 3.1 Root-Cause Diagnosis: Why `Pigeon.app` Looks Ugly Today

Inspecting every file in `crates/pigeon-ui/src/` against `better-interface`, `better-typography`, `better-colors`, `better-layout`, `better-ui`, `frontend-design`, and Noon's House Rules exposes **9 systemic visual defects**:

| # | Severity | Current Code Evidence | Violated Rule | Noon Fix |
| --- | --- | --- | --- | --- |
| 1 | **HIGH** | [theme.rs:64-134](../crates/pigeon-ui/src/theme.rs#L64-L134) uses 7 murky blue-grey fills (`0x14171d`, `0x181c23`, `0x1c2129`, `0x161a20`, `0x1f252e`, `0x252c37`, `0x22324a` dark; `0xe7ecf3`, `0xf2f5f9`, `0xf8fafc`, `0xf4f6fa` light) | Noon Pure Bases (`GreyBase` anti-pattern); low visual hierarchy | Pure `#ffffff` (light) / `#000000` (dark) bases across all panes, separated by `1px` `--border` hairlines and subtle `--surface-2`/`--surface-3` alpha fills |
| 2 | **HIGH** | [folder_tree.rs:22-54](../crates/pigeon-ui/src/folder_tree.rs#L22-L54), [shell.rs:2345-2426](../crates/pigeon-ui/src/shell.rs#L2345-L2426), [thread_list.rs:521-909](../crates/pigeon-ui/src/thread_list.rs#L521-L909) use raw Unicode/emoji glyphs (`"I"`, `"◷"`, `"◧"`, `"◨"`, `"✉"`, `"📅"`, `"▲"`, `"📎"`, `"🔇"`, `"○"`) | `better-ui` unified SVG stroke set; Noon Icon rules | Replace every single placeholder glyph with `noon::Icon` (`24×24`, `1.75` stroke, `currentColor`) |
| 3 | **HIGH** | [my_day.rs:58-420](../crates/pigeon-ui/src/my_day.rs#L58-L420), [thread_list.rs:284-925](../crates/pigeon-ui/src/thread_list.rs#L284-L925), [folder_tree.rs:101-445](../crates/pigeon-ui/src/folder_tree.rs#L101-L445), [palette.rs:431](../crates/pigeon-ui/src/palette.rs#L431) scatter fractional tiny sizes (`9px`, `9.5px`, `10px`, `10.5px`, `11.5px`, `12.5px`) with zero type scale | `better-typography` size floor (`≥12px` UI, `11px` kbd/counts only) & Noon 10-step integer scale | Strictly adopt Noon's `--fs-2xs (11)` through `--fs-display (28)` with weights `400/500/600` and `tabular-nums` |
| 4 | **MEDIUM** | [folder_tree.rs:104,448](../crates/pigeon-ui/src/folder_tree.rs#L104), [my_day.rs:122,217](../crates/pigeon-ui/src/my_day.rs#L122) use ALL-CAPS kickers (`"UNIFIED"`, `"MY CALENDARS"`, `"TODAY'S AGENDA"`, `"INVITE SLOT PREVIEW"`) | `frontend-design` & Noon House Rules ("no ALL-CAPS kickers") | Sentence-case `12px`/`500` muted `--text-3` labels (`Mailboxes`, `Calendars`, `Today`, `Meeting invite`) |
| 5 | **MEDIUM** | [my_day.rs:388-392](../crates/pigeon-ui/src/my_day.rs#L388-L392), [calendar_view.rs:1641-1645,1828](../crates/pigeon-ui/src/calendar_view.rs#L1641-L1645) draw 2–3px colored left-edge stripes on cards & event blocks + harsh saturated outlines (`border_color(colors.invite_indigo)`, `border_color(colors.warning_amber)`) | Noon House Rules (`StripeCard` anti-pattern); `better-colors` | Remove all edge stripes; use Noon 8px rounded-square `Dot::project` swatch + subtle `1px` hairline or Noon `Alert` soft tint well |
| 6 | **MEDIUM** | Loud saturated blue (`0x2f7bf6`/`0x1d6ae5`) competes across active rail buttons, selected segmented tabs, badges, search chips, "Done" buttons, and links | `better-colors` ("Fill one primary action per view"); Noon Monochrome Primary | Monochrome `--primary` (`#0d0d0d`/`#f3f3f3`) for primary actions, `--surface-3` for selected rows, `info` blue strictly for unread dot / active sync / links |
| 7 | **MEDIUM** | Non-concentric cramped radii (`3px`, `4px`, `5px`, `6px`, `8px`, `10px`) and tight padding (`py(2px)`, `py(3px)`) across modals, popovers, buttons, and inputs ([palette.rs:354,397](../crates/pigeon-ui/src/palette.rs#L354), [account_modal.rs:439,482,494](../crates/pigeon-ui/src/account_modal.rs#L439)) | `better-ui` concentric radius (`outer = inner + pad`); Noon radius & control height scales | Enforce Noon radii (`6/8/10/16/20/999px`) and control heights (`24/30/36/40px`) everywhere |
| 8 | **MEDIUM** | [reader.rs:451-571](../crates/pigeon-ui/src/reader.rs#L451-L571) packs 7 bordered toolbar buttons onto one row + full-bleed unmeasured email body (`flex_1` with no `max_w`) | `better-layout` ("≤3 secondary actions + menu"); `better-typography` (`60–75ch` reading measure) | Keep 3 primary actions (`Reply`, `Done`, overflow `DropdownMenu`) and center message cards in a `760px` (`Noon Page`) reading column |
| 9 | **MEDIUM** | [theme.rs:5](../crates/pigeon-ui/src/theme.rs#L5) hardcodes `ThemeMode::Dark` default without following macOS `WindowAppearance`, and [shell.rs:2439-2549](../crates/pigeon-ui/src/shell.rs#L2439-L2549) anchors toasts awkwardly at `left(64px)` over the folder pane | Native macOS appearance integration; Noon `ToastStack` | Default to `ThemePreference::System` synced via `window.observe_window_appearance`, and center `ToastStack` cleanly at bottom-center |

### 3.2 Coordination Seam with `fix/text-rendering-root-cause`

The sibling worker on `fix/text-rendering-root-cause` owns the root cause of missing glyph rendering (font family / CoreText font loading / GPUI text pipeline). To keep both efforts 100% conflict-free:
- `crates/noon` **never hardcodes a broken font family name**; `FontTokens::sans()` defaults to GPUI's platform system UI font (`.AppleSystemUIFont` on macOS, or `None` so GPUI uses its resolved system UI face + CoreText Korean fallback `Apple SD Gothic Neo` / `Pretendard` if registered by the text-fix branch).
- `FontTokens::mono()` uses `"SF Mono"` / `"Menlo"` fallback.
- Once `fix/text-rendering-root-cause` merges to `main`, Wave 1 of this plan rebases on top of it so every Noon typography decision renders with crisp, verified macOS antialiased glyphs.

### 3.3 Surface-by-Surface Pigeon UI Overhaul Blueprint

#### 1. Root Theme, Window Chrome & Assets (`theme.rs`, `lib.rs`, `pigeon/src/main.rs`)
- Replace `ThemeColors`'s 31 hand-picked hex fields with a thin compatibility adapter backed by `noon::NoonTheme` (`ThemePreference::System | Light | Dark`).
- Wire `window.observe_window_appearance(...)` in `MailWorkspace::new` so switching macOS Light/Dark mode updates Pigeon instantaneously with zero smear.
- Configure `WindowOptions::titlebar` with clean macOS traffic-light integration (`appears_transparent: true`, `traffic_light_position: Some(point(px(14.0), px(16.0)))`) and a `44–52px` top chrome inset matching `--header-h` (`52px`).
- Register `NoonAssetSource` in `pigeon/src/main.rs` (`application().with_assets(noon::NoonAssetSource)`) while also supporting zero-setup `svg().data(...)` in headless tests.
- Mount `<NoonTooltipOverlay />` (`deferred(...).priority(100)`) and `<ToastStack />` (`deferred(...).priority(80)`) once at the root of `MailWorkspace::render`.

#### 2. App Rail (`shell.rs`)
- Width `48px` (top inset below macOS traffic lights), pure `--bg` surface, separated on the right by a `1px` `--border` hairline.
- Top group (`gap: 4px`): `IconButton` (`32×32`, `radius: 10px`, `18px` `noon::Icon`) for Mail (`IconName::Mail`, tip `"Mail"`, kbd `"⌘1"`), Calendar (`IconName::Calendar`, tip `"Calendar"`, kbd `"⌘2"`), `Separator` (`20px` wide), Folder Sidebar toggle (`IconName::PanelLeft`, kbd `"⌘\\"`), My Day toggle (`IconName::Layout`, kbd `"⌘⇧D"`).
- Active state: quiet `--surface-2` background + full `--text` icon color (no saturated blue border box). Inactive: transparent + `--text-2` icon color, hover `--surface-2`.
- Bottom group: Sync status button (`Spinner` while syncing, otherwise `Dot::ok`/`Dot::warn`/`Dot::danger` with hover tooltip showing per-account sync status + kbd `"⌘R"`), Theme switcher (`Sun` / `Moon` / `Monitor` cycling System/Light/Dark), and Add Account (`IconName::Plus`, tip `"Add account"`).

#### 3. Sidebar: Folder Tree & Calendar Sidebar (`folder_tree.rs`)
- Width `240px` (within Noon's `260px` sidebar scale), pure `--bg-sidebar` (`#ffffff`/`#000000`), `1px` right `--border`.
- Header (`height: 48px`, `px: 14px`): `Heading::section("Mail")` (`15px/600`) + trailing `IconButton(IconName::SquarePen)` for quick Compose (`tip("New message", kbd: "C")`).
- Unified mailboxes (no ALL-CAPS `"UNIFIED"` kicker): `32px` height rows (`px: 10px`, `radius: 10px`, `gap: 10px`, `14px` text) with crisp `16px` `noon::Icon` (`Inbox`, `CheckCircle`, `Clock`, `ArrowUpRight`, `FileText`, `Trash`), right-aligned `tabular-nums` count in `--text-3` (`12px`), active row uses `--surface-3` + `500` weight + full `--text`.
- `Separator` (`my: 10px`, `mx: 12px`), followed by per-account sections:
  - Account header row: 8px rounded-square `Dot::project(account_hue)` + `13px/600` account name + subtle `12px` `--text-3` provider tag (`Gmail` / `IMAP`) + `6px` sync `Dot`.
  - Indented `Inbox` and label/folder rows using `IconName::Folder` / `IconName::Hash`.
- **Empty-Account Onboarding**: When `accounts.is_empty()`, replace the cramped sidebar box with a calm `Card` (in the sidebar) AND a centered Noon `EmptyState` in the reading pane (`22px` muted `IconName::Mail`, `15px/600` `"Connect your mail and calendar"`, `13px` `--text-2` `"Add any IMAP/SMTP + CalDAV account. Credentials stay in macOS Keychain."`, monochrome `Button::primary(Size::Lg)` `"Add account"`).
- **Calendar Sidebar**: Pure `--bg-sidebar`, embeds `noon::DatePickerPanel`'s clean month grid (without phrase input), followed by `"Calendars"` (`12px/500` `--text-3`) and toggleable calendar rows using `Dot::project(cal_hue)` + Noon `Checkbox` / checkmark indicator.

#### 4. `[Active | Done | Inline]` Thread List (`thread_list.rs`)
- Width `360px` (Compact) / `560px` (Ultra-Dense 1-line), pure `--bg`, `1px` right `--border`.
- **Header (`px: 16px`, `pt: 12px`, `pb: 10px`, `gap: 10px`)**:
  - Title row: Scope title (`18px/600`, `-0.01em`) + right-aligned `IconButton(IconName::Sliders)` / density toggle (`tip("Compact / 1-line density", kbd: "⌘⇧L")`) and `IconButton(IconName::Command)` (`tip("Command palette", kbd: "⌘K")`). Removes the cluttered `"e Done · d Mode"` text string completely!
  - Search bar: `noon::InputBox` (`36px` height, `10px` radius, leading `15px` `IconName::Search`) + removable `Badge(tone: Secondary)` search chips (`height: 24px`, `IconName::X` dismiss).
  - Inbox Mode Switcher: Full-width `noon::SegmentedControl(size: Sm, full: true)` (`30px` pill track `--surface-2`, `3px` padding, sliding `--segment-bg` pill with `--segment-shadow`) containing `Active 12`, `Done 4`, `Inline` with `tabular-nums`.
- **Thread Rows (Modeled on Noon `TaskRow`)**:
  - Row padding `10px 12px`, inset `6px` horizontally with `radius: 10px` (so hover `--surface-2` and selected `--surface-3` read as crisp rounded Noon list rows rather than harsh full-bleed blue stripes!). Subtle `1px` inset hairline (`mx: 12px`) between non-adjacent unselected rows.
  - **Leading slot**: Noon `Checkbox` (`18px` circle: hairline ring when active, filled `--primary` disc with `--on-primary` tick when Done; clicking triggers Noon's `600ms` completion feedback before archiving in Active mode!). Unread indicator: clean `6px` `Dot::info` cleanly aligned beside sender or checkbox.
  - **Compact 2-Line Hierarchy**:
    - Line 1: `Dot::project(account_hue)` (`8px` rounded square) + Sender (`14px`, `600` unread / `500` read, `--text`) + message count (`12px`, `--text-3`, `tabular-nums`) | right-aligned `IconName::Pin` / `IconName::Star` (only when active) + timestamp (`12px`, `--text-3`, `tabular-nums`).
    - Line 2: Subject (`13px`, `500` unread / `400` read, `--text` or `--text-2` if done with subtle line-through in Inline mode) + muted icons (`Paperclip`, `VolumeOff`) + calendar invite `Badge(tone: Info)` (`RSVP` / `Accepted`).
    - Line 3 (optional single truncated preview line): Snippet (`13px`, `--text-2`, `text_ellipsis()`).
  - **Ultra-Dense 1-Line Mode** (`38px` height, `radius: 10px`): `[16px Checkbox] [6px Unread Dot] [170px Sender + count] [flex_1 Subject — Snippet] [icons + tabular timestamp]`.
  - **Empty State**: Noon `EmptyState` (`IconName::CheckCircle` `22px`, `"All caught up"` / `"No matching messages"`, `"Press D to switch between Active, Done, and Inline."`).
  - **Permanent Delete Flourish**: Emptying or permanently deleting in Trash invokes `noon::util::dissolve` (2px particle sweep + fold) before removing the row.

#### 5. Conversation Reader & Live RSVP Card (`reader.rs`, `webview.rs`)
- Pure `--bg` canvas with **Noon `Page` reading column**: scroll body centers content at `max_w(px(760.0))` with generous horizontal padding (`px: 28px`, `py: 20px`), enforcing the `60–75ch` typography measure for comfortable long-form reading!
- **Sticky Header (`px: 24px`, `py: 14px`, `1px` bottom `--border`)**:
  - Subject in `20px/600` (`--fs-2xl`, `line_height: 1.3`, `-0.01em`) + muted `12px` `--text-3` meta line (`3 messages · Active in Inbox`).
  - **Calm Action Bar** (enforcing ≤3 visible buttons + overflow menu):
    - `Button::outline(Size::Sm)` with `IconName::Reply` `"Reply"`
    - `Button::primary(Size::Sm)` (monochrome black/white!) with `IconName::Check` `"Done"` (or `"Reopen"` when already archived)
    - `DropdownMenu` triggered by `IconButton(IconName::More)` holding `Reply All (A)`, `Forward (F)`, `Snooze (H)`, `'sep'`, `Pin (P)`, `Star (S)`, `Mute (M)`, `Original HTML (V)`, `'sep'`, `Move to Trash (#)` (`tone: Danger`).
- **Attachment Strip**: Subtle `--tint` strip (`px: 24px`, `py: 10px`, `1px` bottom `--border`) with `Badge(tone: Outline)` clickable chips (`IconName::Paperclip`, filename, `tabular-nums` byte size, hover `--surface-2`, tooltip `"Press Space for Quick Look"`).
- **Live Calendar Invite & RSVP Card**:
  - Replace the garish indigo-bordered box with a calm Noon `Card` (`--card-bg`, `1px` `--border`, `16px` radius, `20px` inset, max-width `760px` aligned with the reading column):
  - Header: `IconName::Calendar` (`16px`) + `15px/600` event summary + right-aligned `Badge` (`ok` Accepted / `warn` Tentative / `danger` Declined / `info` Needs Action).
  - Body: `13px` `--text-2` `tabular-nums` date/time range + attendee summary + optional `Alert(tone: Warn)` for conflicts or calendar revision updates (no colored border—faint `--warn-soft` well + `--warn-text` title!).
  - Footer: `SegmentedControl(size: Sm)` or pill `Button` trio (`Accept`, `Tentative`, `Decline`) + optional recurrence scope `SegmentedControl` (`This event` / `All events`).
- **Message Cards**:
  - Noon `Card` (`--card-bg`, `1px` `--border`, `16px` radius, zero drop shadow!).
  - Header (`px: 20px`, `py: 14px`, hover `--tint`): `Avatar(size: Md)` (`32px`) + sender (`14px/600`) + `<email>` (`12px` `--text-3`) + right-aligned `tabular-nums` timestamp (`12px` `--text-3`) + `ChevronDown`/`ChevronRight` indicator when collapsed.
  - Body (`px: 20px`, `pb: 20px`): `14px` body prose at `line_height: 1.6`, `CodeBlock` wells (`--tint`, `1px` `--border`, `10px` radius, mono `12px`), `Alert(tone: Info)` for blocked remote images with `Button::outline(Size::Xs)` `"Load images"` / `"Always allow"`, clean `Button::ghost(Size::Xs)` `"Show quoted text"` disclosures.
- **Sandboxed `WKWebView` (`webview.rs`)**:
  - Inject Noon's exact pure `#ffffff` / `#000000` background, `#0d0d0d` / `#f3f3f3` foreground, `#0051d6` / `#7cbcff` link ink (`--info-text`), and `rgba(0,0,0,0.08)` / `rgba(255,255,255,0.10)` hairline rules into `build_sandboxed_html_document`.

#### 6. Markdown Composer (`composer.rs`)
- Docked pane separated from reader by `1px` `--border-strong` (or pop-out window using full pure `--bg`).
- Header (`py: 12px`, `px: 20px`, `1px` bottom `--border`): `15px/600` mode title (`New message` / `Reply` / `Forward`) + muted `From` account pill with `Dot::project` + right-aligned `Button::ghost(Size::Sm)` (`Cc/Bcc`), `IconButton(IconName::External)` (`Pop out`), `IconButton(IconName::Trash)` (`Discard`).
- Recipient & Subject rows: Clean `1px` bottom hairlines between `To` / `Cc` / `Bcc` / `Subject` (`13px/500` `--text-3` `52px` fixed label), removable `Chip`s (`24px` height, `6px` radius, `--surface-2`), and floating `PopoverSurface` contact autocomplete (`--shadow-md`, `MenuItem` rows with `Avatar(size: Xs)` + name + `MenuHint` email).
- Body: Borderless `MultilineTextInput` (`14px`, `line_height: 1.6`, `min_h: 160px`, pure `--bg`) inside a clean padded editor zone.
- Footer toolbar (`px: 20px`, `py: 12px`, `1px` top `--border`): Left side formatting `IconButton`s (`Bold`, `Italic`, `Link`, `Paperclip` with `Tooltip` shortcuts) + subtle `draft_status` (`12px` `--text-3`); Right side `Button::danger_ghost(Size::Sm)` `"Discard"` + single monochrome `Button::primary(Size::Md)` `"Send"` with `<Kbd>⌘↵</Kbd>`.

#### 7. Day / Work Week / Week / Month Calendar (`calendar_view.rs`)
- Pure `--bg` workspace adopting Noon's `Timeline` aesthetic:
- **Toolbar (`height: 52px`, `px: 20px`, `1px` bottom `--border`)**:
  - Left: `20px/600` date range title (`December 2026`) + `Button::outline(Size::Sm)` `"Today"` + paired `IconButton`s (`ChevronLeft`, `ChevronRight`).
  - Right: `noon::SegmentedControl(size: Sm)` (`Day`, `Work Week`, `Week`, `Month`).
- **Day / Week Time Grid**:
  - Sticky day column headers: muted `12px` weekday (`Mon`) + `tabular-nums` day number; today's number sits in a `24px` monochrome `--primary`/`--on-primary` pill (directly matching Noon `Timeline.module.css:236-241`).
  - Weekend columns take `--tint` shading; hour lines use `1px` `--border`, half-hour lines use `color_mix(--border, 45%, transparent)`.
  - Time gutter (`56px`, pure `--bg`): `11px` `--text-3` `tabular-nums` (`09:00`).
  - Current-time line: crisp `1px` `--danger` (or `--text-2`) line with a `7px` circular leading dot.
  - **Event Blocks**: Replace crude 3px left stripes + thick saturated borders with Noon `Timeline` bars: `radius: 8px` (`--radius-sm`), subtle `16%`-alpha project hue fill (`mix_srgb(cal_hue, 0.16, surface)`), `1px` inset ring (`mix_srgb(cal_hue, 0.36, transparent)`), crisp `12px/500` `--text` title + `11px` `--text-2` `tabular-nums` time, subtle bottom resize grip on hover; declined events drop to `0.45` opacity with line-through; actively dragged event gets `--shadow-lift`.
- **Month Grid**: Pure `--bg` in-month cells, `--tint` out-of-month cells, `1px` `--border` grid lines, `24px` monochrome `--primary` circle on today, compact `20px` event rows (`radius: 6px`, `--c-*-bg` fill, `--c-*-text` text, `Dot::project` swatch — zero left stripes!), and `Button::link` `"+N more"`.
- **Event Detail & Quick-Create Popover**: Noon `PopoverSurface` (`width: 360px`, `radius: 16px`, `--shadow-md`, `padding: 20px`), `Dot::project` + `16px/600` title + `IconButton(IconName::X)`, `tabular-nums` time, conference `Button::outline(Size::Sm)` `"Join meeting"`, `SegmentedControl(size: Sm)` RSVP buttons, and `Button::danger_ghost(Size::Sm)` `"Delete"`.

#### 8. My Day Drawer (`my_day.rs`)
- Width `292px`, pure `--bg`, `1px` left `--border`.
- Header (`height: 52px`, `px: 16px`, `1px` bottom `--border`): `15px/600` `"My Day"` + `12px` `--text-3` `tabular-nums` date + `IconButton(IconName::X)` (`tip("Hide My Day", kbd: "⌘⇧D")`).
- Embedded Noon mini-month (`DatePickerPanel` grid: `32px` rounded-sm cells, `--primary` selected day, `1px` `--border-strong` today ring, `4px` event indicator dot).
- Scrollable agenda (`p: 16px`, `gap: 12px`):
  - Selected Invite Preview (when viewing an invite email): Calm Noon `Card` (`radius: 16px`, `p: 14px`) with `12px/500` `--text-3` `"Meeting invite"` label + status `Badge`, `14px/600` summary, `tabular-nums` time, `Alert(tone: Warn)` if conflicts exist (or `Dot::ok` `"Free during this slot"`), and compact `Button` trio (`Accept` / `Maybe` / `Decline`).
  - Agenda header: `13px/600` `"Today"` (or selected date) + right-aligned `12px` `--text-3` `tabular-nums` count (`3 events`). Zero ALL-CAPS `"TODAY'S AGENDA"`.
  - Agenda cards: Noon `Card` (`radius: 12px`, `p: 12px`, `1px` `--border`, zero left stripe!): top row `Dot::project(cal_hue)` + `12px` `--text-3` `tabular-nums` time + optional `Badge(tone: Warn)` `"Conflict"`; `13px/600` title; optional `12px` `--text-2` location; quiet `Button::outline(Size::Xs)` `"Join"` / `"Accept"`.

#### 9. Command Palette, Account Modal, Snooze Popover & Toasts (`palette.rs`, `account_modal.rs`, `shell.rs`)
- **Command Palette (`palette.rs`)**:
  - Noon `ModalOverlay` (`--overlay`, flat, zero blur) + `ModalSurface` (`width: 540px`, `radius: 20px`, `--shadow-xl`).
  - Edge-to-edge search bar (`height: 44px`, `1px` bottom `--border`, `IconName::Search` + `TextInput` supporting **Noon Choseong fuzzy search**!).
  - Results list (`padding: 6px`, concentric `10px` radius on `MenuItem` rows): `16px` action icon + `14px` command title + `MenuHint` category + `<Kbd>` shortcut pill.
- **Add Account Modal (`account_modal.rs`)**:
  - Noon `Modal` (`width: 520px`, `radius: 20px`, `--shadow-xl`, `padding: 24px`, `18px/600` title `"Add account"`, description `"Connect any standard IMAP/SMTP + CalDAV server."`).
  - One form for every provider: Preset `SegmentedControl(size: Sm)` (`Fastmail`, `iCloud`, `Outlook`, `Custom`), clean `Field` + `Label` + `InputBox` (`36px` height, `10px` radius) grid, `Alert(tone: Danger)` for validation errors, footer `Button::outline("Cancel")` + `Button::primary("Add account")`.
- **Snooze Popover (`shell.rs`)**:
  - Noon `PopoverSurface` (`radius: 16px`, `--shadow-md`, `padding: 6px`) with `MenuItem` presets (`Later today`, `Tomorrow morning`, `Next week`, `MenuSeparator`) + embedded `DatePickerPanel` / `TimePickerPanel` for custom wake times.
- **Toasts (`shell.rs`)**:
  - Centered bottom `noon::ToastStack` (`width: 400px`, `bottom: 24px`): `52px` min-height `--surface` card, `16px` radius, `--shadow-md`, semantic icon (`CheckCircle` / `AlertCircle`), `13px/500` message, `Button::primary(Size::Xs)` (`Undo` / `Undo Send (7s)` with `tabular-nums`), and `24px` `IconButton(IconName::X)`.

### 3.4 End-to-End Visual Verification Loop

After integration, verify Pigeon visually and programmatically before claiming completion:
1. Run `cargo test -p noon` (token parity, WCAG contrast matrix, Choseong, dates, timeline geometry, all 104 SVG parses, GPUI component tests, and `house_rules_audit`).
2. Run `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings`.
3. Launch the native Noon Storybook (`cargo run -p noon --example storybook`) to inspect Light/Dark tokens, WCAG ratios, and all 104 icons side by side.
4. Build and launch `./scripts/package-macos-app.sh` and run `Pigeon.app --demo` in **both Light and Dark macOS appearances**, verifying:
   - App Rail, Sidebar, `[Active | Done | Inline]` Thread List, Reading Pane + RSVP Card, Composer, Calendar Week/Month, My Day Drawer, Command Palette (`⌘K`), Add Account Modal, and Empty-Account Onboarding.
   - Zero clipped text, zero missing glyphs, crisp Retina SVG icons, pure `#ffffff`/`#000000` bases, and smooth `60fps` scrolling.

---

## Part 4 — Parallel Worktree Builder Decomposition

To execute the port and UI overhaul rapidly with **zero merge conflicts**, split the work into **3 clean waves** with strictly disjoint file ownership:

```mermaid
flowchart LR
    M["main + fix/text-rendering-root-cause"] --> W1["Wave 1: feat/noon-crate-foundation\n(Cargo.toml, crates/noon core + 28 base components, pigeon-ui/theme.rs)"]
    W1 --> W2A["Wave 2A: feat/noon-domain-components\n(crates/noon/src/domain/** + storybook)"]
    W1 --> W2B["Wave 2B: feat/ui-chrome-sidebar-list\n(folder_tree.rs, thread_list.rs, text_input.rs, pigeon/main.rs)"]
    W1 --> W2C["Wave 2C: feat/ui-reader-composer\n(reader.rs, composer.rs, webview.rs)"]
    W1 --> W2D["Wave 2D: feat/ui-calendar-myday-overlays\n(calendar_view.rs, my_day.rs, palette.rs, account_modal.rs)"]
    W2A --> W3["Wave 3: feat/ui-shell-integration-audit\n(shell.rs, lib.rs, house_rules_audit.rs, visual QA)"]
    W2B --> W3
    W2C --> W3
    W2D --> W3
```

### Wave 1 — Foundation (Single Worktree, Prerequisite for Wave 2)

- **Branch**: `feat/noon-crate-foundation` (branched off `main` after merging `fix/text-rendering-root-cause`).
- **Exclusive File Ownership**:
  - `Cargo.toml` (add `"crates/noon"` to `members`, `noon = { path = "crates/noon" }` to `[workspace.dependencies]`)
  - `crates/pigeon-ui/Cargo.toml` (add `noon.workspace = true`)
  - `crates/noon/Cargo.toml`
  - `crates/noon/src/{lib.rs,tokens/**,icons/**,util/**,components/**}`
  - `crates/noon/tests/{token_parity_and_contrast.rs,dates_and_geometry_parity.rs,choseong_parity.rs,icons_svg_parse.rs,components_gpui.rs}`
  - `crates/pigeon-ui/src/theme.rs` (bridge `ThemeColors` & `ThemeMode` → `noon::NoonTheme` + `ThemePreference::System | Light | Dark` while keeping existing field names compiling so Wave 2 builders start from a green build!)
- **Exit Gate**: `cargo test -p noon && cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings`.

### Wave 2 — 4 Disjoint Parallel Worktrees (Zero Overlapping Files)

| Worktree Branch | Exclusive Files Owned | Scope of Work |
| --- | --- | --- |
| **`feat/noon-domain-components`** (Worker 2A) | `crates/noon/src/domain/**`, `crates/noon/examples/storybook.rs`, `crates/noon/tests/domain_gpui.rs` | Port all 13 upstream domain components (`Page`, `TaskRow`, `Toast`/`ToastStack`, `SelectionBar`, `QuickAdd`, `Signals`, `CodeBlock`/`CopyField`, `ContextMenu`/`DropdownMenu`, `DatePickerPanel`/`TimePickerPanel`, `ImpactView`, `Timeline` + `geometry.rs`, `WorkspaceMark`, `PhotoEditor`) + runnable native GPUI Storybook example. |
| **`feat/ui-chrome-sidebar-list`** (Worker 2B) | `crates/pigeon-ui/src/folder_tree.rs`, `crates/pigeon-ui/src/thread_list.rs`, `crates/pigeon-ui/src/text_input.rs`, `crates/pigeon/Cargo.toml`, `crates/pigeon/src/main.rs` | Register `NoonAssetSource` in `main.rs`; restyle `TextInput` to Noon `InputBox`; rebuild Folder Tree, Calendar Sidebar, Empty-Account Sidebar Card, and `[Active | Done | Inline]` Thread List with Noon `SegmentedControl`, `Checkbox`, `Icon`, `Badge`, `Dot`, `EmptyState`, and `TaskRow`-grade visual hierarchy. |
| **`feat/ui-reader-composer`** (Worker 2C) | `crates/pigeon-ui/src/reader.rs`, `crates/pigeon-ui/src/composer.rs`, `crates/pigeon-ui/src/webview.rs` | Rebuild Reading Pane (`760px` centered editorial column, Noon `Card` messages, `Avatar`, calm 3-action header + overflow menu, redesigned RSVP `Card` + `Alert` conflict well, `CodeBlock` wells), Markdown Composer (Noon `Field`/`Chip`/`PopoverSurface`/`Button`/`IconButton`), and WKWebView Noon pure-base CSS. |
| **`feat/ui-calendar-myday-overlays`** (Worker 2D) | `crates/pigeon-ui/src/calendar_view.rs`, `crates/pigeon-ui/src/my_day.rs`, `crates/pigeon-ui/src/palette.rs`, `crates/pigeon-ui/src/account_modal.rs` | Rebuild Day/WorkWeek/Week/Month Calendar (`Timeline`-style hairline grid, tinted hue bars without left stripes, `SegmentedControl` view switcher, Noon `PopoverSurface`), My Day Drawer (Noon mini-month + stripe-free `Card` agenda + calm invite preview), Command Palette (Noon `ModalSurface` + Choseong search + `MenuItem`/`Kbd`), and Add Account Modal (`Modal` + `Tabs` + `Field`/`InputBox` + `Alert`). |

> **Merge-Conflict Guarantee**: No two Wave-2 branches edit the same file. Worker 2A works exclusively under `crates/noon/src/domain/` & `examples/`, while Workers 2B, 2C, and 2D consume Wave-1 base components (`Button`, `IconButton`, `Icon`, `Card`, `Badge`, `Chip`, `Dot`, `Avatar`, `Checkbox`, `InputBox`, `Field`, `SegmentedControl`, `Tabs`, `Modal`, `PopoverSurface`, `MenuItem`, `Alert`, `Kbd`, `Separator`, `Spinner`, `NoonTheme`) across strictly disjoint `pigeon-ui` modules.

### Wave 3 — Shell Integration, Domain Wiring & Visual Release Audit (Single Worktree)

- **Branch**: `feat/ui-shell-integration-audit` (branched off `main` after merging Wave 2A–2D).
- **Exclusive File Ownership**:
  - `crates/pigeon-ui/src/shell.rs`
  - `crates/pigeon-ui/src/lib.rs`
  - `crates/noon/tests/house_rules_audit.rs`
  - Minor hookups to Wave-2A domain components (`ToastStack`, `DropdownMenu` in reader header, `DatePickerPanel`/`TimePickerPanel` in snooze popover & calendar sidebar, `dissolve` in Trash permanent delete, `EmptyState` in reader/list).
- **Scope**:
  1. Overhaul `render_app_rail` (`48px` pure base, `noon::IconButton`, `TooltipLayer` shortcuts, monochrome active state).
  2. Wire `window.observe_window_appearance(...)` for automatic macOS Light/Dark switching.
  3. Mount root `NoonTooltipOverlay` and bottom-center `ToastStack` (replacing `render_pending_send_toast`, `render_bottom_toast`, and `status_notice`).
  4. Replace Snooze Popover with Noon `PopoverSurface` + `DatePickerPanel`/`TimePickerPanel`.
  5. Upgrade `titlebar` in `open_main_window` for unified native macOS chrome.
  6. Enable `crates/noon/tests/house_rules_audit.rs` and confirm **0 violations** across `crates/pigeon-ui/src/`.
- **Final Release Verification Gate**:
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace` (all `noon` parity/contrast/SVG/House-Rules tests + all `pim-*` unit/GPUI/WebKit tests)
  - `./scripts/package-macos-app.sh` + `codesign --verify --deep --strict`
  - Visual inspection of `Pigeon.app --demo` in both Light and Dark modes.

---

## Final Shipped Architecture & Verification Status (Phase 5 / Wave-N3)

All waves (`Wave-N1` foundation, `Wave-N2` 4-way parallel domain + `pigeon-ui` redesign, and `Wave-N3` shell integration + live macOS visual QA) are merged and verified on `main`:

- **`crates/noon` (`#![forbid(unsafe_code)]`)**:
  - `src/tokens.rs`, `src/theme.rs`, `src/icons.rs` (104 SVG stroke icons + `Logo` + `PigeonMark`), `src/assets.rs` (`NoonAssetSource`), `src/utils/` (`choseong.rs`, `dates.rs`, `dismiss.rs`, `dissolve.rs`, `motion.rs`).
  - `src/components/`: all 28 base UI primitives (`Alert`, `Avatar`, `Badge`/`Chip`, `Button`/`IconButton`/`TextLink`, `Card`, `Checkbox`, `Combobox`, `Dot`, `EmptyBlock`, `Field`/`Label`/`HelpText`, `Heading`/`SectionHeader`, `InputBox`/`SearchField`/`TextareaChrome`, `Kbd`, `ListRow`, `MenuItem`, `Modal`/`ModalSurface`, `PopoverSurface`, `Progress`, `RadioGroup`, `ScrollContainer`, `SegmentedControl`, `Separator`, `SettingRow`, `Skeleton`, `Spinner`, `Stat`, `Switch`, `Table`, `Tabs`, `Truncate`, `Toolbar`, `Tooltip`).
  - `src/domain/`: all 13 domain components (`Page`/`EmptyState`, `TaskRow`, `Toast`/`ToastStack`, `SelectionBar`, `QuickAdd`, `Signals`, `CodeBlock`, `DropdownMenu`/`ContextMenu`, `DatePickerPanel`/`TimePickerPanel`, `ImpactView`, `Timeline` + `timeline_geometry`, `WorkspaceMark`, `PhotoEditor`) + `house_rules::audit_source_str`.
  - `examples/storybook.rs`: interactive native GPUI Storybook gallery (`cargo check --example storybook -p noon`).
- **`crates/pigeon-ui` + `crates/pigeon` Shell Integration**:
  - Integrated transparent macOS titlebar (`TitlebarOptions { title: None, appears_transparent: true, traffic_light_position: Some(point(px(14.0), px(13.0))) }`) with `38px` hairlined chrome and `86px` traffic-light safe zone.
  - Austere `52px` left rail with prominent monochrome `SquarePen` Compose CTA, pure SVG navigation/pane controls (`surface_3` active tile, zero blue borders, zero emoji/dingbat placeholders), `Spinner` sync indicator, theme switcher, and account connect trigger.
  - Spacious default proportions (`show_my_day_drawer = false` on boot; toggleable via `Cmd+Shift+D` or rail), full-canvas `noon::EmptyState` onboarding when zero accounts exist, centered `noon::ToastStack` Undo / Undo-Send toasts, and whisper-quiet `24px` hairlined status bar.
  - Static enforcement gate `crates/pigeon-ui/tests/noon_house_rules_gate.rs` verifies **0 House-Rules violations** across all `crates/pigeon-ui/src/*.rs` modules.
  - Live macOS window screenshots captured and visually verified across Empty Onboarding Dark, Mail Demo Dark, Mail Demo Light, Calendar Work Week Light, Inline Composer Dark, Command Palette Dark, Live RSVP + My Day Dark, and Connect Account Modal Light.

## Reference Notes

- Upstream repository studied at `/tmp/noon-upstream` (`https://github.com/luvxxxu/noon`, tag/version `noon-ui@0.6.0`, commit inspected on 2026-12-21). Every token value, icon SVG path, algorithm (`dates.ts`, `dissolve.ts`, `geometry.ts`, `Combobox.tsx` Choseong search, `docs/blocks/theme.ts` WCAG contrast), and House Rule documented above was verified directly against the upstream source files.
