//! Free-form shell execution. Only the *initial working directory* is checked
//! by SandboxPath; this does not constrain shell commands, paths, filesystem
//! access, network access, or privileges. This is not an OS sandbox.

use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use schemars::JsonSchema;
use serde::Deserialize;
use tempfile::TempPath;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::process::{self, ProcessResult};
use crate::sandbox::{SandboxError, SandboxPath, strip_verbatim_prefix};

pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
pub const MAX_TIMEOUT_MS: u64 = 300_000;
pub const MAX_ACCEPTANCE_TIMEOUT_MS: u64 = 600_000;
/// Each stream retains 64 KiB of raw output: 8 KiB head + 56 KiB tail.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Shell {
    #[default]
    #[serde(rename = "powershell", alias = "power_shell", alias = "PowerShell")]
    PowerShell,
    #[serde(alias = "Cmd", alias = "CMD")]
    Cmd,
    #[serde(alias = "Sh", alias = "SH")]
    Sh,
}

impl Shell {
    pub fn platform_default() -> Self {
        #[cfg(windows)]
        {
            Self::PowerShell
        }
        #[cfg(not(windows))]
        {
            Self::Sh
        }
    }
}

/// Run a nonempty shell command in root or an existing, safe relative subpath.
/// The optional timeout defaults to 60s, is capped at 300s, and rejects zero.
/// On non-Windows, PowerShell requires `pwsh` on PATH and Cmd is unsupported.
pub async fn execute(
    root: &Path,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    timeout_ms: Option<u64>,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    let sandbox = SandboxPath::new(root).map_err(sandbox_error)?;
    execute_with_sandbox(&sandbox, command, subpath, shell, timeout_ms, cancel).await
}

pub async fn execute_with_sandbox(
    sandbox: &SandboxPath,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    timeout_ms: Option<u64>,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    let timeout_ms = validate_arguments(command, timeout_ms)?;
    execute_with_sandbox_limit(
        sandbox,
        command,
        subpath,
        shell,
        timeout_ms,
        MAX_TIMEOUT_MS,
        cancel,
    )
    .await
}

pub struct ShellExecutionOptions {
    pub timeout_ms: u64,
    pub max_timeout_ms: u64,
    pub max_output_bytes: usize,
    pub stream: Option<tokio::sync::mpsc::Sender<process::ProcessOutputChunk>>,
}

pub async fn execute_with_sandbox_limit(
    sandbox: &SandboxPath,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    timeout_ms: u64,
    max_timeout_ms: u64,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    execute_with_sandbox_limits_and_output(
        sandbox,
        command,
        subpath,
        shell,
        cancel,
        ShellExecutionOptions {
            timeout_ms,
            max_timeout_ms,
            max_output_bytes: MAX_OUTPUT_BYTES,
            stream: None,
        },
    )
    .await
}

pub async fn execute_with_sandbox_limits_and_output(
    sandbox: &SandboxPath,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    cancel: CancellationToken,
    options: ShellExecutionOptions,
) -> io::Result<ProcessResult> {
    let timeout_ms =
        validate_arguments_with_limit(command, Some(options.timeout_ms), options.max_timeout_ms)?;
    if options.max_output_bytes == 0 {
        return Err(invalid("output buffer limit must be positive"));
    }
    let cwd = resolve_cwd_with_sandbox(sandbox, subpath)?;
    let (mut invocation, _script_lifetime) = build_command(command, shell)?;
    invocation.current_dir(strip_verbatim_prefix(cwd));
    process::run_with_capture_stream(
        invocation,
        timeout_ms,
        options.max_output_bytes,
        process::CaptureMode::HeadTail,
        cancel,
        options.stream,
    )
    .await
}

fn validate_arguments(command: &str, timeout_ms: Option<u64>) -> io::Result<u64> {
    validate_arguments_with_limit(command, timeout_ms, MAX_TIMEOUT_MS)
}

