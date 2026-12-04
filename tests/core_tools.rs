use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gemlatch::exec::{AllowlistExecutor, ExecStatus};
use gemlatch::state::{CheckStatus, WorkspaceLedger};
use gemlatch::tools::*;
use tempfile::{TempDir, tempdir};
use tokio_util::sync::CancellationToken;

/// TempDir whose `path()` is the sandboxed workspace root, so existing tests keep
/// writing fixtures "inside the workspace" while the allowlist sits outside it.
struct Workspace {
    _temp: TempDir,
    root: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        Self { _temp: temp, root }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl std::ops::Deref for Workspace {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.root
    }
}

fn workspace() -> (Workspace, AgentTools) {
    let temp = Workspace::new();
    let allowlist = temp._temp.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
    let tools = AgentTools::new(temp.path(), allowlist).unwrap();
    (temp, tools)
}

fn allowlist_path(temp: &Workspace) -> PathBuf {
    temp._temp.path().join("allowlist.toml")
}

#[test]
fn tool_manifest_is_safe_by_default_nine_tools() {
    let (_temp, tools) = workspace();
    assert!(!tools.allow_shell_exec());
    let definitions = tool_definitions(false);
    assert_eq!(definitions.len(), 10);
    assert!(definitions.iter().all(|tool| tool.name != "shell_exec"));
    assert_eq!(tool_definitions(true).len(), 14);
    assert!(
        tool_definitions(true)
            .iter()
            .any(|tool| tool.name == "shell_exec")
    );
}

