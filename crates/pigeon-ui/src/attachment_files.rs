use std::path::{Path, PathBuf};

use gpui::ClipboardItem;
use pigeon_core::mime::OutgoingAttachment;
use pigeon_core::model::normalize_filename_nfc;
use unicode_normalization::UnicodeNormalization;

/// What Gmail, iCloud, and most other servers accept for one message.
pub const MAX_TOTAL_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

const FILENAME_LABEL_MAX_CHARS: usize = 40;
/// Leaves room for the number that a second copy gets.
const MAX_FILENAME_BYTES: usize = 200;
/// What comes after the last dot of a longer name is text and not an extension.
const MAX_EXTENSION_BYTES: usize = 48;

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

/// Shortens the middle, so the end of the name and the extension stay readable.
pub fn filename_label(filename: &str) -> String {
    let chars: Vec<char> = filename.nfc().collect();
    if chars.len() <= FILENAME_LABEL_MAX_CHARS {
        return chars.into_iter().collect();
    }
    let tail = FILENAME_LABEL_MAX_CHARS / 3;
    let head = FILENAME_LABEL_MAX_CHARS - tail - 1;
    let start: String = chars[..head].iter().collect();
    let end: String = chars[chars.len() - tail..].iter().collect();
    format!("{}…{}", start.trim_end(), end.trim_start())
}

/// A name the save panel can use as it is, made from text a sender controls.
pub fn safe_filename(name: &str, fallback: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| match ch {
            '/' | ':' | '\\' => '-',
            ch if ch.is_control() => ' ',
            ch => ch,
        })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim();
    if cleaned.is_empty() {
        return fallback.to_string();
    }
    let name = normalize_filename_nfc(cleaned);
    if name.len() <= MAX_FILENAME_BYTES {
        name
    } else {
        // What is left can be a name that Windows reserves.
        normalize_filename_nfc(&shortened(&name))
    }
}

/// Cuts a name in front of its extension. The end that this leaves is never an extension of a
/// program that the whole name did not have.
fn shortened(name: &str) -> String {
    let cut = |text: &str, max_bytes: usize| {
        text[..text.floor_char_boundary(max_bytes)]
            .trim_end_matches(|ch: char| ch == '.' || ch.is_whitespace())
            .to_string()
    };
    if let Some((stem, extension)) = name.rsplit_once('.')
        && extension.len() <= MAX_EXTENSION_BYTES
    {
        let stem = cut(stem, MAX_FILENAME_BYTES - extension.len() - 1);
        return format!("{stem}.{extension}");
    }
    let start = cut(name, MAX_FILENAME_BYTES);
    match start.rsplit_once('.') {
        Some((stem, extension)) if runs_as_program(&start) => format!("{stem}_{extension}"),
        _ => start,
    }
}

/// Whether the system runs a file of this name when it is opened, under the name its sender gave it
/// or the one it is saved with: programs, installers, scripts, and shortcuts to them.
pub fn is_program(filename: &str) -> bool {
    runs_as_program(&normalize_filename_nfc(filename))
        || runs_as_program(&safe_filename(filename, "attachment"))
}

fn runs_as_program(filename: &str) -> bool {
    const EXTENSIONS: [&str; 71] = [
        "action",
        "apk",
        "app",
        "appimage",
        "application",
        "applescript",
        "appref-ms",
        "appx",
        "bash",
        "bat",
        "chm",
        "cmd",
        "com",
        "command",
        "cpl",
        "csh",
        "deb",
        "desktop",
        "dll",
        "exe",
        "fileloc",
        "fish",
        "gadget",
        "hta",
        "inetloc",
        "inf",
        "jar",
        "js",
        "jse",
        "ksh",
        "library-ms",
        "lnk",
        "mpkg",
        "msc",
        "msi",
        "msix",
        "msp",
        "mst",
        "pif",
        "pkg",
        "pl",
        "prefpane",
        "ps1",
        "psm1",
        "py",
        "pyw",
        "rb",
        "reg",
        "rpm",
        "run",
        "scf",
        "scpt",
        "scptd",
        "scr",
        "search-ms",
        "settingcontent-ms",
        "sh",
        "sys",
        "terminal",
        "tool",
        "url",
        "vb",
        "vbe",
        "vbs",
        "webloc",
        "workflow",
        "ws",
        "wsc",
        "wsf",
        "wsh",
        "zsh",
    ];
    let extension = Path::new(filename).extension();
    extension
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            EXTENSIONS
                .iter()
                .any(|program| extension.eq_ignore_ascii_case(program))
        })
}

