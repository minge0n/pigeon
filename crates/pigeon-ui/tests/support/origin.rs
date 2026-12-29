//! The mark that makes the system ask before it runs a file from the internet. Linux has none.

use std::path::Path;

pub fn assert_marked_as_downloaded(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        let mark = std::process::Command::new("/usr/bin/xattr")
            .args(["-p", "com.apple.quarantine"])
            .arg(path)
            .output()
            .expect("read the mark");
        assert!(mark.status.success(), "{} has no mark", path.display());
    }
    #[cfg(target_os = "windows")]
    {
        let mut mark = path.as_os_str().to_os_string();
        mark.push(":Zone.Identifier");
        let mark = std::fs::read_to_string(mark).expect("read the mark");
        assert!(mark.contains("ZoneId=3"), "{mark}");
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = path;
}
