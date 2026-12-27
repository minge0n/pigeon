# 05 — Formal GPUI Fork Decision Gate Audit (`TSK-012` / `DEC-001` & `DEC-008`)

> **Audit Date**: December 21, 2026  
> **Evaluated Stack**: Stock `gpui = "=0.3.0"`, `gpui_platform = { version = "=0.3.0", features = ["runtime_shaders"] }`, transitive `gpui_platform_macos = "=0.3.0"` + `gpui_platform_apple = "=0.3.0"`, Rust `1.100.1` (`edition = "2024"`).  
> **Formal Verdict**: **ZERO-FORK v1.0 CERTIFIED** — Ship `gpui-mail` v1.0 on unmodified crates.io `gpui = "=0.3.0"` with **0 LOC** patched in `gpui_platform_macos` or `gpui_platform_apple`.

---

## 1. Executive Decision Summary

Every architectural requirement of `gpui-mail` v1.0—Outlook 4-pane desktop shell, Spark-style Archive-backed `[Active | Done | Inline]` inbox in both Compact (`74px`) and Ultra-Dense 1-Line (`34px`) modes, Hangul-safe single-line and multi-line Markdown composer + search/palette/account inputs, sandboxed macOS `WKWebView` escape hatch with live overlay compositing, native 120 Hz `canvas()` Day/Work-Week/Week/Month calendar, macOS `QLPreviewPanel` Quick Look, and `NSBundle`-guarded `UNUserNotificationCenter` alerts—passes all automated and empirical verification gates on **stock `gpui = "=0.3.0"`**.

| Fork Trigger (`TSK-012`) | Empirical Status on Stock `gpui = "=0.3.0"` | Trigger Fired? | Evidence |
|---|---|---|---|
| **Trigger 1 — Korean Hangul IME Preedit & Commit** (`keyDown:` / `NSTextInputClient` / `Backspace` jamo decomposition / blur & `Cmd+Enter` commit) | **PASS on stock `gpui = "=0.3.0"`** | **No** | `pigeon-core::text_buffer` (`proptest` UTF-16 ↔ UTF-8 fuzzing) + `pigeon-ui::{text_input, composer}` (`EntityInputHandler`, `CTX_IME_COMPOSING` keymap gating, atomic `commit_preedit()` + `NSTextInputContext::discardMarkedText()`) pass all `#[gpui::test]` Hangul preedit, `Backspace` jamo, recipient-chip, and `Cmd+Enter` suites. |
| **Trigger 2 — `WKWebView` Compositing & Z-Order Overlays** (live GPUI overlays above `WKWebView`, unpainted auto-hide, shortcut reservation) | **PASS on stock `gpui = "=0.3.0"`** | **No** | Stock `gpui = "=0.3.0"` ships built-in `gpui::NativeView` (`gpui_platform_macos-0.3.0/src/window.rs`), compositing the recycled `WKWebView` beneath GPUI's Metal punch-through layer with automatic unpainted hide on `Cmd+2`/`v`, `NativeView::set_background`, and `NativeView::reserve_action` (`on_key_down_before_native_view` at line 2290). Verified via `reader_webview_tests` and main-thread `harness = false` `webview_sandbox`. |
| **Trigger 3 — 120 Hz Metal Performance & Virtualization** (`uniform_list` 74px/34px + single-batch `canvas()` calendar + runtime shader compilation) | **PASS on stock `gpui = "=0.3.0"`** | **No** | `uniform_list` renders only visible viewport rows in $O(1)$ stride math for both `74px` Compact and `34px` Ultra-Dense modes using zero-allocation `SharedString` `ThreadRowVm`s; Calendar time-grid paints static hour/half-hour rules + live indicator in one `canvas()` batch; `gpui_platform` `runtime_shaders` compiles Metal shaders at startup with zero Xcode `MetalToolchain` dependency. |

---

## 2. Detailed Empirical Audit of Each Gate Trigger

### 2.1 Trigger 1: Korean Hangul IME Preedit (`NSTextInputClient` ↔ `EntityInputHandler`)

* **Stock `gpui_platform_macos 0.3.0` Inspection**:
  * `gpui_platform_macos-0.3.0/src/window.rs` registers `handle_key_down` (line 2907), `insert_text` (line 3882), and `set_marked_text` (line 3904) directly on `GPUIView`, forwarding UTF-16 ranges to GPUI's `EntityInputHandler`.
  * When a non-modifier text key is pressed while a focused element implements `EntityInputHandler`, `handle_key_down` routes through AppKit `interpretKeyEvents:` (`NSTextInputContext`) when no keymap action intercepts it.