fn validate_arguments_with_limit(
    command: &str,
    timeout_ms: Option<u64>,
    max_timeout_ms: u64,
) -> io::Result<u64> {
    if command.trim().is_empty() {
        return Err(invalid("command must not be empty"));
    }
    if command.contains('\0') {
        return Err(invalid("command must not contain NUL"));
    }
    let timeout_ms = timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    if timeout_ms == 0 {
        return Err(invalid("timeout_ms must be positive"));
    }
    Ok(timeout_ms.min(max_timeout_ms))
}

#[cfg(test)]
fn resolve_cwd(root: &Path, subpath: Option<&str>) -> io::Result<PathBuf> {
    let sandbox = SandboxPath::new(root).map_err(sandbox_error)?;
    resolve_cwd_with_sandbox(&sandbox, subpath)
}

pub(crate) fn resolve_cwd_with_sandbox(
    sandbox: &SandboxPath,
    subpath: Option<&str>,
) -> io::Result<PathBuf> {
    let relative = subpath.unwrap_or(".");
    if sandbox.is_unrestricted() {
        if relative.is_empty() || relative.contains('\0') {
            return Err(invalid("subpath must not be empty or contain NUL"));
        }
    } else {
        validate_relative_subpath(relative)?;
    }
    let cwd = sandbox.resolve_existing(relative).map_err(sandbox_error)?;
    if !cwd.is_dir() {
        return Err(invalid("subpath must name an existing directory"));
    }
    Ok(cwd)
}

fn validate_relative_subpath(subpath: &str) -> io::Result<()> {
    // Apply Windows-like checks on every host, not only Windows. This rejects
    // drive-relative paths, UNC/verbatim paths, ADS syntax and backslash '..'.
    if subpath.is_empty()
        || subpath.contains('\0')
        || subpath.contains(':')
        || subpath.starts_with(['/', '\\'])
        || subpath.split(['/', '\\']).any(|part| part == "..")
        || Path::new(subpath).components().any(|component| {
            matches!(
                component,
                Component::Prefix(_) | Component::RootDir | Component::ParentDir
            )
        })
    {
        return Err(invalid(
            "subpath must be a safe relative path without parent traversal",
        ));
    }
    Ok(())
}

fn build_command(command: &str, shell: Shell) -> io::Result<(Command, Option<TempPath>)> {
    let invocation = match shell {
        Shell::PowerShell => {
            let mut invocation = Command::new(powershell_program());
            let script = powershell_script(command);
            let utf16le: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let encoded = STANDARD.encode(utf16le);
            if encoded.len() < 24_000 {
                invocation.args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-EncodedCommand",
                    &encoded,
                ]);
                return Ok((invocation, None));
            }
            let mut script_file = tempfile::Builder::new().suffix(".ps1").tempfile()?;
            script_file.write_all(b"\xEF\xBB\xBF")?;
            script_file.write_all(script.as_bytes())?;
            script_file.as_file().sync_all()?;
            // Close the write handle via into_temp_path() before spawning: pwsh.exe opens
            // `-File` scripts with FileShare.Read, which rejects open write handles on Windows.
            let script_path = script_file.into_temp_path();
            invocation
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script_path);
            return Ok((invocation, Some(script_path)));
        }
        Shell::Cmd => cmd_command(command)?,
        Shell::Sh => sh_command(command)?,
    };
    Ok((invocation, None))
}

fn sh_command(command: &str) -> io::Result<Command> {
    #[cfg(target_os = "android")]
    {
        android_root_sh_command(command)
    }
    #[cfg(not(target_os = "android"))]
    {
        let mut invocation = Command::new("sh");
        invocation.args(["-c", command]);
        Ok(invocation)
    }
}

