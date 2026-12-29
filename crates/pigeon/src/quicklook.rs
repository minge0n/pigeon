#[cfg(any(not(target_os = "macos"), test))]
use std::ffi::OsString;
#[cfg(any(not(target_os = "macos"), test))]
use std::path::Path;
use std::path::PathBuf;
#[cfg(not(target_os = "macos"))]
use std::process::{Command, Stdio};

use pigeon_core::model::normalize_filename_nfc;
use pigeon_ui::{QuickLookPresenter, StagedAttachmentPreview};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickLookOutcome {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    PresentedNative,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    OpenedExternal,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    RevealedParentDir,
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    HeadlessSkipped,
}

#[cfg(any(not(target_os = "macos"), test))]
const SAFE_EXTERNAL_PREVIEW_EXTENSIONS: &[&str] = &[
    "pdf", "png", "jpg", "jpeg", "gif", "webp", "bmp", "txt", "csv", "tsv", "md", "log", "json",
];

#[cfg(any(not(target_os = "macos"), test))]
fn is_safe_external_preview_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            SAFE_EXTERNAL_PREVIEW_EXTENSIONS
                .iter()
                .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        })
}

#[cfg(any(not(target_os = "macos"), test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum ViewerLaunch {
    Args {
        program: &'static str,
        args: Vec<OsString>,
    },
    WindowsExplorerRawArg {
        raw_arg: String,
    },
}

// explorer.exe splits unquoted arguments on commas as well as whitespace, whereas Command::arg
// only quotes whitespace. Reject quote/control characters before wrapping in raw_arg quotes.
#[cfg(any(not(target_os = "macos"), test))]
fn windows_explorer_raw_arg(path: &Path, select: bool) -> Option<String> {
    let path_str = path.to_str()?;
    if path_str.is_empty()
        || path_str.ends_with('\\')
        || path_str.chars().any(|c| c == '"' || c.is_control())
    {
        return None;
    }
    if select {
        Some(format!("/select,\"{path_str}\""))
    } else {
        Some(format!("\"{path_str}\""))
    }
}

#[cfg(any(not(target_os = "macos"), test))]
fn external_viewer_spec(os: &str, path: &Path) -> Option<(ViewerLaunch, QuickLookOutcome)> {
    if is_safe_external_preview_path(path) {
        return match os {
            "windows" => windows_explorer_raw_arg(path, false).map(|raw_arg| {
                (
                    ViewerLaunch::WindowsExplorerRawArg { raw_arg },
                    QuickLookOutcome::OpenedExternal,
                )
            }),
            "linux" | "freebsd" => Some((
                ViewerLaunch::Args {
                    program: "xdg-open",
                    args: vec![path.as_os_str().to_os_string()],
                },
                QuickLookOutcome::OpenedExternal,
            )),
            _ => None,
        };
    }

    match os {
        "windows" => windows_explorer_raw_arg(path, true).map(|raw_arg| {
            (
                ViewerLaunch::WindowsExplorerRawArg { raw_arg },
                QuickLookOutcome::RevealedParentDir,
            )
        }),
        "linux" | "freebsd" => path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(|parent| {
                (
                    ViewerLaunch::Args {
                        program: "xdg-open",
                        args: vec![parent.as_os_str().to_os_string()],
                    },
                    QuickLookOutcome::RevealedParentDir,
                )
            }),
        _ => None,
    }
}

const QUICKLOOK_USER_ERROR: &str = "Couldn't open the attachment. Try again.";
#[cfg(not(target_os = "macos"))]
const QUICKLOOK_UNSAFE_PREVIEW_ERROR: &str =
    "Preview isn't available for this file type. Save the attachment to open it.";

