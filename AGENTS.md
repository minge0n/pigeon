# Pigeon Agent Instructions

Rules below cover non-discoverable workflow, routing, linting, and macOS QA constraints.

## 1. Plan in `spec-graph` Before Coding

Before writing implementation code for any feature, bugfix wave, or architectural change:

1. Update `.spec-graph/` first:
   - `arch` entities: `REQ`, `ACT`, `API`, `TST`, `DEC`, `STT`, `RSK`, `XCT`. `spec-graph` has no module type, so a crate or module is an `API` entity whose `metadata.paths` lists its real repository paths; a `TST` lists its test files the same way.
   - `exec` entities: `PLN`, `PHS`, `TSK`. Statuses are `draft`, `active`, `deprecated`, `resolved`. Planned work stays `draft`; start a phase with `spec-graph phase next --activate`.
   - `mapping` layer: `covers` and `delivers` edges from each `TSK` to the `arch` entities it changes.
2. Validate the graph before editing source files (`spec-graph` may be in `~/.local/bin/spec-graph`):
   ```bash
   spec-graph validate --layer all   # must report 0 issues; rebuilds gitignored graph.db on fresh worktrees
   spec-graph doctor                 # must pass 11/11 checks
   ```
3. After implementation, save raw command outputs under `.spec-graph/evidence/` for each completed deliverable, with local paths and signing identities redacted (`.spec-graph/evidence/README.md`).
4. Never mark a `TSK` or `PHS` resolved while deliverables fail checks, lack `delivers` edges, or have an empty `qa[].evidence`.
5. An acceptance test must drive the production path (for sync, the `AccountCoordinator`). A test of a helper that production never calls does not count (`DEC-010`).

## 2. Model Routing — Strict 3-Way Split

- **Frontend UI -> Claude** (`claudeAgent`, e.g. `claude-opus-5-6`): all GPUI components, layout, styling, animations, design-system, and interaction work in `crates/noon`, `crates/pigeon-ui`, and windowing/menus/native chrome in `crates/pigeon`.
- **All non-frontend work -> Gemini** (`antigravity` `gemini-4-neon`, `gemini-4-carbon`, `gemini-helium`): `crates/pigeon-core`, `crates/pigeon-store`, `crates/pigeon-connector`, `crates/pigeon-updater`, CLI/bootstrap, `.spec-graph/` planning and merges, CI workflows, `scripts/`, packaging/signing/notarization, GitHub/repo ops, and backend/protocol debugging. Never route ordinary non-frontend implementation or merge tasks to Claude Opus.
- **Verification / Audit (`verifier`) -> Claude Opus 5.6** (`claudeAgent` `claude-opus-5-6`, `effort: "high"` or `"xhigh"` — do not use `claude-fable-5-2`): mandatory independent read-only verification and audit before any phase, milestone, or release is marked complete or shipped.
- **Model replacement rule**: Anywhere `claude-fable-5-2` was previously used or specified, `claude-opus-5-6` can replace it and is preferred over `claude-fable-5-2`.

## 3. Linting & Verification Gates

Run the workspace gate before completing work:

```bash
./scripts/check.sh               # full gate (pre-commit checks + cargo test --workspace)
./scripts/check.sh --pre-commit  # fast incremental gate
```

**Mandatory Claude Opus 5.6 Verification Gate**:
- No phase, milestone, or release may be marked complete or shipped until `./scripts/check.sh` passes **AND** an independent read-only **Claude Opus 5.6 (`claude-opus-5-6`, `effort: "high"` or `"xhigh"` — do not use `claude-fable-5-2`)** verification audit returns `CLEAN_PASS`.
- Any findings from the Opus verification audit must be planned in `.spec-graph/`, fixed by the appropriate Frontend (Claude) or Non-Frontend (Gemini) builder, and re-audited by a fresh Claude Opus 5.6 verifier run.

One-time local git hook setup (wires `.githooks/pre-commit` to `./scripts/check.sh --pre-commit`, `.githooks/commit-msg` to `./scripts/check-commit-msg.sh --file`, and `.githooks/pre-push` to the full locked `./scripts/check.sh` plus `shellcheck` and `actionlint`). Never pass `--no-verify` to `git commit` or `git push`:

```bash
./scripts/install-git-hooks.sh
```