#[cfg(target_os = "android")]
fn android_root_sh_command(command: &str) -> io::Result<Command> {
    let euid = unsafe { libc::geteuid() };
    let mut invocation = if euid == 0 {
        let sh = if Path::new("/system/bin/sh").exists() {
            "/system/bin/sh"
        } else {
            "sh"
        };
        let mut cmd = Command::new(sh);
        cmd.args(["-c", command]);
        cmd
    } else {
        let su = [
            "/data/adb/ksu/bin/su",
            "/data/adb/ap/bin/su",
            "/data/adb/magisk/su",
            "/system/bin/su",
            "/system/xbin/su",
            "/debug_ramdisk/su",
            "/sbin/su",
        ]
        .into_iter()
        .find(|candidate| Path::new(candidate).exists())
        .unwrap_or("su");
        let mut cmd = Command::new(su);
        cmd.args(["-c", command]);
        cmd
    };

    invocation.env("PATH", android_merged_path());
    if std::env::var_os("TMPDIR").is_none_or(|v| v.is_empty() || v == "/")
        && Path::new("/data/local/tmp").is_dir()
    {
        invocation.env("TMPDIR", "/data/local/tmp");
    }
    if std::env::var_os("HOME").is_none_or(|v| v.is_empty() || v == "/") {
        if Path::new("/data/adb/gemlatch").is_dir() {
            invocation.env("HOME", "/data/adb/gemlatch");
        } else if Path::new("/data/local/tmp").is_dir() {
            invocation.env("HOME", "/data/local/tmp");
        }
    }
    Ok(invocation)
}

#[cfg(target_os = "android")]
pub(crate) fn android_merged_path() -> std::ffi::OsString {
    let preferred = [
        "/data/adb/ksu/bin",
        "/data/adb/ap/bin",
        "/data/adb/magisk",
        "/sbin",
        "/system/bin",
        "/system/xbin",
        "/vendor/bin",
        "/product/bin",
        "/system_ext/bin",
        "/apex/com.android.runtime/bin",
        "/apex/com.android.art/bin",
    ];
    let mut parts: Vec<PathBuf> = preferred.iter().map(PathBuf::from).collect();
    if let Some(existing) = std::env::var_os("PATH") {
        for segment in std::env::split_paths(&existing) {
            if !segment.as_os_str().is_empty() && !parts.iter().any(|p| p == &segment) {
                parts.push(segment);
            }
        }
    }
    std::env::join_paths(parts).unwrap_or_else(|_| std::ffi::OsString::from(preferred.join(":")))
}

/// Resolve an allowlisted binary name against stock Android system paths before
/// falling back to root-manager overlay directories or inherited `PATH`.
#[cfg(target_os = "android")]
pub(crate) fn android_resolve_program(program: &str) -> std::ffi::OsString {
    let candidate_path = Path::new(program);
    if candidate_path.components().count() > 1 {
        return std::ffi::OsString::from(program);
    }
    let system_first = [
        "/system/bin",
        "/system/xbin",
        "/vendor/bin",
        "/product/bin",
        "/system_ext/bin",
        "/apex/com.android.runtime/bin",
        "/apex/com.android.art/bin",
        "/sbin",
        "/data/adb/ksu/bin",
        "/data/adb/ap/bin",
        "/data/adb/magisk",
    ];
    for dir in system_first {
        let full = Path::new(dir).join(program);
        if full.exists() {
            return full.into_os_string();
        }
    }
    if let Some(existing) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&existing) {
            let full = dir.join(program);
            if full.exists() {
                return full.into_os_string();
            }
        }
    }
    std::ffi::OsString::from(program)
}

fn powershell_script(command: &str) -> String {
    let encoding = concat!(
        "$ProgressPreference = 'SilentlyContinue';\n",
        "$PSDefaultParameterValues['*:Encoding'] = 'utf8';\n",
        "$OutputEncoding = [Console]::InputEncoding = [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false);\n",
        "try {\n",
        "  $ui = $Host.UI.RawUI;\n",
        "  $buffer = $ui.BufferSize;\n",
        "  if ($buffer.Width -lt 4096) {\n",
        "    $ui.BufferSize = [Management.Automation.Host.Size]::new(4096, $buffer.Height)\n",
        "  }\n",
        "} catch { }\n",
    );
    let code_page = if cfg!(windows) {
        "chcp 65001 > $null;\n"
    } else {
        ""
    };
    format!("{encoding}{code_page}{command}")
}

#[cfg(windows)]
fn powershell_program() -> PathBuf {
    find_program_in_path("pwsh.exe", std::env::var_os("PATH").as_deref())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"))
}