#[tokio::test]
async fn shell_exec_disabled_by_default_returns_error_without_executing() {
    let (_temp, tools) = workspace();
    let output = tools
        .shell_exec(
            ShellExecArgs {
                command: "echo should-not-run".into(),
                subpath: None,
                shell: None,
                timeout_ms: Some(1_000),
                yield_ms: None,
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(output.contains("disabled"), "{output}");
}

#[tokio::test]
async fn shell_exec_opted_in_via_allowlist_config() {
    let temp = Workspace::new();
    let allowlist = temp._temp.path().join("allowlist.toml");
    let source = include_str!("../allowlist.toml")
        .replace("allow_shell_exec = false", "allow_shell_exec = true");
    fs::write(&allowlist, source).unwrap();
    let tools = AgentTools::new(temp.path(), allowlist).unwrap();
    assert!(tools.allow_shell_exec());
    assert_eq!(tool_definitions(tools.allow_shell_exec()).len(), 14);
}

fn patch(path: &str, old_str: &str, new_str: &str) -> PatchEdit {
    PatchEdit {
        path: path.into(),
        old_str: old_str.into(),
        new_str: new_str.into(),
        expect: None,
        op: PatchOp::Replace,
        eol: LineEndingMode::Preserve,
        base64: None,
        defang: None,
    }
}

fn crate_fixture(temp: &Workspace, source: &[u8]) {
    fs::create_dir_all(temp.path().join("src")).unwrap();
    fs::write(
        temp.path().join("Cargo.toml"),
        "[package]\nname='b2-verify-fixture'\nversion='0.0.0'\nedition='2024'\n[workspace]\n",
    )
    .unwrap();
    fs::write(temp.path().join("src/lib.rs"), source).unwrap();
}

#[tokio::test]
async fn snapshot_ignores_generated_and_gitignored_paths_and_reserves_ledger_tail() {
    let (temp, tools) = workspace();
    for dir in [
        "target",
        "node_modules",
        ".mcp-trash",
        "nested/target",
        "src",
    ] {
        fs::create_dir_all(temp.path().join(dir)).unwrap();
        fs::write(
            temp.path().join(dir).join("excluded-or-source.rs"),
            "fn hello() {}\n",
        )
        .unwrap();
    }
    fs::write(temp.path().join(".gitignore"), "ignored.rs\n!target/\n").unwrap();
    fs::write(temp.path().join("ignored.rs"), "fn hidden() {}\n").unwrap();
    let result = tools
        .workspace_snapshot(WorkspaceSnapshotArgs::default())
        .await;
    assert!(result.contains("src/"), "{result}");
    for excluded in ["target/", "node_modules/", ".mcp-trash/", "ignored.rs"] {
        assert!(!result.contains(excluded), "{result}");
    }
    assert!(result.ends_with("recent_edits (newest first):\n(none)\n"));
    assert!(!result.contains("git status"));
    for index in 0..500 {
        fs::write(
            temp.path()
                .join(format!("long_name_{index:03}_{}.rs", "x".repeat(90))),
            "",
        )
        .unwrap();
    }
    let result = tools
        .workspace_snapshot(WorkspaceSnapshotArgs::default())
        .await;
    assert!(result.contains("folded"));
    assert!(result.contains("[WORKSPACE LEDGER]"));
    assert!(result.len() <= TOOL_RESPONSE_BYTES);
    let tiny = tools
        .workspace_snapshot(WorkspaceSnapshotArgs {
            max_entries: Some(1),
            ..Default::default()
        })
        .await;
    assert!(tiny.contains("entries folded"));
    assert!(tiny.contains("[WORKSPACE LEDGER]"));
    let zero = tools
        .workspace_snapshot(WorkspaceSnapshotArgs {
            depth: Some(0),
            ..Default::default()
        })
        .await;
    assert!(!zero.starts_with("[ERROR]"));
    assert!(zero.contains("folded"));
}

#[tokio::test]
async fn snapshot_appends_real_readonly_git_status_and_diff_stat() {
    let (temp, tools) = workspace();
    fs::write(temp.path().join("tracked.rs"), "old\n").unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(temp.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["add", "tracked.rs"])
            .current_dir(temp.path())
            .status()
            .unwrap()
            .success()
    );
    fs::write(temp.path().join("tracked.rs"), "new\n").unwrap();
    let result = tools
        .workspace_snapshot(WorkspaceSnapshotArgs::default())
        .await;
    assert!(result.contains("[git status --short]"), "{result}");
    assert!(result.contains("[git diff --stat]"), "{result}");
    assert!(result.contains("file changed"), "{result}");
    assert!(!result.contains("git unavailable"), "{result}");
    assert!(result.contains("[WORKSPACE LEDGER]"));
    assert!(!result.contains(".git/"));
}

#[test]
fn outline_extracts_ast_signatures_lines_nested_items_but_not_bodies() {
    let (temp, tools) = workspace();
    fs::create_dir(temp.path().join("src")).unwrap();
    fs::write(
        temp.path().join("src/good.rs"),
        concat!(
            "pub mod nested {\n",
            "    pub struct App<T> { body_field: T }\n",
            "    pub enum State { Ready }\n",
            "    pub trait Run { fn run(&self); }\n",
            "    impl<T> App<T> { pub async fn start(&self) { let SECRET_BODY = 123; } }\n",
            "}\n",
            "pub async fn launch(x: u8) -> u8 { x + 42 }\n",
        ),
    )
    .unwrap();
    let result = tools.code_outline(CodeOutlineArgs {
        subpath: Some("src/good.rs".into()),
        max_files: None,
    });
    for expected in [
        "src/good.rs: L1 pub mod nested",
        "L2 pub struct App",
        "L3 pub enum State",
        "L4 pub trait Run",
        "L4 fn run",
        "L5 impl",
        "pub async fn start",
        "L7 pub async fn launch",
    ] {
        assert!(result.contains(expected), "missing {expected}: {result}");
    }
    assert!(!result.contains("syntax-fallback"), "{result}");
    assert!(!result.contains("SECRET_BODY"));
    assert!(!result.contains("body_field"));
    assert!(!result.contains("x + 42"));
}

#[test]
fn outline_falls_back_on_broken_rust_and_continues_to_next_file() {
    let (temp, tools) = workspace();
    fs::write(
        temp.path().join("a_broken.rs"),
        "pub struct Salvage;\nasync fn broken( {\n",
    )
    .unwrap();
    fs::write(temp.path().join("z_valid.rs"), "fn intact() {}\n").unwrap();
    let result = tools.code_outline(CodeOutlineArgs::default());
    for expected in [
        "[syntax-fallback]",
        "L1 pub struct Salvage",
        "L2 async fn broken(",
        "z_valid.rs: L1 fn intact",
    ] {
        assert!(result.contains(expected), "{result}");
    }
    let limited = tools.code_outline(CodeOutlineArgs {
        max_files: Some(1),
        ..Default::default()
    });
    assert!(limited.contains("files folded"));
}

fn search_args(pattern: &str) -> CodeSearchArgs {
    CodeSearchArgs {
        pattern: pattern.into(),
        subpath: None,
        glob: None,
        context: None,
        max_hits: None,
        literal: None,
        defang: None,
    }
}

#[test]
fn search_handles_chinese_english_context_glob_binary_and_gitignore() {
    let (temp, tools) = workspace();
    fs::write(
        temp.path().join("资料.rs"),
        "before\n你好 hello\nafter\nlast\n",
    )
    .unwrap();
    fs::write(temp.path().join("notes.txt"), "hello notes\n").unwrap();
    fs::write(temp.path().join("binary.bin"), b"hello\0\xFF").unwrap();
    fs::write(temp.path().join(".gitignore"), "ignored.rs\n").unwrap();
    fs::write(temp.path().join("ignored.rs"), "hello ignored\n").unwrap();
    fs::create_dir(temp.path().join("target")).unwrap();
    fs::write(temp.path().join("target/build.rs"), "hello build\n").unwrap();
    let result = tools.code_search(search_args("你好|hello"));
    for expected in [
        "=== 资料.rs (1 hits) ===",
        "L1: before",
        "L2: 你好 hello",
        "L3: after",
        "L4: last",
        "=== notes.txt (1 hits) ===",
        "L1: hello notes",
    ] {
        assert!(result.contains(expected), "{result}");
    }
    for absent in ["binary.bin:", "ignored.rs:", "target/build.rs:"] {
        assert!(!result.contains(absent), "{result}");
    }
    let result = tools.code_search(CodeSearchArgs {
        glob: Some("*.rs".into()),
        ..search_args("hello")
    });
    assert!(result.contains("L2: 你好 hello"), "{result}");
    assert!(!result.contains("notes.txt:"));
    assert!(!result.contains("ignored.rs:"));
    assert!(tools.code_search(search_args("[")).starts_with("[ERROR]"));
}

#[test]
fn search_limits_hits_and_truncates_each_line_to_200_unicode_characters() {
    let (temp, tools) = workspace();
    fs::write(
        temp.path().join("many.txt"),
        format!(
            "hello{}\nafter one\nafter two\nhello again\n",
            "中".repeat(300)
        ),
    )
    .unwrap();
    let result = tools.code_search(CodeSearchArgs {
        max_hits: Some(1),
        ..search_args("hello")
    });
    assert!(result.contains("L1: hello"), "{result}");
    assert!(result.contains("L2: after one"), "{result}");
    assert!(result.contains("L3: after two"), "{result}");
    assert!(!result.contains("L4:"), "{result}");
    assert!(result.contains("limited"));
    let first = result.lines().find(|line| line.starts_with("L1:")).unwrap();
    assert_eq!(first.strip_prefix("L1: ").unwrap().chars().count(), 200);
}

#[test]
fn batch_read_slices_one_based_lines_and_caps_multibyte_output_at_96kib() {
    let (temp, tools) = workspace();
    fs::write(
        temp.path().join("资料.txt"),
        "第一行\r\nsecond\r\nthird\r\nfourth\r\n",
    )
    .unwrap();
    let result = tools.batch_read(BatchReadArgs {
        items: vec![ReadItem {
            path: "资料.txt".into(),
            start_line: Some(2),
            end_line: Some(3),
        }],
    });
    assert_eq!(
        result,
        "=== 资料.txt [Lines 2-3 / 4] ===\nL2: second\nL3: third\n"
    );
    fs::write(temp.path().join("large.txt"), "中文".repeat(20_000)).unwrap();
    let result = tools.batch_read(BatchReadArgs {
        items: vec![ReadItem {
            path: "large.txt".into(),
            start_line: None,
            end_line: None,
        }],
    });
    assert!(result.len() <= TOOL_RESPONSE_BYTES);
    assert!(result.is_char_boundary(result.len()));
    assert!(result.contains("BATCH_READ_TRUNCATION"));
    assert!(result.contains("\"remaining_start_line\":1"));
    let too_many = (0..9)
        .map(|_| ReadItem {
            path: "资料.txt".into(),
            start_line: None,
            end_line: None,
        })
        .collect();
    assert!(
        tools
            .batch_read(BatchReadArgs { items: too_many })
            .contains("at most 8")
    );
    assert!(
        tools
            .batch_read(BatchReadArgs {
                items: vec![ReadItem {
                    path: "资料.txt".into(),
                    start_line: Some(0),
                    end_line: None
                }]
            })
            .contains("1-based")
    );
}

#[tokio::test]
async fn patch_preflight_refuses_duplicate_matches_and_invalid_paths_without_any_disk_write() {
    let (temp, tools) = workspace();
    fs::write(temp.path().join("a.rs"), "unique\n").unwrap();
    fs::write(temp.path().join("b.rs"), "same\nother\nsame\n").unwrap();
    let result = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![
                    patch("a.rs", "unique", "changed"),
                    patch("b.rs", "same", "changed"),
                ],
                verify: None,
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(result.contains("expected 1 matches, actual 2"), "{result}");
    assert_eq!(
        fs::read_to_string(temp.path().join("a.rs")).unwrap(),
        "unique\n"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("b.rs")).unwrap(),
        "same\nother\nsame\n"
    );
    assert!(!temp.path().join(".mcp-trash").exists());
    for bad_path in ["../outside.rs", ".mcp-trash/state.json", ".git/config"] {
        let result = tools
            .safe_patch(
                SafePatchArgs {
                    edits: vec![
                        patch("a.rs", "unique", "changed"),
                        patch(bad_path, "x", "y"),
                    ],
                    verify: None,
                    defang: None,
                },
                CancellationToken::new(),
            )
            .await;
        assert!(result.starts_with("[ERROR]"), "{result}");
        assert_eq!(
            fs::read_to_string(temp.path().join("a.rs")).unwrap(),
            "unique\n"
        );
        assert!(!temp.path().join(".mcp-trash").exists());
    }
}