pub fn prepare_quicklook_paths(items: &[StagedAttachmentPreview]) -> Result<Vec<PathBuf>, String> {
    if items.is_empty() {
        tracing::warn!("no attachments staged for Quick Look");
        return Err(QUICKLOOK_USER_ERROR.to_string());
    }

    let mut paths = Vec::with_capacity(items.len());
    for item in items {
        let normalized_name = normalize_filename_nfc(&item.nfc_filename);
        if normalized_name != item.nfc_filename {
            tracing::warn!(
                filename = %item.nfc_filename,
                "attachment filename is not NFC-normalized"
            );
            return Err(QUICKLOOK_USER_ERROR.to_string());
        }
        if !item.local_path.exists() {
            tracing::warn!(
                path = %item.local_path.display(),
                "staged attachment file does not exist"
            );
            return Err(QUICKLOOK_USER_ERROR.to_string());
        }
        let Some(disk_name) = item.local_path.file_name().and_then(|n| n.to_str()) else {
            tracing::warn!(
                path = %item.local_path.display(),
                "staged attachment path has non-UTF-8 filename"
            );
            return Err(QUICKLOOK_USER_ERROR.to_string());
        };
        if normalize_filename_nfc(disk_name) != disk_name {
            tracing::warn!(
                filename = %disk_name,
                "staged file path on disk is not NFC-normalized"
            );
            return Err(QUICKLOOK_USER_ERROR.to_string());
        }
        paths.push(item.local_path.clone());
    }

    Ok(paths)
}

#[derive(Debug, Default)]
pub struct MacOsQuickLookPresenter;

impl MacOsQuickLookPresenter {
    pub fn new() -> Self {
        Self
    }

    pub fn present_with_outcome(
        &self,
        items: &[StagedAttachmentPreview],
        selected_index: usize,
    ) -> Result<QuickLookOutcome, String> {
        let paths = prepare_quicklook_paths(items)?;
        let clamped_index = selected_index.min(paths.len().saturating_sub(1));

        #[cfg(target_os = "macos")]
        {
            macos_panel::present_paths(&paths, clamped_index)
        }

        #[cfg(not(target_os = "macos"))]
        {
            open_in_external_viewer(&paths[clamped_index])
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn reap_child_in_background(mut child: std::process::Child, program: &'static str) {
    if let Err(err) = std::thread::Builder::new()
        .name("pigeon-quicklook-reaper".to_string())
        .spawn(move || {
            let _ = child.wait();
        })
    {
        tracing::warn!(program, error = %err, "failed spawning child reaper thread");
    }
}

#[cfg(target_os = "windows")]
fn windows_explorer_path() -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("SYSTEMROOT"))
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("explorer.exe")
}

#[cfg(not(target_os = "macos"))]
fn open_in_external_viewer(path: &Path) -> Result<QuickLookOutcome, String> {
    #[cfg(not(target_os = "windows"))]
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        tracing::debug!(
            path = %path.display(),
            "no GUI display session active; skipping external attachment viewer"
        );
        return Ok(QuickLookOutcome::HeadlessSkipped);
    }

    let Some((launch, outcome)) = external_viewer_spec(std::env::consts::OS, path) else {
        return Err(QUICKLOOK_UNSAFE_PREVIEW_ERROR.to_string());
    };

    let (program, mut command) = match launch {
        ViewerLaunch::Args { program, args } => {
            #[cfg(not(target_os = "windows"))]
            if outcome == QuickLookOutcome::RevealedParentDir
                && !args.first().is_some_and(|dir| Path::new(dir).is_dir())
            {
                return Err(QUICKLOOK_UNSAFE_PREVIEW_ERROR.to_string());
            }
            let mut cmd = Command::new(program);
            cmd.args(args);
            (program, cmd)
        }
        ViewerLaunch::WindowsExplorerRawArg { raw_arg } => {
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;

                let mut cmd = Command::new(windows_explorer_path());
                cmd.raw_arg(raw_arg);
                ("explorer.exe", cmd)
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = raw_arg;
                return Err(QUICKLOOK_UNSAFE_PREVIEW_ERROR.to_string());
            }
        }
    };

    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| {
            tracing::warn!(program, path = %path.display(), error = %err, "failed launching OS attachment viewer");
            QUICKLOOK_USER_ERROR.to_string()
        })?;
    reap_child_in_background(child, program);
    Ok(outcome)
}