#[cfg(not(windows))]
fn powershell_program() -> PathBuf {
    PathBuf::from("pwsh")
}

#[cfg(any(windows, test))]
fn find_program_in_path(program: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let path = path?;
    std::env::split_paths(path)
        .map(|directory| directory.join(program))
        .find(|candidate| candidate.is_file())
}

#[cfg(windows)]
fn cmd_command(command: &str) -> io::Result<Command> {
    let mut invocation = Command::new("cmd.exe");
    invocation.args(["/D", "/S", "/C"]);
    // cmd uses its own quoting rules, not the MSVC argv rules applied by arg().
    // /S strips exactly the wrapper pair; embedded quotes/metacharacters belong
    // to the explicitly supplied free-form shell command and remain unchanged.
    invocation.raw_arg(format!("\"chcp 65001>nul & {command}\""));
    Ok(invocation)
}

#[cfg(not(windows))]
fn cmd_command(_: &str) -> io::Result<Command> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "cmd is only supported on Windows",
    ))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn sandbox_error(error: SandboxError) -> io::Error {
    match error {
        SandboxError::Io(error) => error,
        other => io::Error::new(io::ErrorKind::InvalidInput, other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_commands_and_timeout_defaults_and_cap() {
        for command in ["", " \r\n\t", "hello\0world"] {
            assert_eq!(
                validate_arguments(command, None).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(validate_arguments("echo hi", None).unwrap(), 60_000);
        assert_eq!(
            validate_arguments("echo hi", Some(u64::MAX)).unwrap(),
            300_000
        );
        assert!(validate_arguments("echo hi", Some(0)).is_err());
        assert_eq!(validate_arguments("echo hi", Some(1)).unwrap(), 1);
    }

    #[test]
    fn rejects_absolute_drive_unc_ads_and_both_traversal_styles() {
        for path in [
            "",
            "/tmp",
            "\\tmp",
            "C:\\temp",
            "C:temp",
            "\\\\server\\share",
            "\\\\?\\C:\\temp",
            "..",
            "a/../b",
            "a\\..\\b",
            "a:stream",
            "a\0b",
        ] {
            assert!(
                validate_relative_subpath(path).is_err(),
                "accepted {path:?}"
            );
        }
        for path in [".", "a", "a/b", "资料/子目录", "a\\b", "./a"] {
            assert!(validate_relative_subpath(path).is_ok(), "rejected {path:?}");
        }
    }

    #[test]
    fn cwd_requires_existing_in_root_directory() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("资料")).unwrap();
        std::fs::write(root.path().join("file"), "test").unwrap();
        assert_eq!(
            resolve_cwd(root.path(), None).unwrap(),
            std::fs::canonicalize(root.path()).unwrap()
        );
        assert!(
            resolve_cwd(root.path(), Some("资料"))
                .unwrap()
                .ends_with("资料")
        );
        assert!(resolve_cwd(root.path(), Some("missing")).is_err());
        assert!(resolve_cwd(root.path(), Some("file")).is_err());
        assert!(resolve_cwd(root.path(), root.path().to_str()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cwd_rejects_symlink_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        assert!(resolve_cwd(root.path(), Some("escape")).is_err());
    }

    #[test]
    fn powershell_argument_is_utf16le_base64_with_encoding_prelude() {
        let (command, _script_file) =
            build_command("Write-Output '中文🙂'", Shell::PowerShell).unwrap();
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(
            &args[..4],
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand"
            ]
        );
        let bytes = STANDARD.decode(args[4]).unwrap();
        let units: Vec<_> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        let decoded = String::from_utf16(&units).unwrap();
        assert!(decoded.contains("[Console]::InputEncoding = [Console]::OutputEncoding"));
        assert!(decoded.contains("$OutputEncoding"));
        assert!(decoded.contains("$ProgressPreference = 'SilentlyContinue'"));
        assert!(decoded.contains("$PSDefaultParameterValues['*:Encoding'] = 'utf8'"));
        assert!(decoded.contains("$ui.BufferSize"));
        assert!(decoded.contains("[Management.Automation.Host.Size]::new(4096"));
        assert!(decoded.ends_with("Write-Output '中文🙂'"));
        assert_eq!(decoded.contains("chcp 65001"), cfg!(windows));
    }

    #[test]
    fn powershell_search_prefers_pwsh_and_falls_back_to_windows_powershell() {
        let directory = tempfile::tempdir().unwrap();
        let pwsh = directory.path().join("pwsh.exe");
        std::fs::write(&pwsh, b"test").unwrap();
        let path = std::env::join_paths([directory.path()]).unwrap();
        assert_eq!(find_program_in_path("pwsh.exe", Some(&path)), Some(pwsh));

        let empty = tempfile::tempdir().unwrap();
        let path = std::env::join_paths([empty.path()]).unwrap();
        assert_eq!(find_program_in_path("pwsh.exe", Some(&path)), None);
    }

    #[test]
    fn long_powershell_script_uses_bom_temp_file_and_file_mode() {
        let (command, script_file) = build_command(
            &format!("Write-Output '{}'", "中".repeat(20_000)),
            Shell::PowerShell,
        )
        .unwrap();
        let file = script_file.expect("long scripts keep a temporary script alive");
        let args = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            &args[..6],
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File"
            ]
        );
        assert_eq!(&std::fs::read(&file).unwrap()[..3], &[0xEF, 0xBB, 0xBF]);
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .contains(&"中".repeat(100))
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn long_powershell_script_executes_end_to_end_without_handle_lock() {
        let root = tempfile::tempdir().unwrap();
        let long_cmd = format!(
            "$pad = '{}'; Write-Output ('LEN=' + $pad.Length)",
            "汉".repeat(12_000)
        );
        let res = execute(
            root.path(),
            &long_cmd,
            None,
            Shell::PowerShell,
            Some(20_000),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(res.exit_code, Some(0), "stderr={}", res.stderr);
        assert!(res.stdout.contains("LEN=12000"), "stdout={}", res.stdout);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_suppresses_progress_keeps_wide_tables_and_writes_utf8() {
        let root = tempfile::tempdir().unwrap();
        let long_name = format!("C:\\long\\{}", "x".repeat(240));
        let file = root.path().join("powershell-utf8.txt");
        let command = format!(
            "Write-Progress -Activity 'startup' -Status 'Preparing modules for first use'; [pscustomobject]@{{Path='{long_name}';Value=1}} | Format-Table -AutoSize; Set-Content -LiteralPath 'powershell-utf8.txt' -Value '中文'; [IO.File]::ReadAllText('powershell-utf8.txt')"
        );
        let result = execute(
            root.path(),
            &command,
            None,
            Shell::PowerShell,
            Some(20_000),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(result.exit_code, Some(0), "{}", result.stderr);
        assert!(
            result.stderr.is_empty(),
            "unexpected stderr: {}",
            result.stderr
        );
        assert!(result.stdout.contains(&long_name), "{}", result.stdout);
        assert!(result.stdout.contains("中文"), "{}", result.stdout);
        let written = std::fs::read(&file).unwrap();
        assert!(std::str::from_utf8(&written).is_ok());
        assert!(String::from_utf8_lossy(&written).contains("中文"));
    }

    #[test]
    fn shell_deserialization_and_schema() {
        assert_eq!(Shell::default(), Shell::PowerShell);
        assert_eq!(
            serde_json::from_str::<Shell>("\"powershell\"").unwrap(),
            Shell::PowerShell
        );
        assert_eq!(
            serde_json::from_str::<Shell>("\"cmd\"").unwrap(),
            Shell::Cmd
        );
        assert_eq!(serde_json::from_str::<Shell>("\"sh\"").unwrap(), Shell::Sh);
        assert!(serde_json::from_str::<Shell>("\"bash\"").is_err());
        let schema = serde_json::to_string(&schemars::schema_for!(Shell)).unwrap();
        assert!(schema.contains("powershell") && schema.contains("cmd") && schema.contains("sh"));
    }

    #[cfg(not(windows))]
    #[test]
    fn cmd_is_explicitly_unsupported() {
        assert_eq!(
            build_command("echo test", Shell::Cmd).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }
}