#[tokio::test]
async fn patch_runs_real_cargo_check_persists_diff_and_rollback_restores_exact_original_bytes() {
    let (temp, tools) = workspace();
    let original = b"pub fn answer() -> u8 { 1 }\r\n";
    crate_fixture(&temp, original);
    let result = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![patch("src/lib.rs", "{ 1 }", "{ 2 }")],
                verify: Some("cargo_check".into()),
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(result.contains("[SNAPSHOT]"), "{result}");
    assert!(result.contains("--- a/src/lib.rs"), "{result}");
    assert!(result.contains("+++ b/src/lib.rs"), "{result}");
    assert!(
        result.contains("[VERIFY RESULT] cargo_check\nstatus: Pass"),
        "{result}"
    );
    assert_eq!(
        fs::read(temp.path().join("src/lib.rs")).unwrap(),
        b"pub fn answer() -> u8 { 2 }\r\n"
    );
    let ledger = WorkspaceLedger::load(temp.path()).unwrap();
    assert_eq!(ledger.data().recent_edits.len(), 1);
    assert!(
        ledger.data().recent_edits[0]
            .diff
            .contains("+pub fn answer()")
    );
    assert_eq!(
        ledger.data().last_check.as_ref().unwrap().status,
        CheckStatus::Pass
    );
    assert!(!ledger.data().last_check.as_ref().unwrap().stale);
    let id = ledger.data().recent_edits[0].snapshot_id.clone();
    // Reloading the context proves this is not merely in-memory rollback state.
    drop(tools);
    let tools = AgentTools::new(temp.path(), allowlist_path(&temp)).unwrap();
    let restored = tools.rollback_last(RollbackLastArgs::default()).await;
    assert!(restored.contains(&format!("[RESTORED] {id}")), "{restored}");
    assert_eq!(fs::read(temp.path().join("src/lib.rs")).unwrap(), original);
    let ledger = WorkspaceLedger::load(temp.path()).unwrap();
    assert_eq!(
        ledger.data().last_rollback.as_ref().unwrap().snapshot_id,
        id
    );
    assert!(ledger.data().last_check.as_ref().unwrap().stale);
}