/// `name` inside `directory`, numbered like Finder does when that file already exists.
pub fn unused_path(directory: &Path, name: &str) -> PathBuf {
    let path = Path::new(name);
    let stem = path.file_stem().map_or_else(
        || name.to_string(),
        |stem| stem.to_string_lossy().into_owned(),
    );
    let extension = path
        .extension()
        .map_or_else(String::new, |ext| format!(".{}", ext.to_string_lossy()));
    let mut candidate = directory.join(name);
    let mut copy = 2;
    while candidate.exists() {
        candidate = directory.join(format!("{stem} {copy}{extension}"));
        copy += 1;
    }
    candidate
}

/// Where a save panel opens: the Downloads folder, when there is one.
pub fn downloads_directory() -> PathBuf {
    let home = std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    let downloads = home.join("Downloads");
    if downloads.is_dir() { downloads } else { home }
}

fn mime_type_for(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "heic" => "image/heic",
        "webp" => "image/webp",
        "tif" | "tiff" => "image/tiff",
        "svg" => "image/svg+xml",
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "ics" => "text/calendar",
        "json" => "application/json",
        "zip" => "application/zip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "hwp" => "application/x-hwp",
        "hwpx" => "application/hwp+zip",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

/// The files that could be attached, and why the first of the others could not.
#[derive(Debug, Default)]
pub struct AttachmentBatch {
    pub files: Vec<OutgoingAttachment>,
    pub problem: Option<String>,
}

impl AttachmentBatch {
    fn reject(&mut self, problem: String) {
        self.problem.get_or_insert(problem);
    }

    pub fn push_within(&mut self, budget: &mut u64, file: OutgoingAttachment) {
        let size = file.bytes.len() as u64;
        if size > *budget {
            self.reject(too_large(&file.filename, size));
            return;
        }
        *budget -= size;
        self.files.push(file);
    }
}

fn too_large(filename: &str, size: u64) -> String {
    format!(
        "\"{}\" is {}. Attachments can total up to {}",
        filename_label(filename),
        human_size(size),
        human_size(MAX_TOTAL_ATTACHMENT_BYTES)
    )
}

/// Reads files to attach. The size check comes before the read, so a huge file never loads.
pub fn read_attachments(paths: Vec<PathBuf>, mut budget: u64) -> AttachmentBatch {
    let mut batch = AttachmentBatch::default();
    for path in paths {
        let filename = path.file_name().map_or_else(
            || "attachment".to_string(),
            |name| normalize_filename_nfc(&name.to_string_lossy()),
        );
        let label = filename_label(&filename);
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {
                batch.reject(format!("\"{label}\" is a folder. Compress it first."));
                continue;
            }
            Ok(metadata) if metadata.len() > budget => {
                batch.reject(too_large(&filename, metadata.len()));
                continue;
            }
            _ => {}
        }
        match std::fs::read(&path) {
            Ok(bytes) => batch.push_within(
                &mut budget,
                OutgoingAttachment {
                    filename,
                    mime_type: mime_type_for(&path).to_string(),
                    bytes,
                },
            ),
            Err(err) => {
                tracing::warn!(error = %err, "an attachment could not be read");
                batch.reject(format!("Pigeon can't read \"{label}\""));
            }
        }
    }
    batch
}

pub fn pasted_paths(item: &ClipboardItem) -> Vec<PathBuf> {
    item.entries()
        .iter()
        .filter_map(|entry| match entry {
            gpui::ClipboardEntry::ExternalPaths(paths) => Some(paths.paths().to_vec()),
            _ => None,
        })
        .flatten()
        .collect()
}