Enforced layers:
- **Formatting**: `cargo fmt --all -- --check` (`rustfmt.toml`, Rust 2024).
- **Clippy & Rust lints**: `cargo clippy --workspace --all-targets -- -D warnings` + `cargo check --example storybook -p noon`. Root `Cargo.toml` denies `unused_must_use`, `clippy::dbg_macro`, `clippy::todo`, `clippy::unimplemented`, `clippy::await_holding_lock`, and `clippy::undocumented_unsafe_blocks`.
- **`unsafe` containment**: `#![forbid(unsafe_code)]` in `noon`, `pigeon-core`, `pigeon-store`, `pigeon-connector`, `pigeon-updater`; `#![deny(unsafe_code)]` in `pigeon-ui` and `pigeon` where every `#[allow(unsafe_code)]` FFI block requires a `// SAFETY:` justification.
- **Noon House-Rules UI linter**: `cargo test -p noon --test house_rules_lint` and `cargo test -p pigeon-ui --test noon_house_rules_gate` scan UI crates for raw hex colors (outside `crates/noon/src/tokens.rs`), emoji glyphs, fractional or `<11px` font sizes, left-edge colored card stripes, and icons `>24px`.
- **Commit messages**: `.githooks/commit-msg` (on every `git commit`), `./scripts/check.sh`, and CI run `./scripts/check-commit-msg.sh --since-baseline` to enforce Conventional Commits 1.0.0 on all commits after baseline `8d03175`.
- **Main-thread macOS harnesses**: `crates/pigeon-ui/tests/webview_sandbox.rs` (`WKWebView`) and `crates/pigeon/tests/platform_text_rendering.rs` (CoreText) use `harness = false` because `libtest` worker threads abort `MainThreadMarker` / AppKit calls. Keep AppKit/WebKit/CoreText tests in `harness = false` targets and covered by `cargo test --workspace`.

## 4. Commit History & Conventional Commits

- **Granular Atomic Commits**: Make small, self-contained commits for each logical change (for example, separate schema/model, connector, UI wiring, and docs/spec changes when distinct) rather than dumping a full feature wave into one commit or `--squash`-flattening multi-task branches onto `main`. Every commit must compile and pass pre-commit checks.
- **Conventional Commits 1.0.0 Format** (enforced by `.githooks/commit-msg`, `./scripts/check.sh`, and CI):
  `<type>(<optional-scope>)<!?>: <description>`
  - Allowed `<type>`: `feat`, `fix`, `refactor`, `perf`, `test`, `docs`, `build`, `ci`, `chore`, `style`, `revert`.
  - Optional `<scope>`: lowercase `[a-z0-9][a-z0-9._/-]*` (e.g., `imap`, `graph`, `gmail`, `calendar`, `composer`, `noon`, `store`, `updater`, `dmg`, `spec`, `ci`).
  - `<description>`: concise imperative summary (`>= 3` chars, full header `<= 72` chars); start with lowercase ASCII unless starting with an uppercase acronym or proper noun (`IMAP`, `OAuth`, `GPUI`, `SQLite`, `CalDAV`); no trailing period; no vague placeholders (`wip`, `fix`, `update`, `changes`, `stuff`, `temp`).
  - Optional body/footer: if present, line 2 MUST be blank; body explains *why* (not a file list); mark breaking changes with `!` or a `BREAKING CHANGE: ` footer.
  - Standard git-generated `Merge branch '...'` and `Merge remote-tracking branch '...'` commits are permitted when preserving branch history without squashing.

## 5. macOS Live QA & Zero-Focus-Theft

Never steal keyboard or window focus from the user on macOS:
- Default to headless `#[gpui::test]` or offscreen verification.
- When launching the app for QA, pass `--qa-background` or set `PIGEON_QA_BACKGROUND=1` so every window opens with `WindowOptions { show: false, focus: false, .. }`. `./scripts/capture-window-screenshot.sh` also sets `PIGEON_QA_SCREENSHOT=1`, which shows the windows on a secondary monitor only.
- Never call `cx.activate(true)` in QA flows, never run `open` without `-g`, and never inject global `.cghidEventTap` events.

## 6. Workspace Crate Map

| Crate | Boundary | `unsafe` Policy | Model Routing |
| --- | --- | --- | --- |
| `crates/pigeon-core` | Pure domain models, MIME/HTML sanitization, iCal/iTIP, recurrence, JWZ threading | `forbid` | **Gemini** |
| `crates/pigeon-store` | SQLite store, FTS/queries, outbox, blob store, macOS Keychain vault | `forbid` | **Gemini** |
| `crates/pigeon-connector` | IMAP/SMTP, CalDAV, image proxy, sync coordinator, account verification | `forbid` | **Gemini** |
| `crates/pigeon-updater` | Signed release manifest verification, staged updates, `pigeon-release-signer` CLI | `forbid` | **Gemini** |
| `crates/noon` | Design tokens, GPUI component library, SVG icons, House-Rules linter, `storybook` | `forbid` | **Claude** |
| `crates/pigeon-ui` | Mail/Calendar/Composer GPUI views, `WKWebView` sandbox (`NativeView`), shortcuts | `deny` (`// SAFETY:`) | **Claude** |
| `crates/pigeon` | `pigeon` binary, app bootstrap, menus/windowing, Quick Look, notifications, power events | `deny` (`// SAFETY:`) | **Claude** (UI/windowing/menus) / **Gemini** (CLI/bootstrap) |