#[tokio::test]
async fn verify_failure_is_returned_and_ledgered_without_silent_rollback() {
    let (temp, tools) = workspace();
    crate_fixture(&temp, b"pub fn answer() -> u8 { 1 }\n");
    let result = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![patch("src/lib.rs", "{ 1 }", "{ missing_symbol }")],
                verify: Some("cargo_check".into()),
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        result.contains("[VERIFY RESULT] cargo_check\nstatus: Fail"),
        "{result}"
    );
    assert!(result.contains("missing_symbol"), "{result}");
    assert!(result.contains("files kept"));
    assert!(
        fs::read_to_string(temp.path().join("src/lib.rs"))
            .unwrap()
            .contains("missing_symbol")
    );
    let ledger = WorkspaceLedger::load(temp.path()).unwrap();
    let check = ledger.data().last_check.as_ref().unwrap();
    assert_eq!(check.status, CheckStatus::Fail);
    assert!(check.summary.chars().count() <= 500);
    let id = ledger.data().recent_edits[0].snapshot_id.clone();
    let result = tools
        .rollback_last(RollbackLastArgs {
            snapshot_id: Some(id),
        })
        .await;
    assert!(result.starts_with("[RESTORED]"), "{result}");
    assert_eq!(
        fs::read_to_string(temp.path().join("src/lib.rs")).unwrap(),
        "pub fn answer() -> u8 { 1 }\n"
    );
}

#[tokio::test]
async fn git_readonly_verify_returns_diff_snapshot_ledger_and_rollback() {
    let (temp, tools) = workspace();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(temp.path())
            .status()
            .unwrap()
            .success()
    );
    fs::write(temp.path().join(".gitignore"), ".mcp-trash/\n").unwrap();
    let original = "DUP\r\nDUP\r\nUNIQUE\r\n";
    let file = temp.path().join("dup_fixture.txt");
    fs::write(&file, original).unwrap();
    let before = Command::new("git")
        .args(["status", "--short"])
        .current_dir(temp.path())
        .output()
        .unwrap();
    assert!(before.status.success());

    let rejected = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![patch("dup_fixture.txt", "DUP", "REPLACED")],
                verify: Some("git_readonly".into()),
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        rejected.contains("expected 1 matches, actual 2"),
        "{rejected}"
    );
    assert_eq!(fs::read(&file).unwrap(), original.as_bytes());
    assert!(!temp.path().join(".mcp-trash").exists());

    let result = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![patch("dup_fixture.txt", "UNIQUE", "PATCHED")],
                verify: Some("git_readonly".into()),
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(result.starts_with("[SNAPSHOT] "), "{result}");
    assert!(result.contains("--- a/dup_fixture.txt"), "{result}");
    assert!(result.contains("-UNIQUE"), "{result}");
    assert!(result.contains("+PATCHED"), "{result}");
    assert!(
        result.contains("[VERIFY RESULT] git_readonly\nstatus: Pass; exit_code: Some(0)"),
        "{result}"
    );
    assert_eq!(
        fs::read(&file).unwrap(),
        original.replace("UNIQUE", "PATCHED").as_bytes()
    );
    let ledger = WorkspaceLedger::load(temp.path()).unwrap();
    assert!(ledger.data().last_check.is_none());
    let verification = ledger.data().last_verification.as_ref().unwrap();
    assert_eq!(verification.preset, "git_readonly");
    assert_eq!(verification.result.status, CheckStatus::Pass);
    assert!(!verification.result.stale);
    let snapshot_id = result
        .lines()
        .next()
        .unwrap()
        .trim_start_matches("[SNAPSHOT] ");
    let restored = tools
        .rollback_last(RollbackLastArgs {
            snapshot_id: Some(snapshot_id.into()),
        })
        .await;
    assert!(restored.starts_with("[RESTORED] "), "{restored}");
    assert_eq!(fs::read(&file).unwrap(), original.as_bytes());
    let after = Command::new("git")
        .args(["status", "--short"])
        .current_dir(temp.path())
        .output()
        .unwrap();
    assert!(after.status.success());
    assert_eq!(after.stdout, before.stdout);
}