impl QuickLookPresenter for MacOsQuickLookPresenter {
    fn present_files(
        &self,
        items: &[StagedAttachmentPreview],
        selected_index: usize,
    ) -> Result<(), String> {
        self.present_with_outcome(items, selected_index).map(|_| ())
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos_panel {
    use std::cell::RefCell;
    use std::path::PathBuf;

    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_app_kit::NSWindow;
    use objc2_foundation::{NSInteger, NSObject, NSObjectProtocol, NSString, NSURL};
    use objc2_quick_look_ui::{QLPreviewItem, QLPreviewPanel, QLPreviewPanelDataSource};

    use super::QuickLookOutcome;

    struct QuickLookDataSourceIvars {
        urls: RefCell<Vec<Retained<NSURL>>>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing invariants; GpuiMailQuickLookDataSource has no Drop.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = QuickLookDataSourceIvars]
        struct GpuiMailQuickLookDataSource;

        unsafe impl NSObjectProtocol for GpuiMailQuickLookDataSource {}

        unsafe impl QLPreviewPanelDataSource for GpuiMailQuickLookDataSource {
            #[unsafe(method(numberOfPreviewItemsInPreviewPanel:))]
            fn number_of_preview_items(&self, _panel: Option<&QLPreviewPanel>) -> NSInteger {
                self.ivars().urls.borrow().len() as NSInteger
            }

            #[unsafe(method_id(previewPanel:previewItemAtIndex:))]
            fn preview_item_at_index(
                &self,
                _panel: Option<&QLPreviewPanel>,
                index: NSInteger,
            ) -> Option<Retained<ProtocolObject<dyn QLPreviewItem>>> {
                if index < 0 {
                    None
                } else {
                    let urls = self.ivars().urls.borrow();
                    urls.get(index as usize)
                        .map(|url| ProtocolObject::from_retained(url.clone()))
                }
            }
        }
    );

    impl GpuiMailQuickLookDataSource {
        fn new(mtm: MainThreadMarker) -> Retained<Self> {
            let this = mtm.alloc::<Self>().set_ivars(QuickLookDataSourceIvars {
                urls: RefCell::new(Vec::new()),
            });
            // SAFETY: NSObject::init is the designated initializer for superclass NSObject.
            unsafe { msg_send![super(this), init] }
        }

        fn set_urls(&self, urls: Vec<Retained<NSURL>>) {
            *self.ivars().urls.borrow_mut() = urls;
        }
    }

    thread_local! {
        // QLPreviewPanel::setDataSource is unretained; keep the Objective-C data source alive on the main thread.
        static DATA_SOURCE: RefCell<Option<Retained<GpuiMailQuickLookDataSource>>> =
            const { RefCell::new(None) };
    }

    pub fn present_paths(
        paths: &[PathBuf],
        selected_index: usize,
    ) -> Result<QuickLookOutcome, String> {
        let Some(mtm) = MainThreadMarker::new() else {
            tracing::debug!(
                count = paths.len(),
                "QuickLook invoked off main thread (headless/test context); skipping native panel"
            );
            return Ok(QuickLookOutcome::HeadlessSkipped);
        };

        let urls: Vec<Retained<NSURL>> = paths
            .iter()
            .map(|p| {
                let path_str = NSString::from_str(&p.to_string_lossy());
                NSURL::fileURLWithPath(&path_str)
            })
            .collect();

        let data_source = DATA_SOURCE.with(|slot| {
            let mut guard = slot.borrow_mut();
            let ds = guard
                .get_or_insert_with(|| GpuiMailQuickLookDataSource::new(mtm))
                .clone();
            ds.set_urls(urls);
            ds
        });

        // SAFETY: Called strictly on the AppKit main thread (verified by MainThreadMarker);
        // `data_source` is retained in the main-thread `DATA_SOURCE` thread-local for the lifetime of the panel.
        unsafe {
            let Some(panel) = QLPreviewPanel::sharedPreviewPanel(mtm) else {
                tracing::warn!("QLPreviewPanel::sharedPreviewPanel returned nil");
                return Err(super::QUICKLOOK_USER_ERROR.to_string());
            };
            let ds_proto = ProtocolObject::from_ref(&*data_source);
            panel.setDataSource(Some(ds_proto));
            panel.setCurrentPreviewItemIndex(selected_index as NSInteger);
            panel.reloadData();

            let window: &NSWindow = &panel;
            if window.isVisible() {
                panel.refreshCurrentPreviewItem();
            } else {
                window.makeKeyAndOrderFront(None);
            }
        }

        Ok(QuickLookOutcome::PresentedNative)
    }
}

#[cfg(test)]
mod tests {
    use pigeon_core::model::{AttachmentId, normalize_filename_nfc};
    use pigeon_ui::StagedAttachmentPreview;
    use tempfile::TempDir;
    use unicode_normalization::UnicodeNormalization;

