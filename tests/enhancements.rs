use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use gemlatch::state::WorkspaceLedger;
use gemlatch::tools::*;
use tempfile::{TempDir, tempdir};
use tokio_util::sync::CancellationToken;

struct Workspace {
    _temp: TempDir,
    root: PathBuf,
    config: PathBuf,
}
impl Workspace {
    fn new(config: Option<&str>) -> (Self, AgentTools) {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let path = temp.path().join("allowlist.toml");
        fs::write(&path, config.unwrap_or(include_str!("../allowlist.toml"))).unwrap();
        let tools = AgentTools::new(&root, &path).unwrap();
        (
            Self {
                _temp: temp,
                root,
                config: path,
            },
            tools,
        )
    }
    fn with_shell() -> (Self, AgentTools) {
        let config = include_str!("../allowlist.toml")
            .replace("allow_shell_exec = false", "allow_shell_exec = true");
        Self::new(Some(config.as_str()))
    }
    fn git(&self, args: &[&str]) -> String {
        git(&self.root, args)
    }
}
fn git(root: &Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}
fn item(path: &str, start: Option<usize>) -> ReadItem {
    ReadItem {
        path: path.into(),
        start_line: start,
        end_line: None,
    }
}
fn continuation(text: &str) -> serde_json::Value {
    serde_json::from_str(
        text.split_once("\n[BATCH_READ_TRUNCATION]\n")
            .expect("structured footer")
            .1,
    )
    .unwrap()
}

#[test]
fn default_96kib_batch_limit_has_precise_all_file_continuations() {
    let (workspace, tools) = Workspace::new(None);
    let line = format!("中文{}", "x".repeat(120));
    fs::write(
        workspace.root.join("large.txt"),
        format!("{line}\n").repeat(1800),
    )
    .unwrap();
    fs::write(workspace.root.join("next.txt"), "one\ntwo\n").unwrap();
    let output = tools.batch_read(BatchReadArgs {
        items: vec![item("large.txt", None), item("next.txt", None)],
    });
    assert_eq!(TOOL_RESPONSE_BYTES, 96 * 1024);
    assert!(output.len() > 90 * 1024 && output.len() <= 96 * 1024);
    let metadata = continuation(&output);
    let last = metadata["resume"][0]["last_output_line"].as_u64().unwrap();
    assert!(output.contains(&format!("L{last}: {line}\n")));
    assert!(!output.contains(&format!("L{}:", last + 1)));
    assert_eq!(metadata["resume"][0]["remaining_start_line"], last + 1);
    assert_eq!(metadata["resume"][0]["remaining_end_line"], 1800);
    assert_eq!(metadata["resume"][1]["path"], "next.txt");
    assert!(metadata["resume"][1]["last_output_line"].is_null());
    assert_eq!(metadata["resume"][1]["remaining_end_line"], 2);
    let resumed = tools.batch_read(BatchReadArgs {
        items: vec![item("large.txt", Some(last as usize + 1))],
    });
    assert!(resumed.contains(&format!("L{}: {line}\n", last + 1)));
}

#[test]
fn configured_limits_apply_to_batch_and_search_in_both_directions() {
    for budget in [4096, 128 * 1024] {
        let config = format!(
            "max_response_bytes={budget}\n[presets.check]\nprogram='cargo'\nfixed_args=['--version']\n"
        );
        let (workspace, tools) = Workspace::new(Some(&config));
        let text = format!("match {}\n", "中".repeat(60)).repeat(1800);
        fs::write(workspace.root.join("many.txt"), text).unwrap();
        let output = tools.batch_read(BatchReadArgs {
            items: vec![item("many.txt", None)],
        });
        assert!(output.len() <= budget && output.len() > budget * 9 / 10);
        assert_eq!(continuation(&output)["max_bytes"], budget);
        let search = tools.code_search(CodeSearchArgs {
            pattern: "match".into(),
            subpath: Some("many.txt".into()),
            glob: None,
            context: Some(0),
            max_hits: Some(1800),
            ..Default::default()
        });
        assert!(search.len() <= budget);
        if budget > 96 * 1024 {
            assert!(search.len() > 96 * 1024);
        }
        assert!(workspace.config.exists());
    }
    let (workspace, tools) = Workspace::new(Some(
        "[presets.check]\nprogram='cargo'\nfixed_args=['--version']\n",
    ));
    fs::write(workspace.root.join("many.txt"), "line\n".repeat(25_000)).unwrap();
    let output = tools.batch_read(BatchReadArgs {
        items: vec![item("many.txt", None)],
    });
    assert_eq!(continuation(&output)["max_bytes"], 96 * 1024);
}