#[tokio::test]
async fn custom_readonly_verify_and_large_diff_keep_verification_footer_visible() {
    let (temp, _) = workspace();
    let path = allowlist_path(&temp);
    let mut source = fs::read_to_string(&path).unwrap();
    source.push_str(
        "\n[presets.rust_version]\nprogram='rustc'\nfixed_args=['--version']\nread_only=true\n",
    );
    fs::write(&path, source).unwrap();
    let tools = AgentTools::new(temp.path(), path).unwrap();
    let original = "old\n".repeat(6000);
    let updated = "新内容\n".repeat(6000);
    fs::write(temp.path().join("large.txt"), &original).unwrap();
    let result = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![patch("large.txt", &original, &updated)],
                verify: Some("rust_version".into()),
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(result.len() <= TOOL_RESPONSE_BYTES);
    assert!(result.contains("diff truncated"), "{}", result.len());
    assert!(result.contains("[VERIFY RESULT] rust_version\nstatus: Pass"));
    assert_eq!(
        fs::read_to_string(temp.path().join("large.txt")).unwrap(),
        updated
    );
    let ledger = WorkspaceLedger::load(temp.path()).unwrap();
    assert!(
        ledger.data().last_check.is_none(),
        "rustc --version is not cargo_check"
    );
    assert_eq!(
        ledger.data().last_verification.as_ref().unwrap().preset,
        "rust_version"
    );
}

#[tokio::test]
async fn verify_authorization_is_checked_before_writing_and_cancel_before_patch_is_clean() {
    let (temp, tools) = workspace();
    fs::write(temp.path().join("file.rs"), "old\n").unwrap();
    for preset in ["cargo_test", "not-a-preset"] {
        let result = tools
            .safe_patch(
                SafePatchArgs {
                    edits: vec![patch("file.rs", "old", "new")],
                    verify: Some(preset.into()),
                    defang: None,
                },
                CancellationToken::new(),
            )
            .await;
        assert!(result.starts_with("[ERROR]"), "{result}");
        assert_eq!(
            fs::read_to_string(temp.path().join("file.rs")).unwrap(),
            "old\n"
        );
        assert!(!temp.path().join(".mcp-trash").exists());
    }
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![patch("file.rs", "old", "new")],
                verify: None,
                defang: None,
            },
            cancel,
        )
        .await;
    assert!(result.contains("cancelled"));
    assert!(!temp.path().join(".mcp-trash").exists());
}

#[tokio::test]
async fn failed_ledger_commit_compensates_every_written_file() {
    let (temp, tools) = workspace();
    fs::write(temp.path().join("a.rs"), "a-old\n").unwrap();
    fs::write(temp.path().join("b.rs"), "b-old\n").unwrap();
    // Deliberately make atomic state-file persist fail AFTER both file renames.
    fs::create_dir_all(temp.path().join(".mcp-trash/state.json")).unwrap();
    let result = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![patch("a.rs", "old", "new"), patch("b.rs", "old", "new")],
                verify: None,
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(result.contains("all applied writes restored"), "{result}");
    assert_eq!(
        fs::read_to_string(temp.path().join("a.rs")).unwrap(),
        "a-old\n"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("b.rs")).unwrap(),
        "b-old\n"
    );
    assert!(temp.path().join(".mcp-trash/state.json").is_dir());
}