* **Application-Layer Safeguards Verified Above Stock GPUI**:
  1. **Unified UTF-16 ↔ UTF-8 `TextBuffer`** ([crates/pigeon-core/src/text_buffer.rs](../crates/pigeon-core/src/text_buffer.rs)): Shared across Search, `Cmd+K` Palette, Composer Subject/Body/Recipients, Snooze custom time, and the IMAP/CalDAV Add Account modal. Clamps every macOS UTF-16 range to valid UTF-8 char boundaries for 3-byte Hangul syllables and 4-byte surrogate-pair emoji.
  2. **KeyContext Isolation** ([crates/pigeon-ui/src/keymap.rs](../crates/pigeon-ui/src/keymap.rs)): Single-key mail shortcuts (`j`, `k`, `e`, `d`, `r`, `v`, `h`, `m`, `p`, `s`, `u`, `#`, `c`, `space`) are strictly scoped to `(MailList || ReadingPane) && !TextInput && !CommandPalette && !Composer && !AccountModal`. `InputBackspace` / navigation / chip-submit bindings require `TextInput && !ime_composing`, yielding `Backspace` to macOS IME during Hangul jamo composition (`한` → `하` → `ㅎ`).
  3. **Atomic Idempotent Commit-on-Blur / Commit-on-Send** ([crates/pigeon-ui/src/text_input.rs](../crates/pigeon-ui/src/text_input.rs) & [crates/pigeon-ui/src/composer.rs](../crates/pigeon-ui/src/composer.rs)): `commit_preedit()` clears `marked_range` atomically and calls `NSTextInputContext::currentInputContext().discardMarkedText()` in the same main-thread turn, preventing dropped final syllables or duplicate insertion (`안녕하세요요`).
  4. **NFD → NFC Normalization**: `pigeon_core::model::normalize_filename_nfc` normalizes all composer attachments and Quick Look staged filenames (`회의록-2026-12.pdf`).
* **Gate Outcome**: Zero fork required.

### 2.2 Trigger 2: `WKWebView` Compositing, Z-Order & Security Sandbox

* **Stock `gpui 0.3.0` Inspection**:
  * Stock `gpui = "=0.3.0"` provides `gpui::NativeView`, which mounts an AppKit `NSView` beneath GPUI's Metal punch-through layer so deferred overlays (`Cmd+K` Command Palette, Snooze Picker, Add Account Modal, Calendar Popovers) composite cleanly *above* the live `WKWebView` without asynchronous `takeSnapshotWithConfiguration:` IPC or blank-frame flashes.
  * `NativeView` automatically hides the underlying `NSView` whenever `WebViewSlotElement` is omitted from a frame (e.g., pressing `V` to return to Native AST or `Cmd+2` to switch to Calendar), and exposes `NativeView::reserve_action::<A>()` backed by `on_key_down_before_native_view` (`gpui_platform_macos-0.3.0/src/window.rs:2290`) so mail shortcuts remain responsive while `WKWebView` has AppKit focus.
* **Application-Layer Verification** ([crates/pigeon-ui/src/webview.rs](../crates/pigeon-ui/src/webview.rs) & [crates/pigeon-ui/tests/webview_sandbox.rs](../crates/pigeon-ui/tests/webview_sandbox.rs)):
  * Single recycled `WKWebView` per window; 6-point security sandbox (`allowsContentJavaScript = false`, isolated `gpui-mail-bridge` `WKContentWorld`, strict CSP, generation-stamped cancellable `WKURLSchemeHandler`, ephemeral `nonPersistentDataStore()`, navigation lockdown + `mailto:` → Composer).
  * Main-thread `harness = false` `webview_sandbox` integration tests pass cleanly under `cargo test --workspace`.
* **Gate Outcome**: Zero fork required for v1.0 single-message `WebViewSlot`. *(Note: `gpui_platform_apple-0.3.0/src/metal_renderer.rs:1216` still asserts `pixel_format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` in `draw_surfaces`, which is only relevant if a future v1.1+ milestone opts into offscreen BGRA `IOSurface` multi-message inline HTML tiles; see §3 Playbook B.)*

### 2.3 Trigger 3: 120 Hz Metal Performance & Desktop Chrome

* **Thread List Virtualization** ([crates/pigeon-ui/src/thread_list.rs](../crates/pigeon-ui/src/thread_list.rs)):
  * Both `ThreadListDensity::CompactTwoLine` (`74px`) and `ThreadListDensity::UltraDenseOneLine` (`34px`) run on GPUI `uniform_list` with distinct element IDs (`thread-uniform-list-compact` / `thread-uniform-list-dense`) for instant stride recalculation and $O(1)$ scroll indexing over pre-computed `SharedString` `ThreadRowVm`s.
  * SQLite reads run off the foreground thread against `StoreReadPool` (`query_only = ON`, `< 0.5 ms` partial-index scans), and triage writes mutate Frame-0 view models optimistically before queuing onto the dedicated `StoreWriter` thread.
