use std::path::{Path, PathBuf};

use noon::house_rules::{AuditOptions, HouseRuleViolation, audit_source_str_with_options};

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read source dir")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn all_workspace_ui_sources_pass_noon_house_rules() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");

    let scan_roots = [
        workspace_root.join("crates/noon/src"),
        workspace_root.join("crates/noon/examples"),
        workspace_root.join("crates/pigeon-ui/src"),
        workspace_root.join("crates/pigeon/src"),
    ];

    let mut files = Vec::new();
    for root in &scan_roots {
        collect_rust_files(root, &mut files);
    }

    assert!(
        files.len() >= 70,
        "expected at least 70 Rust UI source files across noon, pigeon-ui, and pigeon, found {}",
        files.len()
    );

    let mut all_violations: Vec<HouseRuleViolation> = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(workspace_root)
            .unwrap_or(&path)
            .display()
            .to_string()
            .replace('\\', "/");
        let src = std::fs::read_to_string(&path).expect("read source file");
        let options = AuditOptions {
            allow_raw_hex_colors: rel == "crates/noon/src/tokens.rs",
        };
        let mut violations = audit_source_str_with_options(&rel, &src, options);
        all_violations.append(&mut violations);
    }

    assert!(
        all_violations.is_empty(),
        "Found {} Noon House-Rules violation(s):\n{}",
        all_violations.len(),
        all_violations
            .iter()
            .map(|v| format!(
                "  {}:{} [{:?}] {} -> {}",
                v.file, v.line, v.rule, v.message, v.snippet
            ))
            .collect::<Vec<_>>()
            .join("\n")
    );
}