#[tokio::test]
async fn safe_patch_create_overwrite_delete_eol_and_rollback_are_closed_loop() {
    let (temp, tools) = workspace();
    let created = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![PatchEdit {
                    path: "nested/new.txt".into(),
                    old_str: String::new(),
                    new_str: "first\nline\n".into(),
                    expect: None,
                    op: PatchOp::Create,
                    eol: LineEndingMode::Crlf,
                    ..Default::default()
                }],
                verify: None,
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(created.contains("[SNAPSHOT]"), "{created}");
    let file = temp.path().join("nested/new.txt");
    assert_eq!(fs::read(&file).unwrap(), b"first\r\nline\r\n");

    let overwritten = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![PatchEdit {
                    path: "nested/new.txt".into(),
                    old_str: String::new(),
                    new_str: "replacement\n".into(),
                    expect: None,
                    op: PatchOp::Overwrite,
                    eol: LineEndingMode::Lf,
                    ..Default::default()
                }],
                verify: None,
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(overwritten.contains("[CHANGE SUMMARY]"), "{overwritten}");
    assert_eq!(fs::read(&file).unwrap(), b"replacement\n");
    assert!(
        tools
            .rollback_last(RollbackLastArgs::default())
            .await
            .contains("[RESTORED]")
    );
    assert_eq!(fs::read(&file).unwrap(), b"first\r\nline\r\n");

    fs::write(temp.path().join("crlf.txt"), b"alpha\r\nbeta\r\n").unwrap();
    let preserved = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![PatchEdit {
                    path: "crlf.txt".into(),
                    old_str: "alpha\r\nbeta".into(),
                    new_str: "one\ntwo".into(),
                    expect: None,
                    op: PatchOp::Replace,
                    eol: LineEndingMode::Preserve,
                    ..Default::default()
                }],
                verify: None,
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(preserved.contains("[SNAPSHOT]"), "{preserved}");
    assert_eq!(
        fs::read(temp.path().join("crlf.txt")).unwrap(),
        b"one\r\ntwo\r\n"
    );

    let deleted = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![PatchEdit {
                    path: "nested/new.txt".into(),
                    old_str: String::new(),
                    new_str: String::new(),
                    expect: None,
                    op: PatchOp::Delete,
                    eol: LineEndingMode::Preserve,
                    ..Default::default()
                }],
                verify: None,
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(deleted.contains("deleted"), "{deleted}");
    assert!(!file.exists());
    assert!(
        tools
            .rollback_last(RollbackLastArgs::default())
            .await
            .contains("[RESTORED]")
    );
    assert_eq!(fs::read(&file).unwrap(), b"first\r\nline\r\n");
}

#[tokio::test]
async fn safe_patch_create_refuses_existing_file_without_mutation() {
    let (temp, tools) = workspace();
    fs::write(temp.path().join("exists.txt"), "untouched").unwrap();
    let result = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![PatchEdit {
                    path: "exists.txt".into(),
                    old_str: String::new(),
                    new_str: "replaced".into(),
                    expect: None,
                    op: PatchOp::Create,
                    eol: LineEndingMode::Preserve,
                    ..Default::default()
                }],
                verify: None,
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(result.contains("already exists"), "{result}");
    assert_eq!(
        fs::read_to_string(temp.path().join("exists.txt")).unwrap(),
        "untouched"
    );
}

#[tokio::test]
async fn same_file_edits_are_sequential_and_multi_file_rollback_is_exact() {
    let (temp, tools) = workspace();
    fs::write(temp.path().join("a.txt"), "same same\r\n").unwrap();
    fs::write(temp.path().join("b.txt"), "原始\n").unwrap();
    let result = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![
                    PatchEdit {
                        expect: Some(2),
                        ..patch("a.txt", "same", "next")
                    },
                    patch("a.txt", "next next", "final"),
                    patch("b.txt", "原始", "修改"),
                ],
                verify: None,
                defang: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(result.starts_with("[SNAPSHOT]"), "{result}");
    assert_eq!(
        fs::read_to_string(temp.path().join("a.txt")).unwrap(),
        "final\r\n"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("b.txt")).unwrap(),
        "修改\n"
    );
    let result = tools.rollback_last(RollbackLastArgs::default()).await;
    assert!(result.starts_with("[RESTORED]"), "{result}");
    assert_eq!(
        fs::read(temp.path().join("a.txt")).unwrap(),
        b"same same\r\n"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("b.txt")).unwrap(),
        "原始\n"
    );
}

#[tokio::test]
async fn concurrent_patches_are_serialized_and_only_one_can_match_the_original() {
    let (temp, tools) = workspace();
    fs::write(temp.path().join("a.rs"), "old\n").unwrap();
    let first = tools.safe_patch(
        SafePatchArgs {
            edits: vec![patch("a.rs", "old", "first")],
            verify: None,
            defang: None,
        },
        CancellationToken::new(),
    );
    let second = tools.safe_patch(
        SafePatchArgs {
            edits: vec![patch("a.rs", "old", "second")],
            verify: None,
            defang: None,
        },
        CancellationToken::new(),
    );
    let (first, second) = tokio::join!(first, second);
    assert_eq!(
        [&first, &second]
            .into_iter()
            .filter(|text| text.starts_with("[SNAPSHOT]"))
            .count(),
        1,
        "{first}\n{second}"
    );
    assert_eq!(
        WorkspaceLedger::load(temp.path())
            .unwrap()
            .data()
            .recent_edits
            .len(),
        1
    );
}