pub fn pasted_images(item: ClipboardItem) -> Vec<OutgoingAttachment> {
    item.into_entries()
        .filter_map(|entry| match entry {
            gpui::ClipboardEntry::Image(image) => Some(OutgoingAttachment {
                filename: format!("Pasted image.{}", image.format.extension()),
                mime_type: image.format.mime_type().to_string(),
                bytes: image.bytes,
            }),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_and_unreadable_files_are_named_and_the_rest_still_attach() {
        let dir = tempfile::tempdir().expect("tempdir");
        let small = dir.path().join("notes.txt");
        std::fs::write(&small, b"hello").expect("write");
        let large = dir.path().join("video.mov");
        std::fs::File::create(&large)
            .and_then(|file| file.set_len(MAX_TOTAL_ATTACHMENT_BYTES + 1))
            .expect("sparse file");

        let batch = read_attachments(vec![large, small.clone()], MAX_TOTAL_ATTACHMENT_BYTES);
        assert_eq!(batch.files.len(), 1);
        assert_eq!(batch.files[0].mime_type, "text/plain");
        assert_eq!(batch.files[0].bytes, b"hello");
        let problem = batch.problem.expect("the video is rejected");
        assert!(problem.contains("video.mov") && problem.contains("25 MB"));

        let batch = read_attachments(vec![small, dir.path().to_path_buf()], 4);
        assert!(batch.files.is_empty(), "the budget counts earlier files");
        assert!(batch.problem.expect("problem").contains("notes.txt"));
    }

    #[test]
    fn attached_names_are_composed_and_cannot_disguise_their_extension() {
        let dir = tempfile::tempdir().expect("tempdir");
        let name: String = "사업계획서\u{202E}fdp.exe".nfd().collect();
        let path = dir.path().join(name);
        std::fs::write(&path, b"hello").expect("write");

        let batch = read_attachments(vec![path], MAX_TOTAL_ATTACHMENT_BYTES);
        assert_eq!(batch.files[0].filename, "사업계획서fdp.exe");
    }

    #[test]
    fn names_from_senders_become_safe_and_short() {
        assert_eq!(safe_filename("../../etc/passwd", "file"), "-..-etc-passwd");
        assert_eq!(
            safe_filename("Re: Q4 / 회의록\n", "file"),
            "Re- Q4 - 회의록"
        );
        assert_eq!(safe_filename(" . ", "Message"), "Message");
        assert!(safe_filename(&"가".repeat(300), "file").len() <= MAX_FILENAME_BYTES);

        let label = filename_label("2026-12-24 quarterly architecture review final v3.pdf");
        assert!(label.chars().count() <= FILENAME_LABEL_MAX_CHARS);
        assert!(label.starts_with("2026-12-24") && label.ends_with("v3.pdf"));

        let from_finder: String = "2026년_하반기_정산보고서_최종본_1.pdf".nfd().collect();
        assert_eq!(
            filename_label(&from_finder),
            "2026년_하반기_정산보고서_최종본_1.pdf"
        );
    }

    #[test]
    fn a_long_name_is_cut_in_front_of_its_extension() {
        let a = |count| "a".repeat(count);
        for (name, saved) in [
            (a(196) + ".exe.pdf", a(196) + ".pdf"),
            (a(195) + ".exe.pdf", a(195) + ".pdf"),
            (a(190) + ".exe.pdf", a(190) + ".exe.pdf"),
            (
                "보고서".repeat(70) + ".exe.pdf",
                "보고서".repeat(21) + "보고.pdf",
            ),
            (a(300), a(200)),
            (a(196) + ".exe." + &a(60), a(196) + "_exe"),
            (
                "CON".to_string() + &" ".repeat(200) + "a.txt",
                "_CON.txt".to_string(),
            ),
        ] {
            assert_eq!(safe_filename(&name, "file"), saved, "{name}");
            assert!(!is_program(&saved), "{saved}");
        }
    }

    #[test]
    fn a_name_does_not_end_in_what_windows_drops() {
        assert_eq!(safe_filename("report.exe...   ", "file"), "report.exe");
        assert!(is_program("report.exe...   "));
        assert_eq!(safe_filename("report. . ", "file"), "report");
        assert_eq!(safe_filename("aux.txt", "file"), "_aux.txt");
        assert_eq!(safe_filename("a\u{202E}fdp.exe", "file"), "afdp.exe");
    }

    #[test]
    fn programs_are_known_by_the_last_part_of_their_name() {
        for name in [
            "invoice.exe",
            "invoice.pdf.EXE",
            "invoice.exe. ",
            "invoice\u{202E}fdp.exe",
            "run.bat",
            "shortcut.lnk",
            "install.sh",
            "Pigeon.app",
            "open me.command",
        ] {
            assert!(is_program(name), "{name}");
        }
        for name in [
            "exe",
            "invoice.exe.pdf",
            "photo.png",
            "계약서.docx",
            "notes",
        ] {
            assert!(!is_program(name), "{name}");
        }
    }

    #[test]
    fn saving_twice_numbers_the_second_copy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = unused_path(dir.path(), "report.pdf");
        std::fs::write(&first, b"1").expect("write");
        assert_eq!(
            unused_path(dir.path(), "report.pdf"),
            dir.path().join("report 2.pdf")
        );

        let long = safe_filename(&("a".repeat(196) + ".exe.pdf"), "file");
        std::fs::write(unused_path(dir.path(), &long), b"1").expect("write");
        let second = unused_path(dir.path(), &long);
        assert_eq!(second, dir.path().join("a".repeat(196) + " 2.pdf"));
        std::fs::write(second, b"2").expect("a name that the disk takes");
    }
}