    use super::{
        MacOsQuickLookPresenter, QuickLookOutcome, ViewerLaunch, external_viewer_spec,
        prepare_quicklook_paths, windows_explorer_raw_arg,
    };

    #[test]
    fn quicklook_validates_nfc_korean_attachment_paths_and_skips_headless_safely() {
        let dir = TempDir::new().expect("tempdir");
        let nfc_name: String = "회의록-최종-2026.pdf".nfc().collect();
        let file_path = dir.path().join(&nfc_name);
        std::fs::write(&file_path, b"%PDF-1.4\n% test\n").expect("write staged pdf");

        let staged = StagedAttachmentPreview {
            attachment_id: AttachmentId::new_v7(),
            nfc_filename: normalize_filename_nfc(&nfc_name),
            mime_type: "application/pdf".to_string(),
            local_path: file_path.clone(),
        };

        let paths = prepare_quicklook_paths(std::slice::from_ref(&staged))
            .expect("NFC staged file must validate");
        assert_eq!(paths, vec![file_path]);

        let presenter = MacOsQuickLookPresenter::new();
        let outcome = presenter
            .present_with_outcome(&[staged], 0)
            .expect("headless cargo test invocation must degrade cleanly");
        assert_eq!(outcome, QuickLookOutcome::HeadlessSkipped);
    }

    #[test]
    fn quicklook_rejects_nfd_filename_and_missing_files() {
        let dir = TempDir::new().expect("tempdir");
        let nfd_name: String = "회의록.pdf".nfd().collect();
        let nfd_staged = StagedAttachmentPreview {
            attachment_id: AttachmentId::new_v7(),
            nfc_filename: nfd_name,
            mime_type: "application/pdf".to_string(),
            local_path: dir.path().join("missing.pdf"),
        };
        assert_eq!(
            prepare_quicklook_paths(&[nfd_staged]),
            Err("Couldn't open the attachment. Try again.".to_string())
        );

        let missing = StagedAttachmentPreview {
            attachment_id: AttachmentId::new_v7(),
            nfc_filename: "missing.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            local_path: dir.path().join("does-not-exist.pdf"),
        };
        assert_eq!(
            prepare_quicklook_paths(&[missing]),
            Err("Couldn't open the attachment. Try again.".to_string())
        );
    }