#[tokio::test]
async fn concurrent_non_conflicting_patches_and_rollbacks_auto_coalesce() {
    let (temp, tools) = workspace();
    crate_fixture(
        &temp,
        b"pub mod extra;\npub fn alpha() -> u8 { 1 }\npub fn beta() -> u8 { 2 }\n",
    );
    fs::write(
        temp.path().join("src/extra.rs"),
        "pub fn gamma() -> u8 { 3 }\n",
    )
    .unwrap();

    let first = tools.safe_patch(
        SafePatchArgs {
            edits: vec![patch(
                "src/lib.rs",
                "alpha() -> u8 { 1 }",
                "alpha() -> u8 { 10 }",
            )],
            verify: Some("cargo_check".into()),
            defang: None,
        },
        CancellationToken::new(),
    );
    let second = tools.safe_patch(
        SafePatchArgs {
            edits: vec![
                patch("src/lib.rs", "beta() -> u8 { 2 }", "beta() -> u8 { 20 }"),
                patch(
                    "src/extra.rs",
                    "gamma() -> u8 { 3 }",
                    "gamma() -> u8 { 30 }",
                ),
            ],
            verify: Some("cargo_check".into()),
            defang: None,
        },
        CancellationToken::new(),
    );
    let (res1, res2) = tokio::join!(first, second);
    assert!(
        res1.contains("[COALESCED] merged 2 concurrent safe_patch calls"),
        "{res1}"
    );
    assert_eq!(res1, res2);
    assert!(res1.contains("status: Pass"), "{res1}");

    let lib_after = fs::read_to_string(temp.path().join("src/lib.rs")).unwrap();
    assert!(
        lib_after.contains("alpha() -> u8 { 10 }") && lib_after.contains("beta() -> u8 { 20 }")
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("src/extra.rs")).unwrap(),
        "pub fn gamma() -> u8 { 30 }\n"
    );

    let trash_dir = temp.path().join(".mcp-trash");
    let snap_count = fs::read_dir(&trash_dir)
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().file_type().unwrap().is_dir())
        .count();
    assert_eq!(snap_count, 1, "expected 1 coalesced snapshot directory");

    let ledger = WorkspaceLedger::load(temp.path()).unwrap();
    assert_eq!(
        ledger.data().last_check.as_ref().unwrap().status,
        CheckStatus::Pass
    );

    let rb1 = tools.rollback_last(RollbackLastArgs::default());
    let rb2 = tools.rollback_last(RollbackLastArgs::default());
    let (rb_out1, rb_out2) = tokio::join!(rb1, rb2);
    assert!(
        rb_out1.contains("[COALESCED] merged 2 concurrent rollback_last calls"),
        "{rb_out1}"
    );
    assert_eq!(rb_out1, rb_out2);
    assert_eq!(
        fs::read_to_string(temp.path().join("src/extra.rs")).unwrap(),
        "pub fn gamma() -> u8 { 3 }\n"
    );
}

#[tokio::test]
async fn scoped_exec_rejects_unknown_commands_injection_and_updates_real_cargo_check_ledger() {
    let (temp, tools) = workspace();
    crate_fixture(&temp, b"pub fn answer() -> u8 { 42 }\n");
    for (preset, args) in [
        ("cmd", vec!["/c", "dir"]),
        ("cargo_test", vec!["--help;whoami"]),
        ("cargo_test", vec!["$HOME"]),
        ("git_readonly", vec!["branch", "-D", "main"]),
    ] {
        let result = tools
            .scoped_exec(
                ScopedExecArgs {
                    preset: preset.into(),
                    args: Some(args.into_iter().map(str::to_owned).collect()),
                    subpath: None,
                    timeout_ms: None,
                },
                CancellationToken::new(),
            )
            .await;
        assert!(result.starts_with("[ERROR]"), "{result}");
    }
    assert!(!temp.path().join(".mcp-trash").exists());
    let result = tools
        .scoped_exec(
            ScopedExecArgs {
                preset: "cargo_check".into(),
                args: None,
                subpath: None,
                timeout_ms: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(result.contains("status: Pass"), "{result}");
    assert_eq!(
        WorkspaceLedger::load(temp.path())
            .unwrap()
            .data()
            .last_check
            .as_ref()
            .unwrap()
            .status,
        CheckStatus::Pass
    );
}

#[test]
fn binary_startup_fails_closed_for_missing_malformed_or_in_root_allowlist() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let binary = env!("CARGO_BIN_EXE_gemlatch");
    let run = |allowlist: &Path| {
        Command::new(binary)
            .arg("--root")
            .arg(&root)
            .arg("--allowlist")
            .arg(allowlist)
            .output()
            .unwrap()
    };

    // No allowlist anywhere near the executable: fail closed.
    let missing = run(&temp.path().join("missing.toml"));
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("os error 2"));

    // A malformed allowlist outside the root is a real parse error, not a missing file.
    let malformed_path = temp.path().join("malformed.toml");
    fs::write(&malformed_path, "bad = [").unwrap();
    let malformed = run(&malformed_path);
    assert!(!malformed.status.success());
    assert!(String::from_utf8_lossy(&malformed.stderr).contains("invalid allowlist"));

    // A valid allowlist inside --root is rejected so the model cannot edit it.
    let inside_path = root.join("allowlist.toml");
    fs::write(&inside_path, include_str!("../allowlist.toml")).unwrap();
    let inside = run(&inside_path);
    assert!(!inside.status.success());
    assert!(String::from_utf8_lossy(&inside.stderr).contains("inside --root"));
    assert!(!root.join(".mcp-trash").exists());
}

