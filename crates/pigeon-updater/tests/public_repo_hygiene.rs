//! The repository is public. These tests keep identities, local paths and abandoned designs out of
//! every tracked file.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use pigeon_core::app_identity::LEGACY_BUNDLE_IDS;

const FILES_ABOUT_THE_OLD_IDENTIFIER: [&str; 5] = [
    ".spec-graph/entities/",
    "crates/pigeon-core/src/app_identity.rs",
    "crates/pigeon-store/tests/identity_migration.rs",
    // Historical paths scanned from earlier commits by git_history_reachable_from_head.
    "crates/pim-core/src/app_identity.rs",
    "crates/pim-store/tests/identity_migration.rs",
];

const ABANDONED_GOOGLE_DESIGN: [&str; 2] = ["gmailconnector", "accounttokenmanager"];

fn names_a_google_oauth_secret(line: &str) -> bool {
    let client_id_suffix = [".apps.", "googleusercontent.com"].concat();
    let client_secret_prefix = ["GOCS", "PX-"].concat();
    line.to_ascii_lowercase().contains(&client_id_suffix) || line.contains(&client_secret_prefix)
}

fn names_a_private_key_header(line: &str) -> bool {
    let begin_marker = ["-----", "BEGIN "].concat();
    let key_marker = ["PRIVATE", " KEY"].concat();
    line.contains(&begin_marker) && line.contains(&key_marker)
}

fn is_forbidden_secret_extension(file: &str) -> bool {
    let extension = Path::new(file).extension().and_then(|text| text.to_str());
    matches!(
        extension,
        Some("key" | "p8" | "p12" | "pem" | "cer" | "mobileprovision")
    )
}

fn old_organization() -> &'static str {
    LEGACY_BUNDLE_IDS[0]
        .split('.')
        .nth(1)
        .expect("reverse-DNS identifier")
}

fn names_a_home_folder(line: &str) -> bool {
    line.split("/Users/")
        .skip(1)
        .any(|rest| rest.starts_with(|next: char| next.is_ascii_alphanumeric()))
}

/// Finds Apple team ids, and SHA-1 fingerprints of certificates, whole or shortened.
fn names_a_signing_identity(line: &str) -> bool {
    line.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| {
            word.contains(|c: char| c.is_ascii_digit())
                && word.contains(|c: char| c.is_ascii_uppercase())
                && !word.contains(|c: char| c.is_ascii_lowercase())
        })
        .any(|word| {
            word.len() == 10 || (word.len() >= 12 && word.chars().all(|c| c.is_ascii_hexdigit()))
        })
}

fn problem_with(file: &str, line: &str) -> Option<&'static str> {
    let lowercase = line.to_lowercase();
    let may_name_old_identifier = FILES_ABOUT_THE_OLD_IDENTIFIER
        .iter()
        .any(|allowed| file.starts_with(allowed));
    if !may_name_old_identifier && lowercase.contains(old_organization()) {
        return Some("names the old organization");
    }
    let old_org_corp = format!("{} corp", old_organization());
    if lowercase.contains(&old_org_corp) {
        return Some("names the old corporate entity");
    }
    if names_a_home_folder(line) {
        return Some("contains a local path");
    }
    if names_a_signing_identity(line) {
        return Some("contains an Apple team id or a certificate fingerprint");
    }
    if names_a_google_oauth_secret(line) {
        return Some("contains a Google OAuth client ID or client secret");
    }
    if names_a_private_key_header(line) {
        return Some("contains a private key header");
    }
    let is_public_document = file == "README.md" || file.starts_with("docs/");
    let describes_abandoned_design = ABANDONED_GOOGLE_DESIGN
        .iter()
        .any(|term| lowercase.contains(term));
    if is_public_document && describes_abandoned_design {
        return Some("describes the abandoned Google design");
    }
    None
}

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn tracked_files() -> Vec<String> {
    let output = Command::new("git")
        .args(["ls-files", "-z", "--cached"])
        .current_dir(repository_root())
        .output()
        .expect("run git");
    assert!(output.status.success(), "this test needs a git checkout");
    String::from_utf8(output.stdout)
        .expect("UTF-8 paths")
        .split_terminator('\0')
        .map(str::to_string)
        .collect()
}