    #[test]
    fn external_viewer_spec_allows_safe_previews_and_reveals_unsafe_files_instead_of_executing() {
        let safe_pdf = std::path::Path::new("/tmp/stage/report.PDF");
        assert_eq!(
            external_viewer_spec("windows", safe_pdf),
            Some((
                ViewerLaunch::WindowsExplorerRawArg {
                    raw_arg: "\"/tmp/stage/report.PDF\"".to_string(),
                },
                QuickLookOutcome::OpenedExternal,
            ))
        );
        assert_eq!(
            external_viewer_spec("linux", safe_pdf),
            Some((
                ViewerLaunch::Args {
                    program: "xdg-open",
                    args: vec![safe_pdf.as_os_str().to_os_string()],
                },
                QuickLookOutcome::OpenedExternal,
            ))
        );
        assert_eq!(external_viewer_spec("macos", safe_pdf), None);

        for name in [
            "invoice.exe",
            "invoice.pdf.exe",
            "run.bat",
            "run.cmd",
            "setup.msi",
            "script.ps1",
            "macro.vbs",
            "payload.js",
            "dropper.hta",
            "shortcut.lnk",
            "saver.scr",
            "launcher.desktop",
            "bundle.AppImage",
            "install.sh",
            "phish.html",
            "phish.htm",
            "xss.svg",
            "extensionless",
        ] {
            let unsafe_path = std::path::Path::new("/tmp/stage").join(name);
            assert_eq!(
                external_viewer_spec("windows", &unsafe_path),
                Some((
                    ViewerLaunch::WindowsExplorerRawArg {
                        raw_arg: format!("/select,\"{}\"", unsafe_path.display()),
                    },
                    QuickLookOutcome::RevealedParentDir,
                )),
                "windows must never execute {name}"
            );
            assert_eq!(
                external_viewer_spec("linux", &unsafe_path),
                Some((
                    ViewerLaunch::Args {
                        program: "xdg-open",
                        args: vec![std::ffi::OsString::from("/tmp/stage")],
                    },
                    QuickLookOutcome::RevealedParentDir,
                )),
                "linux must only reveal parent directory for {name}"
            );
        }

        // Unsafe file without a parent directory refuses instead of executing on Linux.
        assert_eq!(
            external_viewer_spec("linux", std::path::Path::new("payload.sh")),
            None
        );
    }

    #[test]
    fn windows_explorer_raw_arg_quotes_commas_and_spaces_and_rejects_unsafe_chars() {
        let comma_pdf = std::path::Path::new(r"C:\Users\alice\blobs\Q4,final.pdf");
        assert_eq!(
            windows_explorer_raw_arg(comma_pdf, false).as_deref(),
            Some(r#""C:\Users\alice\blobs\Q4,final.pdf""#)
        );
        assert_eq!(
            external_viewer_spec("windows", comma_pdf),
            Some((
                ViewerLaunch::WindowsExplorerRawArg {
                    raw_arg: r#""C:\Users\alice\blobs\Q4,final.pdf""#.to_string(),
                },
                QuickLookOutcome::OpenedExternal,
            ))
        );

        let spaces_and_commas = std::path::Path::new(r"C:\Users\alice\My Docs\Q4, final.exe");
        assert_eq!(
            windows_explorer_raw_arg(spaces_and_commas, true).as_deref(),
            Some(r#"/select,"C:\Users\alice\My Docs\Q4, final.exe""#)
        );
        assert_eq!(
            external_viewer_spec("windows", spaces_and_commas),
            Some((
                ViewerLaunch::WindowsExplorerRawArg {
                    raw_arg: r#"/select,"C:\Users\alice\My Docs\Q4, final.exe""#.to_string(),
                },
                QuickLookOutcome::RevealedParentDir,
            ))
        );

        for invalid in [
            "",
            r#"C:\Users\alice\bad"quote.pdf"#,
            "C:\\Users\\alice\\nul\0.pdf",
            "C:\\Users\\alice\\cr\r.pdf",
            "C:\\Users\\alice\\lf\n.pdf",
            r"C:\Users\alice\trailing\",
        ] {
            let path = std::path::Path::new(invalid);
            assert_eq!(
                windows_explorer_raw_arg(path, false),
                None,
                "must reject {invalid:?}"
            );
            assert_eq!(
                windows_explorer_raw_arg(path, true),
                None,
                "must reject {invalid:?}"
            );
            assert_eq!(
                external_viewer_spec("windows", path),
                None,
                "external_viewer_spec must reject {invalid:?}"
            );
        }
    }
}