* **Calendar Canvas Batching** ([crates/pigeon-ui/src/calendar_view.rs](../crates/pigeon-ui/src/calendar_view.rs)):
  * Day, Work-Week, and Week views paint all 24-hour/half-hour rules, working-hour shading, and the 60s current-time indicator in a single GPUI `canvas()` batch, keeping Taffy node counts minimal.
* **macOS Desktop Integration** ([crates/pigeon/src/quicklook.rs](../crates/pigeon/src/quicklook.rs) & [crates/pigeon/src/notifications.rs](../crates/pigeon/src/notifications.rs)):
  * `QLPreviewPanel` integrates directly via `objc2-quick-look-ui = "0.3.2"` with a retained main-thread `QLPreviewPanelDataSource`, without patching `gpui_platform_macos`.
  * `UNUserNotificationCenter` integrates via `objc2-user-notifications = "0.3.2"` guarded by `NSBundle::mainBundle().bundleIdentifier().is_some()` (mirroring `gpui_platform_macos-0.3.0/src/system_notifications.rs:106`) so unbundled `cargo run` / `cargo test` binaries never throw `NSInternalInconsistencyException`.
* **Gate Outcome**: Zero fork required.

---

## 3. Contingent `<300 LOC` `[patch.crates-io]` Playbook (If a Future Trigger Fires)

If an upstream macOS release, GPUI upgrade, or post-v1.0 requirement triggers one of the three fork conditions, apply **strictly** a surgical `<300 LOC` patch targeting `gpui_platform_macos` / `gpui_platform_apple` (never obsolete `gpui_macos 0.1.1`) via root `Cargo.toml`:

```toml
# Only enable if a verified trigger below fires (keep total diff strictly < 300 LOC).
[patch.crates-io]
gpui_platform_macos = { git = "https://github.com/<owner>/gpui.git", rev = "<audited-sha>" }
gpui_platform_apple = { git = "https://github.com/<owner>/gpui.git", rev = "<audited-sha>" }
```

### Playbook A — Hangul `keyDown:` / `NSTextInputClient` Preedit Regression (~25–45 LOC)
* **Target**: `gpui_platform_macos/src/window.rs` (`handle_key_down` around lines 2907–3115).
* **Symptom**: A future macOS/GPUI update dispatches `Backspace` or a key-equivalent action *before* `NSTextInputContext::handleEvent:` while `hasMarkedText()` is true, breaking Hangul jamo decomposition (`한` → `하` → `ㅎ`).
* **Surgical Fix**: Before invoking `run_callback(PlatformInput::KeyDown(...))` for non-`Cmd`/`Ctrl` editing keys (`Backspace`, `Escape`, `Return`), check `input_handler.marked_text_range().is_some()` and forward directly to `[NSView interpretKeyEvents:]` so AppKit completes jamo decomposition before GPUI sees the key.

### Playbook B — Zero-Copy BGRA `IOSurface` Tiled WebView Surfaces (~120–180 LOC)
* **Target**: `gpui_platform_apple/src/metal_renderer.rs` (`draw_surfaces` lines 1184–1260 and `shaders.metal`).
* **Symptom**: Post-v1.0 feature requires embedding offscreen `WKWebView` tiles inside a single unified multi-message GPUI scroll view at 120 Hz without CPU `CGImage` RGBA copies.
* **Surgical Fix**:
  1. Relax the assertion at `metal_renderer.rs:1216` to accept both `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` (bi-planar YUV) and `kCVPixelFormatType_32BGRA` (single-plane BGRA `IOSurface`).
  2. Add a single-plane BGRA fragment shader entry point alongside the YUV shader in `metal_renderer.rs` / `shaders.metal`.
  3. Retain both the `CVPixelBuffer` and `CVMetalTexture` inside an `MTLCommandBuffer::addCompletedHandler` block so Metal never samples recycled `IOSurface` memory while the GPU frame is in flight.

### Playbook C — `NativeView` Compositor / Hit-Test Edge Case (~30–60 LOC)
* **Target**: `gpui_platform_macos/src/window.rs` (`native_views` punch-through & `on_key_down_before_native_view`).
* **Symptom**: A macOS AppKit update alters `CALayer` punch-through ordering or swallows a reserved shortcut over `WKWebView`.
* **Surgical Fix**: Adjust the `CAMetalLayer` sublayer z-order / `performKeyEquivalent:` interception in `MacWindow`, keeping the patch isolated to `gpui_platform_macos` with an accompanying `harness = false` regression test in `crates/pigeon-ui/tests/webview_sandbox.rs`.

### Mandatory Fork Governance Rules
1. Never fork `gpui_macos` (`0.1.1` on crates.io is obsolete); always patch `gpui_platform_macos` (`=0.3.0`+) and/or `gpui_platform_apple`.
2. Total patch diff must remain strictly **< 300 LOC**, tracked against an exact upstream commit SHA (`rev = "..."`).
3. Every patch hunk must link to a failing automated regression test before merge and be dropped immediately once fixed upstream.