#[tokio::test]
async fn git_diff_single_file_staged_base_deleted_paths_and_truncation() {
    let (workspace, tools) = Workspace::new(None);
    workspace.git(&["init", "-q"]);
    fs::create_dir(workspace.root.join("src")).unwrap();
    for path in ["src/中文 name.txt", "other.txt", "removed.txt"] {
        fs::write(workspace.root.join(path), "old\n").unwrap();
    }
    workspace.git(&["add", "."]);
    workspace.git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "fixture",
    ]);
    fs::write(workspace.root.join("src/中文 name.txt"), "new\n").unwrap();
    fs::write(workspace.root.join("other.txt"), "other change\n").unwrap();
    fs::remove_file(workspace.root.join("removed.txt")).unwrap();
    let args = || GitDiffArgs {
        paths: Some(vec!["src/中文 name.txt".into()]),
        ..Default::default()
    };
    let output = tools.git_diff(args(), CancellationToken::new()).await;
    assert!(output.contains("-old\n+new"), "{output}");
    assert!(!output.contains("other change"), "{output}");
    assert!(output.contains("[UNTRACKED]"));
    workspace.git(&["add", "src/中文 name.txt"]);
    let output = tools
        .git_diff(
            GitDiffArgs {
                staged: Some(true),
                base_ref: Some("HEAD".into()),
                context_lines: Some(0),
                ..args()
            },
            CancellationToken::new(),
        )
        .await;
    assert!(output.contains("+new"), "{output}");
    let output = tools
        .git_diff(
            GitDiffArgs {
                paths: Some(vec!["removed.txt".into()]),
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await;
    assert!(output.contains("deleted file mode"), "{output}");
    fs::write(
        workspace.root.join("other.txt"),
        "new long line\n".repeat(20_000),
    )
    .unwrap();
    let output = tools
        .git_diff(
            GitDiffArgs {
                paths: Some(vec!["other.txt".into()]),
                max_bytes: Some(4096),
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await;
    assert!(output.len() <= 4096);
    let meta: serde_json::Value =
        serde_json::from_str(output.split_once("\n[GIT_DIFF_TRUNCATION]\n").unwrap().1).unwrap();
    assert_eq!(meta["path"], "other.txt");
    assert!(meta["remaining_diff_bytes"].as_u64().unwrap() > 0);
    assert!(meta["last_hunk"].as_str().unwrap().starts_with("@@ "));
    for path in [
        "../outside",
        ".git/config",
        ".mcp-trash/state.json",
        ":(glob)**",
        "target/test",
    ] {
        let output = tools
            .git_diff(
                GitDiffArgs {
                    paths: Some(vec![path.into()]),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await;
        assert!(output.starts_with("[ERROR]"), "{path}: {output}");
    }
    let output = tools
        .git_diff(
            GitDiffArgs {
                base_ref: Some("--output=bad".into()),
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await;
    assert!(output.starts_with("[ERROR]"));
}

#[tokio::test]
async fn git_diff_cannot_escape_a_workspace_nested_in_a_repository() {
    let (workspace, _tools) = Workspace::new(None);
    workspace.git(&["init", "-q"]);
    fs::create_dir(workspace.root.join("nested")).unwrap();
    fs::write(workspace.root.join("nested/inside.txt"), "old\n").unwrap();
    fs::write(workspace.root.join("outside.txt"), "old\n").unwrap();
    workspace.git(&["add", "."]);
    fs::write(workspace.root.join("nested/inside.txt"), "INSIDE\n").unwrap();
    fs::write(workspace.root.join("outside.txt"), "OUTSIDE_SECRET\n").unwrap();
    let tools = AgentTools::new(workspace.root.join("nested"), &workspace.config).unwrap();
    let output = tools
        .git_diff(GitDiffArgs::default(), CancellationToken::new())
        .await;
    assert!(output.contains("+INSIDE"), "{output}");
    assert!(!output.contains("OUTSIDE_SECRET"), "{output}");
}

#[test]
fn outline_integrates_ts_tsx_rust_with_precise_lines_and_skips_generated() {
    let (workspace, tools) = Workspace::new(None);
    fs::write(workspace.root.join("types.ts"), "/* interface Fake {} */\nexport interface Props { name: string }\nexport type ID = string;\nexport enum Mode { On }\nexport class Model {\n  run(value: number): void {}\n}\nexport function load(): void {}\n").unwrap();
    fs::write(workspace.root.join("view.tsx"), "import React from 'react';\n// export const Fake = () => 0;\nexport const View = (props: Props) => <div>{props.name}</div>;\n").unwrap();
    fs::write(workspace.root.join("rust.rs"), "pub fn rust() {}\n").unwrap();
    fs::write(workspace.root.join("skip.d.ts"), "interface Skip {}\n").unwrap();
    fs::create_dir(workspace.root.join("dist")).unwrap();
    fs::write(
        workspace.root.join("dist/skip.ts"),
        "interface Generated {}\n",
    )
    .unwrap();
    let output = tools.code_outline(CodeOutlineArgs::default());
    for expected in [
        "L2 export interface Props",
        "L3 export type ID",
        "L4 export enum Mode",
        "L5 export class Model",
        "L6 run",
        "L8 export function load",
        "L3 export const View",
        "rust.rs: L1 pub fn rust",
    ] {
        assert!(output.contains(expected), "missing {expected}: {output}");
    }
    for hidden in ["Fake", "Skip", "Generated", "skip.d.ts"] {
        assert!(!output.contains(hidden), "{output}");
    }
}

#[tokio::test]
async fn shell_exec_is_safe_by_default_and_opt_in_exposes_it() {
    let (_workspace, tools) = Workspace::new(None);
    assert!(!tools.allow_shell_exec());
    let safe = tool_definitions(false);
    assert_eq!(safe.len(), 10);
    assert!(safe.iter().all(|tool| tool.name != "shell_exec"));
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
    assert_eq!(tool_definitions(true).len(), 14);
    assert!(
        tool_definitions(true)
            .iter()
            .any(|tool| tool.name == "shell_exec")
    );
}

#[cfg(windows)]
#[tokio::test]
async fn shell_tool_returns_json_and_persists_audit_on_success_failure_timeout() {
    use gemlatch::shell::Shell;
    let (workspace, tools) = Workspace::with_shell();
    fs::create_dir(workspace.root.join("中文目录")).unwrap();
    for (shell, command, timeout, expected, timed_out) in [
        (
            Shell::PowerShell,
            "[Console]::WriteLine('中文正常'); [Console]::Error.WriteLine('中文错误'); exit 7",
            10_000,
            Some(7),
            false,
        ),
        (Shell::Cmd, "echo 中文正常", 10_000, Some(0), false),
        (
            Shell::PowerShell,
            "Start-Sleep -Seconds 60",
            1000,
            None,
            true,
        ),
    ] {
        let output = tools
            .shell_exec(
                ShellExecArgs {
                    command: command.into(),
                    subpath: Some("中文目录".into()),
                    shell: Some(shell),
                    timeout_ms: Some(timeout),
                    yield_ms: None,
                    defang: None,
                },
                CancellationToken::new(),
            )
            .await;
        let json: serde_json::Value =
            serde_json::from_str(&output).unwrap_or_else(|_| panic!("{output}"));
        assert_eq!(json["timed_out"], timed_out, "{output}");
        if let Some(code) = expected {
            assert_eq!(json["exit_code"], code, "{output}");
        }
        if !timed_out {
            assert!(
                json["stdout"].as_str().unwrap().contains("中文正常"),
                "{output}"
            );
        }
        let ledger = WorkspaceLedger::load(&workspace.root).unwrap();
        let audit = ledger.data().recent_commands.last().unwrap();
        assert_eq!(audit.command, command);
        assert_eq!(audit.timed_out, timed_out);
        assert_eq!(audit.subpath, "中文目录");
        assert!(audit.duration_ms > 0);
    }
}

#[cfg(not(windows))]
#[test]
fn ledger_accepts_and_persists_a_shell_audit_record() {
    use gemlatch::state::CommandRecord;
    let (workspace, _) = Workspace::new(None);
    let mut ledger = WorkspaceLedger::load(&workspace.root).unwrap();
    ledger
        .record_command(CommandRecord {
            command: "test".into(),
            subpath: ".".into(),
            shell: "powershell".into(),
            timestamp: String::new(),
            duration_ms: 42,
            exit_code: Some(0),
            timed_out: false,
            cancelled: false,
            error: None,
        })
        .unwrap();
    assert_eq!(
        WorkspaceLedger::load(&workspace.root)
            .unwrap()
            .data()
            .recent_commands[0]
            .duration_ms,
        42
    );
}

#[tokio::test]
async fn unrestricted_fs_allows_cross_dir_tools_and_protects_control_files() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("root");
    let external = temp.path().join("external");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&external).unwrap();

    let allowlist = temp.path().join("allowlist.toml");
    let secret = temp.path().join("secret.key");
    fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
    fs::write(&secret, "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n").unwrap();

    let ext_file = external.join("lib.rs");
    fs::write(&ext_file, "pub fn ext_hello() -> i32 {\n    1\n}\n").unwrap();
    let ext_allowlist = external.join("allowlist.toml");
    fs::write(&ext_allowlist, "not-protected-copy").unwrap();

    let tools = AgentTools::new_with_options(
        &root,
        &allowlist,
        true,
        vec![allowlist.clone(), secret.clone()],
    )
    .unwrap();

    let ext_str = ext_file.display().to_string();
    let read_out = tools.batch_read(BatchReadArgs {
        items: vec![ReadItem {
            path: ext_str.clone(),
            start_line: Some(1),
            end_line: Some(3),
        }],
    });
    assert!(read_out.contains("ext_hello"), "{read_out}");

    let outline_out = tools.code_outline(CodeOutlineArgs {
        subpath: Some(external.display().to_string()),
        max_files: Some(10),
    });
    assert!(outline_out.contains("pub fn ext_hello"), "{outline_out}");

    let search_out = tools.code_search(CodeSearchArgs {
        pattern: "ext_hello".into(),
        subpath: Some(external.display().to_string()),
        glob: None,
        context: Some(0),
        max_hits: Some(10),
        ..Default::default()
    });
    assert!(search_out.contains("ext_hello"), "{search_out}");

    let snap_out = tools
        .workspace_snapshot(WorkspaceSnapshotArgs {
            subpath: Some(temp.path().display().to_string()),
            depth: Some(2),
            max_entries: Some(100),
        })
        .await;
    assert!(snap_out.contains("external/"), "{snap_out}");
    assert!(!snap_out.contains("secret.key"), "{snap_out}");

    // Protected control files are rejected via both absolute and .. paths.
    let err_secret = tools.batch_read(BatchReadArgs {
        items: vec![ReadItem {
            path: "../secret.key".into(),
            start_line: None,
            end_line: None,
        }],
    });
    assert!(err_secret.contains("[ERROR]"), "{err_secret}");

    let err_patch = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![PatchEdit {
                    path: allowlist.display().to_string(),
                    old_str: "allow_shell_exec = false".into(),
                    new_str: "allow_shell_exec = true".into(),
                    expect: Some(1),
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
    assert!(err_patch.contains("[ERROR]"), "{err_patch}");

    // Cross-directory safe_patch + rollback_last works, and safe mode refuses external rollback.
    let patched = tools
        .safe_patch(
            SafePatchArgs {
                edits: vec![PatchEdit {
                    path: ext_str.clone(),
                    old_str: "    1".into(),
                    new_str: "    42".into(),
                    expect: Some(1),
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
    assert!(patched.contains("[SNAPSHOT]"), "{patched}");
    assert!(fs::read_to_string(&ext_file).unwrap().contains("42"));

    // Safe mode refuses to roll back external absolute snapshot entries.
    let safe_tools = AgentTools::new(&root, &allowlist).unwrap();
    let denied_rb = safe_tools.rollback_last(RollbackLastArgs::default()).await;
    assert!(denied_rb.contains("[ERROR]"), "{denied_rb}");

    // Unrestricted mode restores external file cleanly.
    let restored = tools.rollback_last(RollbackLastArgs::default()).await;
    assert!(restored.contains("[RESTORED]"), "{restored}");
    assert!(fs::read_to_string(&ext_file).unwrap().contains("    1"));

    // git_diff and readonly_exec with subpath (+ relative paths) in external git repo work in unrestricted mode.
    git(&external, &["init"]);
    git(&external, &["config", "user.email", "test@example.com"]);
    git(&external, &["config", "user.name", "Test"]);
    git(&external, &["add", "lib.rs"]);
    git(&external, &["commit", "-m", "init"]);
    fs::write(&ext_file, "pub fn ext_hello() -> i32 {\n    99\n}\n").unwrap();
    fs::write(external.join("other.rs"), "pub fn ignored() {}\n").unwrap();
    let diff = tools
        .git_diff(
            GitDiffArgs {
                subpath: Some(external.display().to_string()),
                paths: Some(vec!["lib.rs".into()]),
                staged: None,
                base_ref: None,
                context_lines: None,
                max_bytes: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(diff.contains("+    99"), "{diff}");

    let ro_git = tools
        .readonly_exec(
            ScopedExecArgs {
                preset: "git_readonly".into(),
                args: Some(vec!["status".into(), "--short".into()]),
                subpath: Some(external.display().to_string()),
                timeout_ms: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(ro_git.contains("status: Pass"), "{ro_git}");
    assert!(ro_git.contains("lib.rs"), "{ro_git}");

    let safe_denied_subpath = safe_tools
        .readonly_exec(
            ScopedExecArgs {
                preset: "git_readonly".into(),
                args: Some(vec!["status".into(), "--short".into()]),
                subpath: Some(external.display().to_string()),
                timeout_ms: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        safe_denied_subpath.starts_with("[ERROR]"),
        "{safe_denied_subpath}"
    );
}