#[test]
fn no_tracked_file_leaks_an_identity_a_local_path_or_an_abandoned_design() {
    let files = tracked_files();
    assert!(files.iter().any(|file| file == "README.md"));

    let mut problems = Vec::new();
    for file in &files {
        // A file that is deleted but not staged yet, or a binary file.
        let Ok(text) = fs::read_to_string(repository_root().join(file)) else {
            continue;
        };
        for (index, line) in text.lines().enumerate() {
            if let Some(problem) = problem_with(file, line) {
                problems.push(format!("{file}:{} {problem}", index + 1));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn no_private_key_or_certificate_is_tracked() {
    let secrets: Vec<_> = tracked_files()
        .into_iter()
        .filter(|file| is_forbidden_secret_extension(file))
        .collect();
    assert!(secrets.is_empty(), "{secrets:?}");
}

#[test]
fn git_history_reachable_from_head_has_no_leaked_secrets_paths_or_identities() {
    use std::io::Write;
    use std::process::Stdio;

    let root = repository_root();

    let log_out = Command::new("git")
        .args([
            "log",
            "--format=%H%x1f%B%x1f%an <%ae>%x1f%cn <%ce>%x1e",
            "HEAD",
        ])
        .current_dir(&root)
        .output()
        .expect("run git log");
    assert!(log_out.status.success(), "git log HEAD failed");

    let mut problems = Vec::new();
    let log_text = String::from_utf8_lossy(&log_out.stdout);
    for record in log_text.split('\x1e').filter(|r| !r.trim().is_empty()) {
        let mut fields = record.split('\x1f');
        let sha = fields.next().unwrap_or("").trim();
        for field in fields {
            for line in field.lines() {
                if let Some(problem) = problem_with("COMMIT_METADATA", line) {
                    problems.push(format!("commit {sha}: {problem}"));
                }
            }
        }
    }

    let rev_list = Command::new("git")
        .args(["rev-list", "--objects", "--filter=object:type=blob", "HEAD"])
        .current_dir(&root)
        .output()
        .expect("run git rev-list");
    assert!(
        rev_list.status.success(),
        "git rev-list --objects HEAD failed: {}",
        String::from_utf8_lossy(&rev_list.stderr)
    );

    let mut blobs: Vec<(String, String)> = Vec::new();
    for line in String::from_utf8_lossy(&rev_list.stdout).lines() {
        let Some((oid, path)) = line.split_once(' ') else {
            continue;
        };
        if is_forbidden_secret_extension(path) {
            problems.push(format!(
                "blob {oid} ({path}): forbidden private key or certificate file"
            ));
            continue;
        }
        blobs.push((oid.to_string(), path.to_string()));
    }
    assert!(
        !blobs.is_empty(),
        "expected at least one blob reachable from HEAD"
    );

    let mut child = Command::new("git")
        .args(["cat-file", "--batch"])
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git cat-file --batch");

    let mut stdin = child.stdin.take().expect("cat-file stdin");
    let oids: Vec<String> = blobs.iter().map(|(oid, _)| oid.clone()).collect();
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        for oid in oids {
            writeln!(stdin, "{oid}")?;
        }
        Ok(())
    });

    let output = child.wait_with_output().expect("wait for git cat-file");
    let write_result = writer.join().expect("join cat-file stdin writer");
    assert!(
        output.status.success(),
        "git cat-file --batch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    write_result.expect("write oids to cat-file");

    let stdout = &output.stdout;
    let mut cursor = 0usize;
    for (oid, path) in &blobs {
        let header_end = stdout[cursor..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|offset| cursor + offset)
            .expect("cat-file header newline");
        let header = std::str::from_utf8(&stdout[cursor..header_end]).expect("UTF-8 header");
        cursor = header_end + 1;

        let parts: Vec<&str> = header.split_whitespace().collect();
        assert!(
            parts.len() == 3 && parts[1] == "blob",
            "unexpected cat-file header: {header}"
        );
        let size: usize = parts[2].parse().expect("blob size");
        let body = &stdout[cursor..cursor + size];
        cursor += size;
        if stdout.get(cursor) == Some(&b'\n') {
            cursor += 1;
        }

        let Ok(text) = std::str::from_utf8(body) else {
            continue;
        };
        for (index, line) in text.lines().enumerate() {
            if let Some(problem) = problem_with(path, line) {
                problems.push(format!("blob {oid} {path}:{} {problem}", index + 1));
                if problems.len() >= 50 {
                    break;
                }
            }
        }
        if problems.len() >= 50 {
            break;
        }
    }

    assert!(
        problems.is_empty(),
        "git history reachable from HEAD contains leaked items:\n{}",
        problems.join("\n")
    );
}

#[test]
fn every_kind_of_leak_is_recognized() {
    let organization = old_organization().to_uppercase();
    let home = ["", "Users", "someone", "project"].join("/");
    let team_id = format!("A1B2C{}", "3D4E5");
    let fingerprint = "0A1B2C3D".repeat(5);
    let google_client_id = ["123456789-abc", ".apps.", "googleusercontent.com"].concat();
    let google_client_secret = ["GOCS", "PX-exampleSecretValue"].concat();
    let pem_header = ["-----", "BEGIN ", "PRIVATE", " KEY-----"].concat();
    let org_corp = format!("{} Corp", organization);
    for (file, line) in [
        ("crates/noon/src/lib.rs", organization.as_str()),
        (".spec-graph/entities/note.toml", org_corp.as_str()),
        ("README.md", &format!("cd {home}")),
        (
            "scripts/package.sh",
            &format!("Apple Development: Someone ({team_id})"),
        ),
        ("bundle/notes.txt", &format!("TeamIdentifier={team_id}")),
        (".github/workflows/ci.yml", &fingerprint),
        ("scripts/package.sh", &fingerprint[..12]),
        (
            "docs/design.md",
            "Sync uses GmailConnector and AccountTokenManager.",
        ),
        ("bundle/Info.plist", &google_client_id),
        ("README.md", &google_client_secret),
        ("scripts/sign.sh", &pem_header),
    ] {
        assert!(problem_with(file, line).is_some(), "{file}: {line}");
    }

    for (file, line) in [
        (
            "crates/pigeon-core/src/app_identity.rs",
            organization.as_str(),
        ),
        ("docs/design.md", "macOS home folders are under /Users/."),
        (
            ".github/workflows/ci.yml",
            "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
        ),
        ("README.md", "Gmail works with an app password."),
    ] {
        assert_eq!(problem_with(file, line), None, "{file}: {line}");
    }
}

fn strip_inline_yaml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'#' && (idx == 0 || bytes[idx - 1].is_ascii_whitespace()) {
            return line[..idx].trim_end();
        }
    }
    line.trim_end()
}

fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

fn is_forty_hex_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_uses_target(trimmed: &str) -> Option<&str> {
    let rest = trimmed
        .strip_prefix("- uses:")
        .or_else(|| trimmed.strip_prefix("uses:"))?;
    let value = strip_inline_yaml_comment(rest).trim();
    Some(value.trim_matches(|c| c == '\'' || c == '"'))
}

fn workflow_supply_chain_violations(file: &str, text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut violations = Vec::new();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TopSection {
        None,
        On,
        Permissions,
        Env,
        Jobs,
    }

    #[derive(Default)]
    struct JobState {
        name: String,
        has_environment_release: bool,
        has_any_environment: bool,
        has_ref_guard: bool,
        has_job_level_secret_env: bool,
        references_secrets: bool,
        in_if_block: bool,
        in_env_block: bool,
        in_env_mapping: bool,
        in_steps: bool,
    }

    let mut top_section = TopSection::None;
    let mut triggers_on_pull_request = false;
    let mut has_top_contents_read = false;
    let mut has_any_secret_ref = false;
    let mut has_any_environment = false;
    let mut jobs: Vec<JobState> = Vec::new();

    for (idx, raw_line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = leading_spaces(raw_line);
        let code = strip_inline_yaml_comment(raw_line);
        let code_trimmed = code.trim();

        if code_trimmed.contains("secrets.") {
            has_any_secret_ref = true;
        }
        if let Some(rest) = code_trimmed.strip_prefix("secrets:")
            && rest.trim() == "inherit"
        {
            violations.push(format!("{file}:{line_no} forbids `secrets: inherit`"));
        }

        if indent == 0 {
            top_section = if code_trimmed.starts_with("on:") {
                if code_trimmed.contains("pull_request_target") {
                    violations.push(format!(
                        "{file}:{line_no} forbids `pull_request_target` trigger"
                    ));
                }
                if code_trimmed.contains("workflow_run") {
                    violations.push(format!("{file}:{line_no} forbids `workflow_run` trigger"));
                }
                if code_trimmed.contains("pull_request")
                    && !code_trimmed.contains("pull_request_target")
                {
                    triggers_on_pull_request = true;
                }
                TopSection::On
            } else if code_trimmed.starts_with("permissions:") {
                if code_trimmed.contains("contents: read") {
                    has_top_contents_read = true;
                }
                TopSection::Permissions
            } else if code_trimmed.starts_with("env:") {
                TopSection::Env
            } else if code_trimmed.starts_with("jobs:") {
                TopSection::Jobs
            } else {
                TopSection::None
            };
            continue;
        }

        match top_section {
            TopSection::On => {
                if code_trimmed.starts_with("pull_request_target:")
                    || code_trimmed == "- pull_request_target"
                {
                    violations.push(format!(
                        "{file}:{line_no} forbids `pull_request_target` trigger"
                    ));
                }
                if code_trimmed.starts_with("workflow_run:") || code_trimmed == "- workflow_run" {
                    violations.push(format!("{file}:{line_no} forbids `workflow_run` trigger"));
                }
                if code_trimmed.starts_with("pull_request:") || code_trimmed == "- pull_request" {
                    triggers_on_pull_request = true;
                }
            }
            TopSection::Permissions => {
                if code_trimmed == "contents: read" {
                    has_top_contents_read = true;
                }
            }
            TopSection::Env => {
                if code_trimmed.contains("secrets.") {
                    violations.push(format!(
                        "{file}:{line_no} workflow-level `env:` must not reference `secrets.`"
                    ));
                }
            }
            TopSection::Jobs => {
                if indent == 2 && code_trimmed.ends_with(':') {
                    let name = code_trimmed.trim_end_matches(':').to_string();
                    jobs.push(JobState {
                        name,
                        ..JobState::default()
                    });
                    continue;
                }
                if let Some(job) = jobs.last_mut() {
                    if code_trimmed.contains("secrets.") {
                        job.references_secrets = true;
                    }
                    if indent == 4 {
                        job.in_if_block = false;
                        job.in_env_block = false;
                        job.in_env_mapping = false;
                        if code_trimmed.starts_with("steps:") {
                            job.in_steps = true;
                        } else if let Some(rest) = code_trimmed.strip_prefix("environment:") {
                            has_any_environment = true;
                            job.has_any_environment = true;
                            let env_val = rest.trim().trim_matches(|c| c == '\'' || c == '"');
                            if env_val == "release" {
                                job.has_environment_release = true;
                            } else if env_val.is_empty() {
                                job.in_env_mapping = true;
                            }
                        } else if let Some(rest) = code_trimmed.strip_prefix("if:") {
                            if rest.contains("github.ref") {
                                job.has_ref_guard = true;
                            }
                            if matches!(rest.trim(), ">" | ">-" | "|" | "|-") {
                                job.in_if_block = true;
                            }
                        } else if code_trimmed.starts_with("env:") {
                            job.in_env_block = true;
                        }
                    } else if indent > 4 {
                        if job.in_if_block && code_trimmed.contains("github.ref") {
                            job.has_ref_guard = true;
                        }
                        if job.in_env_block && code_trimmed.contains("secrets.") {
                            job.has_job_level_secret_env = true;
                        }
                        if job.in_env_mapping
                            && let Some(rest) = code_trimmed.strip_prefix("name:")
                            && rest.trim().trim_matches(|c| c == '\'' || c == '"') == "release"
                        {
                            job.has_environment_release = true;
                        }
                    }
                }
            }
            TopSection::None => {}
        }

        if let Some(target) = parse_uses_target(code_trimmed)
            && !target.starts_with("./")
            && !target.starts_with("docker://")
        {
            match target.split_once('@') {
                Some((_, rev)) if is_forty_hex_sha(rev) => {}
                _ => {
                    violations.push(format!(
                        "{file}:{line_no} external action `{target}` must be pinned to a 40-hex commit SHA"
                    ));
                }
            }

            if target.starts_with("actions/checkout@") {
                let step_item_indent = if code_trimmed.starts_with("- uses:") {
                    indent
                } else {
                    indent.saturating_sub(2)
                };
                let mut has_persist_false = false;
                for follow in &lines[idx + 1..] {
                    let follow_trimmed = follow.trim();
                    if follow_trimmed.is_empty() || follow_trimmed.starts_with('#') {
                        continue;
                    }
                    let follow_indent = leading_spaces(follow);
                    if follow_indent <= step_item_indent
                        || (follow_indent == step_item_indent + 2
                            && follow_trimmed.starts_with("- "))
                    {
                        break;
                    }
                    let follow_code = strip_inline_yaml_comment(follow).trim();
                    if follow_code == "persist-credentials: false" {
                        has_persist_false = true;
                        break;
                    }
                }
                if !has_persist_false {
                    violations.push(format!(
                        "{file}:{line_no} `actions/checkout` must set `persist-credentials: false`"
                    ));
                }
            }
        }
    }

    if triggers_on_pull_request {
        if has_any_secret_ref {
            violations.push(format!(
                "{file}: pull_request workflow must contain zero `secrets.` references"
            ));
        }
        if has_any_environment {
            violations.push(format!(
                "{file}: pull_request workflow must contain zero `environment:` declarations"
            ));
        }
        if !has_top_contents_read {
            violations.push(format!(
                "{file}: pull_request workflow must declare `permissions: contents: read`"
            ));
        }
    }

    for job in &jobs {
        if !job.references_secrets {
            continue;
        }
        if !job.has_environment_release {
            violations.push(format!(
                "{file}: job `{}` references `secrets.` without `environment: release`",
                job.name
            ));
        }
        if job.has_job_level_secret_env {
            violations.push(format!(
                "{file}: job `{}` must not place `secrets.` in job-level `env:`",
                job.name
            ));
        }
        if !job.has_ref_guard {
            violations.push(format!(
                "{file}: job `{}` references `secrets.` without guarding `github.ref` in `if:`",
                job.name
            ));
        }
    }

    violations
}

#[test]
fn github_workflows_enforce_strict_secret_isolation_and_action_pinning() {
    let workflows: Vec<String> = tracked_files()
        .into_iter()
        .filter(|file| {
            file.starts_with(".github/workflows/")
                && (file.ends_with(".yml") || file.ends_with(".yaml"))
        })
        .collect();
    assert!(
        workflows.iter().any(|f| f == ".github/workflows/ci.yml"),
        "expected .github/workflows/ci.yml"
    );
    assert!(
        workflows
            .iter()
            .any(|f| f == ".github/workflows/release.yml"),
        "expected .github/workflows/release.yml"
    );

    let mut violations = Vec::new();
    for file in &workflows {
        let text = fs::read_to_string(repository_root().join(file)).expect("read workflow");
        violations.extend(workflow_supply_chain_violations(file, &text));
    }
    assert!(violations.is_empty(), "{}", violations.join("\n"));
}

#[test]
fn workflow_supply_chain_guard_catches_every_forbidden_pattern() {
    let pinned_checkout = "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1";

    let pr_target = format!(
        "on:\n  pull_request_target:\npermissions:\n  contents: read\njobs:\n  j:\n    steps:\n      - uses: {pinned_checkout}\n        with:\n          persist-credentials: false\n"
    );
    assert!(
        workflow_supply_chain_violations("t.yml", &pr_target)
            .iter()
            .any(|v| v.contains("pull_request_target"))
    );

    let workflow_run = format!(
        "on:\n  workflow_run:\njobs:\n  j:\n    steps:\n      - uses: {pinned_checkout}\n        with:\n          persist-credentials: false\n"
    );
    assert!(
        workflow_supply_chain_violations("t.yml", &workflow_run)
            .iter()
            .any(|v| v.contains("workflow_run"))
    );

    let secrets_inherit = "on:\n  push:\njobs:\n  call:\n    uses: ./.github/workflows/release.yml\n    secrets: inherit\n";
    assert!(
        workflow_supply_chain_violations("t.yml", secrets_inherit)
            .iter()
            .any(|v| v.contains("secrets: inherit"))
    );

    let pr_with_secret_and_env = format!(
        "on:\n  pull_request:\njobs:\n  check:\n    environment: release\n    if: github.ref == 'refs/heads/main'\n    steps:\n      - uses: {pinned_checkout}\n        with:\n          persist-credentials: false\n      - run: echo hi\n        env:\n          TOK: ${{{{ secrets.TOK }}}}\n"
    );
    let pr_violations = workflow_supply_chain_violations("ci.yml", &pr_with_secret_and_env);
    assert!(pr_violations.iter().any(|v| v.contains("zero `secrets.`")));
    assert!(
        pr_violations
            .iter()
            .any(|v| v.contains("zero `environment:`"))
    );
    assert!(pr_violations.iter().any(|v| v.contains("contents: read")));

    let bad_release_job = "on:\n  push:\n    branches: [main]\nenv:\n  TOP: ${{ secrets.TOP }}\njobs:\n  release:\n    env:\n      JOB: ${{ secrets.JOB }}\n    steps:\n      - uses: actions/checkout@v4\n";
    let rel_violations = workflow_supply_chain_violations("release.yml", bad_release_job);
    assert!(rel_violations.iter().any(|v| v.contains("workflow-level")));
    assert!(
        rel_violations
            .iter()
            .any(|v| v.contains("environment: release"))
    );
    assert!(
        rel_violations
            .iter()
            .any(|v| v.contains("job-level `env:`"))
    );
    assert!(rel_violations.iter().any(|v| v.contains("github.ref")));
    assert!(
        rel_violations
            .iter()
            .any(|v| v.contains("40-hex commit SHA"))
    );
    assert!(
        rel_violations
            .iter()
            .any(|v| v.contains("persist-credentials: false"))
    );
}

#[cfg(unix)]
fn run_commit_msg_script(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(repository_root().join("scripts/check-commit-msg.sh"))
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("run scripts/check-commit-msg.sh")
}

#[cfg(unix)]
#[test]
fn commit_msg_linter_accepts_valid_conventional_and_merge_messages() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = repository_root();
    let exact_72_char_header = format!("feat(ci): {}", "a".repeat(62));
    assert_eq!(exact_72_char_header.len(), 72);

    let valid_cases = [
        ("scoped_feat", "feat(calendar): add work-week toggle\n"),
        (
            "breaking_fix",
            "fix(imap)!: handle EUC-KR selective part decoding\n",
        ),
        (
            "unscoped_docs",
            "docs: document atomic Conventional Commits rules\n",
        ),
        ("exact_72", &format!("{exact_72_char_header}\n")),
        ("acronym_imap", "fix(imap): IMAP UIDPLUS handling\n"),
        ("acronym_oauth", "feat(auth): OAuth token refresh\n"),
        ("acronym_sqlite", "perf(store): SQLite WAL checkpoint\n"),
        ("camel_caldav", "fix(cal): CalDAV ETag conflict\n"),
        (
            "body_and_footer",
            "refactor(store): split outbox query builder\n\n\
             Keeps retry scheduling isolated from FTS indexing.\n\n\
             BREAKING CHANGE: drops legacy v1 outbox column\n",
        ),
        ("merge_branch", "Merge branch 'feat/x'\n"),
        (
            "merge_remote",
            "Merge remote-tracking branch 'origin/main'\n",
        ),
        (
            "merge_github_pr",
            "Merge 0123456789abcdef0123456789abcdef01234567 into 8d03175c176cd3cbcb55ed8c348a9e0597f15514\n",
        ),
        (
            "verbose_scissors",
            "feat(noon): add status badge variant\n\n\
             # Please enter the commit message for your changes.\n\
             # ------------------------ >8 ------------------------\n\
             # Do not modify or remove the line above.\n\
             diff --git a/crates/noon/src/lib.rs b/crates/noon/src/lib.rs\n\
             This unprefixed diff text must be ignored.\n",
        ),
    ];

    for (name, message) in valid_cases {
        let msg_path = temp.path().join(format!("{name}.txt"));
        fs::write(&msg_path, message).expect("write commit message");
        let msg_arg = msg_path.to_str().expect("UTF-8 path");

        let out = run_commit_msg_script(&root, &["--file", msg_arg]);
        assert!(
            out.status.success(),
            "expected valid case `{name}` to pass; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let positional_path = temp.path().join("positional.txt");
    fs::write(&positional_path, "chore(git): verify positional path\n").expect("write message");
    let positional_arg = positional_path.to_str().expect("UTF-8 path");
    let positional_out = run_commit_msg_script(&root, &[positional_arg]);
    assert!(
        positional_out.status.success(),
        "expected positional file arg to pass; stderr: {}",
        String::from_utf8_lossy(&positional_out.stderr)
    );

    let hook_out = Command::new(root.join(".githooks/commit-msg"))
        .arg(positional_arg)
        .current_dir(&root)
        .output()
        .expect("run .githooks/commit-msg");
    assert!(
        hook_out.status.success(),
        "expected .githooks/commit-msg to pass; stderr: {}",
        String::from_utf8_lossy(&hook_out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn commit_msg_linter_rejects_invalid_messages_with_diagnostics() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = repository_root();
    let over_72_header = format!("feat(ci): {}", "a".repeat(63));
    assert_eq!(over_72_header.len(), 73);

    let invalid_cases = [
        ("missing_type", "Update README\n", "Conventional Commits"),
        (
            "unknown_type",
            "feature: x\n",
            "unknown or invalid commit type",
        ),
        ("uppercase_scope", "fix(UI): align icon\n", "invalid scope"),
        ("empty_scope", "fix(): align icon\n", "invalid scope"),
        (
            "missing_space",
            "fix:align icon\n",
            "single space after ':'",
        ),
        ("vague_wip", "fix: wip\n", "vague placeholder"),
        ("vague_update", "chore: update\n", "vague placeholder"),
        ("vague_stuff", "fix: stuff\n", "vague placeholder"),
        ("title_case_desc", "fix: Add timeout\n", "lowercase ASCII"),
        ("trailing_period", "fix(ui): align icon.\n", "period"),
        (
            "over_72_chars",
            &format!("{over_72_header}\n"),
            "maximum is 72",
        ),
        (
            "non_blank_line2",
            "feat(ci): add lint\nbody starts on line two\n",
            "line 2 must be blank",
        ),
        (
            "comments_only",
            "# comment\n# ------------------------ >8 ------------------------\ndiff --git a/f b/f\n",
            "empty",
        ),
    ];

    for (name, message, expected_diagnostic) in invalid_cases {
        let msg_path = temp.path().join(format!("{name}.txt"));
        fs::write(&msg_path, message).expect("write commit message");
        let msg_arg = msg_path.to_str().expect("UTF-8 path");

        let out = run_commit_msg_script(&root, &["--file", msg_arg]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "expected invalid case `{name}` to fail, but it passed"
        );
        assert!(
            stderr.contains(expected_diagnostic),
            "expected stderr for `{name}` to mention `{expected_diagnostic}`, got:\n{stderr}"
        );
    }

    let bad_hook_path = temp.path().join("bad_hook.txt");
    fs::write(&bad_hook_path, "Update README\n").expect("write bad message");
    let hook_out = Command::new(root.join(".githooks/commit-msg"))
        .arg(&bad_hook_path)
        .current_dir(&root)
        .output()
        .expect("run .githooks/commit-msg");
    assert!(
        !hook_out.status.success(),
        "expected .githooks/commit-msg to reject invalid message"
    );
}

#[cfg(unix)]
#[test]
fn commit_msg_linter_validates_git_ranges_and_repo_baseline() {
    let root = repository_root();
    let baseline_out = run_commit_msg_script(&root, &["--since-baseline"]);
    assert!(
        baseline_out.status.success(),
        "expected --since-baseline to pass on repo; stderr: {}",
        String::from_utf8_lossy(&baseline_out.stderr)
    );

    let temp = tempfile::tempdir().expect("tempdir");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(temp.path())
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    git(&["init", "-q"]);
    fs::write(temp.path().join("a.txt"), "1\n").expect("write a.txt");
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "chore: initial baseline"]);
    let base_sha = git(&["rev-parse", "HEAD"]);

    fs::write(temp.path().join("a.txt"), "2\n").expect("update a.txt");
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "feat(core): add parser"]);

    let range = format!("{base_sha}..HEAD");
    let pass_out = run_commit_msg_script(temp.path(), &["--range", &range]);
    assert!(
        pass_out.status.success(),
        "expected valid range to pass; stderr: {}",
        String::from_utf8_lossy(&pass_out.stderr)
    );

    fs::write(temp.path().join("a.txt"), "3\n").expect("update a.txt");
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "Update README"]);

    let fail_out = run_commit_msg_script(temp.path(), &["--range", &range]);
    let stderr = String::from_utf8_lossy(&fail_out.stderr);
    assert!(
        !fail_out.status.success(),
        "expected range with invalid commit to fail"
    );
    assert!(
        stderr.contains("Update README"),
        "expected stderr to cite offending commit header, got:\n{stderr}"
    );
}