#[tokio::test]
async fn nested_git_workspace_does_not_leak_sibling_status() {
    let repo = tempdir().unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo.path())
            .status()
            .unwrap()
            .success()
    );
    fs::write(
        repo.path().join("outside-secret.txt"),
        "not part of workspace",
    )
    .unwrap();
    let root = repo.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let config = repo.path().join("allowlist.toml");
    fs::write(&config, include_str!("../allowlist.toml")).unwrap();
    let tools = AgentTools::new(&root, config).unwrap();
    let result = tools
        .workspace_snapshot(WorkspaceSnapshotArgs::default())
        .await;
    assert!(result.contains("[git status --short]"), "{result}");
    assert!(!result.contains("outside-secret"), "{result}");
}

struct NativeFixture {
    _build: TempDir,
    program: PathBuf,
}

impl NativeFixture {
    fn compile() -> Self {
        let build = tempdir().unwrap();
        let program = build.path().join(if cfg!(windows) {
            "process-fixture.exe"
        } else {
            "process-fixture"
        });
        let result = Command::new("rustc")
            .arg("--edition=2024")
            .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/support/process_fixture.rs"))
            .arg("-o")
            .arg(&program)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        Self {
            _build: build,
            program,
        }
    }

    fn executor(&self, temp: &Workspace, mode: &str) -> AllowlistExecutor {
        let source = format!(
            "max_timeout_ms=60000\n[presets.native]\nprogram={}\nfixed_args=['{}']\n",
            serde_json::to_string(&self.program.to_string_lossy()).unwrap(),
            mode
        );
        let path = temp._temp.path().join("allowlist.toml");
        fs::write(&path, source).unwrap();
        AllowlistExecutor::load(temp.path(), path).unwrap()
    }
}

#[tokio::test]
async fn executor_merges_real_stdout_stderr_bounds_live_output_and_preserves_exit_code() {
    let fixture = NativeFixture::compile();
    let temp = Workspace::new();
    let executor = fixture.executor(&temp, "output");
    let result = executor
        .execute("native", &[], None, CancellationToken::new())
        .await
        .unwrap();
    assert!(result.passed());
    assert!(result.output.contains("stdout-marker"));
    assert!(result.output.contains("stderr-marker"));
    let executor = fixture.executor(&temp, "flood");
    let result = executor
        .execute("native", &[], None, CancellationToken::new())
        .await
        .unwrap();
    assert!(result.passed());
    assert!(result.output.starts_with("HEAD-MARKER"));
    assert!(result.output.contains("output truncated"));
    assert!(result.output.ends_with("TAIL-MARKER\n"));
    assert!(result.output.len() < 17000);
    let executor = fixture.executor(&temp, "fail");
    let result = executor
        .execute("native", &[], None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.status, ExecStatus::Fail);
    assert_eq!(result.exit_code, Some(7));
}

#[tokio::test]
async fn executor_timeout_cancellation_and_future_drop_kill_real_children() {
    let fixture = NativeFixture::compile();
    let timeout_dir = Workspace::new();
    let executor = fixture.executor(&timeout_dir, "slow");
    let started = Instant::now();
    let result = executor
        .execute("native", &[], Some(100), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.status, ExecStatus::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(2));
    let cancel_dir = Workspace::new();
    let executor = fixture.executor(&cancel_dir, "slow");
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let task = tokio::spawn(async move { executor.execute("native", &[], None, token).await });
    wait_started(&cancel_dir).await;
    cancel.cancel();
    assert_eq!(task.await.unwrap().unwrap().status, ExecStatus::Cancelled);
    let drop_dir = Workspace::new();
    let executor = Arc::new(fixture.executor(&drop_dir, "slow"));
    let task = tokio::spawn(async move {
        executor
            .execute("native", &[], None, CancellationToken::new())
            .await
    });
    wait_started(&drop_dir).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(1400)).await;
    for temp in [&timeout_dir, &cancel_dir, &drop_dir] {
        assert!(
            !temp.path().join("survived").exists(),
            "child survived in {}",
            temp.path().display()
        );
    }
}

async fn wait_started(temp: &Workspace) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !temp.path().join("started").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("native child did not start");
}
