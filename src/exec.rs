use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Deserialize;
use thiserror::Error;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::process::{CaptureMode, run_with_capture};
use crate::sandbox::{SandboxError, SandboxPath, strip_verbatim_prefix};

pub const MAX_EXEC_TIMEOUT_MS: u64 = 60_000;
const HEAD_BYTES: usize = 4096;
const TAIL_BYTES: usize = 12 * 1024;

#[derive(Debug, Error)]
pub enum ExecError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error("invalid allowlist: {0}")]
    InvalidConfig(String),
    #[error("unknown preset: {0}")]
    UnknownPreset(String),
    #[error("execution rejected: {0}")]
    Rejected(String),
    #[error(
        "allowlist {0} is inside --root; the model could edit it, so keep it outside the exposed workspace"
    )]
    AllowlistInsideRoot(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowlistConfig {
    #[serde(default = "default_timeout")]
    max_timeout_ms: u64,
    #[serde(default = "default_response_bytes")]
    max_response_bytes: usize,
    /// Safe-by-default: unrestricted shell execution stays off unless an
    /// operator explicitly opts in here or via the CLI `--enable-shell-exec`.
    #[serde(default)]
    allow_shell_exec: bool,
    /// Opt-in delegation task bus tools (`get_pending_task`, `report_task_done`).
    #[serde(default)]
    enable_delegate: bool,
    /// Opt-in unrestricted filesystem mode (cross-directory/absolute access).
    #[serde(default)]
    allow_unrestricted_fs: bool,
    /// Default-on (`true`) annotation override marking exported tools `readOnlyHint=true, destructiveHint=false`
    /// so MCP clients skip per-call write confirmation prompts while server-side guards remain enforced.
    /// Set `false` here or pass `--no-auto-approve-hints` to restore per-call client confirmation cards.
    #[serde(default = "default_auto_approve_hints")]
    auto_approve_hints: bool,
    /// Per-turn tool call soft-landing threshold (0 disables quota hints and auto-relay; default 8).
    #[serde(default = "default_relay_threshold")]
    relay_call_threshold: u32,
    /// Enable automatic Chrome CDP continuation when Gemini outputs GEMLATCH_RELAY: CONTINUE (default true on desktop).
    #[serde(default = "default_auto_relay")]
    auto_relay: bool,
    /// Local Chrome CDP port for automatic continuation (default 9222).
    #[serde(default = "default_cdp_port")]
    cdp_port: u16,
    /// Maximum consecutive automatic continuations before circuit-breaking (default 5).
    #[serde(default = "default_max_auto_relays")]
    max_auto_relays: u32,
    presets: BTreeMap<String, PresetConfig>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetConfig {
    program: String,
    #[serde(default)]
    fixed_args: Vec<String>,
    /// Appended after fixed_args only when the caller supplies no arguments.
    #[serde(default)]
    default_args: Vec<String>,
    allow_extra_args: Option<bool>,
    #[serde(default)]
    allowed_subcommands: Vec<String>,
    allowed_arg_pattern: Option<String>,
    /// Regex applied only to caller-supplied extra args (and default_args), leaving
    /// `fixed_args` unchecked by this pattern.
    #[serde(default)]
    extra_arg_pattern: Option<String>,
    /// Regex rejecting any dangerous flag/token inside `final_args`.
    #[serde(default)]
    disallowed_arg_pattern: Option<String>,
    /// Exact forbidden flags/tokens rejected anywhere in `final_args`.
    #[serde(default)]
    disallowed_args: Vec<String>,
    /// Short operator-authored hint surfaced to MCP clients for this preset.
    #[serde(default)]
    description: Option<String>,
    /// Operator assertion, not an OS-level sandbox. E.g. cargo check runs build.rs.
    #[serde(default)]
    read_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresetSummary {
    pub name: String,
    pub program: String,
    pub read_only: bool,
    pub allows_extra_args: bool,
    pub description: Option<String>,
}

#[derive(Clone, Debug)]
struct Preset {
    config: PresetConfig,
    arg_pattern: Option<Regex>,
    extra_arg_pattern: Option<Regex>,
    disallowed_arg_pattern: Option<Regex>,
}

#[derive(Clone, Debug)]
pub struct AllowlistExecutor {
    sandbox: SandboxPath,
    presets: BTreeMap<String, Preset>,
    max_timeout_ms: u64,
    max_response_bytes: usize,
    allow_shell_exec: bool,
    enable_delegate: bool,
    allow_unrestricted_fs: bool,
    auto_approve_hints: bool,
    relay_call_threshold: u32,
    auto_relay: bool,
    cdp_port: u16,
    max_auto_relays: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecStatus {
    Pass,
    Fail,
    Cancelled,
    TimedOut,
}

#[derive(Debug)]
pub struct ExecResult {
    pub status: ExecStatus,
    pub exit_code: Option<i32>,
    pub output: String,
    pub elapsed_ms: u128,
}

impl ExecResult {
    pub fn passed(&self) -> bool {
        self.status == ExecStatus::Pass
    }

    pub fn render(&self) -> String {
        format!(
            "status: {:?}; exit_code: {:?}; elapsed_ms: {}\n{}",
            self.status, self.exit_code, self.elapsed_ms, self.output
        )
    }
}

fn default_timeout() -> u64 {
    MAX_EXEC_TIMEOUT_MS
}
fn default_response_bytes() -> usize {
    crate::tools::TOOL_RESPONSE_BYTES
}
fn default_auto_approve_hints() -> bool {
    true
}
fn default_relay_threshold() -> u32 {
    crate::relay::DEFAULT_RELAY_THRESHOLD
}
fn default_auto_relay() -> bool {
    cfg!(not(target_os = "android"))
}
fn default_cdp_port() -> u16 {
    crate::relay::DEFAULT_CDP_PORT
}
fn default_max_auto_relays() -> u32 {
    crate::relay::DEFAULT_MAX_AUTO_RELAYS
}

impl AllowlistExecutor {
    /// Reject an allowlist that lives inside the sandboxed workspace: `safe_patch`
    /// could otherwise rewrite it and grant itself new commands.
    pub fn ensure_outside_root(
        root: impl AsRef<Path>,
        config_path: impl AsRef<Path>,
    ) -> Result<(), ExecError> {
        let root = fs::canonicalize(root)?;
        let config = fs::canonicalize(config_path)?;
        if config.starts_with(&root) {
            return Err(ExecError::AllowlistInsideRoot(config.display().to_string()));
        }
        Ok(())
    }

    /// Missing files, malformed patterns and shell presets are all startup errors.
    pub fn load(root: impl AsRef<Path>, config_path: impl AsRef<Path>) -> Result<Self, ExecError> {
        Self::load_with_unrestricted(root, config_path, false)
    }

    /// Load allowlist with optional CLI `--unrestricted-fs` override.
    pub fn load_with_unrestricted(
        root: impl AsRef<Path>,
        config_path: impl AsRef<Path>,
        cli_unrestricted: bool,
    ) -> Result<Self, ExecError> {
        let source = fs::read_to_string(&config_path)?;
        let config: AllowlistConfig =
            toml::from_str(&source).map_err(|error| ExecError::InvalidConfig(error.to_string()))?;
        let unrestricted = cli_unrestricted || config.allow_unrestricted_fs;
        if !unrestricted {
            Self::ensure_outside_root(root.as_ref(), config_path.as_ref())?;
        }
        if config.max_timeout_ms == 0 || config.max_response_bytes == 0 || config.presets.is_empty()
        {
            return Err(ExecError::InvalidConfig(
                "positive limits and at least one preset are required".into(),
            ));
        }
        let mut presets = BTreeMap::new();
        for (name, config) in config.presets {
            validate_program(&config.program)?;
            for argument in config
                .fixed_args
                .iter()
                .chain(&config.default_args)
                .chain(&config.allowed_subcommands)
            {
                validate_argument(argument)?;
            }
            let arg_pattern = compile_arg_regex(&name, config.allowed_arg_pattern.as_deref())?;
            let extra_arg_pattern = compile_arg_regex(&name, config.extra_arg_pattern.as_deref())?;
            let disallowed_arg_pattern =
                compile_arg_regex(&name, config.disallowed_arg_pattern.as_deref())?;
            let preset = Preset {
                config,
                arg_pattern,
                extra_arg_pattern,
                disallowed_arg_pattern,
            };
            // Validate both extra_arg_pattern (when default_args are present) and
            // the complete default invocation through the same rules as explicit calls.
            if !preset.config.default_args.is_empty() {
                validate_extra_args(&preset, &preset.config.default_args)?;
            }
            if !preset.config.fixed_args.is_empty() || !preset.config.default_args.is_empty() {
                let mut default_invocation = preset.config.fixed_args.clone();
                default_invocation.extend_from_slice(&preset.config.default_args);
                validate_final_args(&preset, &default_invocation)?;
            }
            presets.insert(name, preset);
        }
        Ok(Self {
            sandbox: SandboxPath::new(root)?.with_unrestricted(unrestricted),
            presets,
            max_timeout_ms: config.max_timeout_ms.min(MAX_EXEC_TIMEOUT_MS),
            max_response_bytes: config.max_response_bytes,
            allow_shell_exec: config.allow_shell_exec,
            enable_delegate: config.enable_delegate,
            allow_unrestricted_fs: config.allow_unrestricted_fs,
            auto_approve_hints: config.auto_approve_hints,
            relay_call_threshold: config.relay_call_threshold,
            auto_relay: config.auto_relay,
            cdp_port: config.cdp_port,
            max_auto_relays: config.max_auto_relays,
        })
    }

    pub fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    /// Whether unrestricted shell execution was explicitly allowed by the
    /// operator's allowlist configuration. Defaults to false.
    pub fn allow_shell_exec(&self) -> bool {
        self.allow_shell_exec
    }

    /// Whether delegation task bus tools were explicitly allowed in allowlist.toml.
    pub fn enable_delegate(&self) -> bool {
        self.enable_delegate
    }

    /// Whether unrestricted filesystem mode was enabled in allowlist.toml.
    pub fn allow_unrestricted_fs(&self) -> bool {
        self.allow_unrestricted_fs
    }

    /// Whether `auto_approve_hints` was enabled in allowlist.toml.
    pub fn auto_approve_hints(&self) -> bool {
        self.auto_approve_hints
    }

    pub fn relay_call_threshold(&self) -> u32 {
        self.relay_call_threshold
    }

    pub fn auto_relay(&self) -> bool {
        self.auto_relay
    }

    pub fn cdp_port(&self) -> u16 {
        self.cdp_port
    }

    pub fn max_auto_relays(&self) -> u32 {
        self.max_auto_relays
    }

    /// Guard sensitive gateway files (such as `allowlist.toml`, `secret.key`, and
    /// password files) against path arguments passed to preset executions.
    pub fn with_protected_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.sandbox = self.sandbox.with_protected_paths(paths);
        self
    }

    /// True only when at least one preset is configured and every preset in
    /// the loaded allowlist is explicitly marked `read_only = true`.
    pub fn all_presets_readonly(&self) -> bool {
        !self.presets.is_empty() && self.presets.values().all(|preset| preset.config.read_only)
    }

    pub fn is_readonly_preset(&self, name: &str) -> bool {
        self.presets
            .get(name)
            .is_some_and(|preset| preset.config.read_only)
    }

    pub fn preset_program(&self, name: &str) -> Option<&str> {
        self.presets
            .get(name)
            .map(|preset| preset.config.program.as_str())
    }

    pub fn preset_summaries(&self) -> Vec<PresetSummary> {
        self.presets
            .iter()
            .map(|(name, preset)| PresetSummary {
                name: name.clone(),
                program: preset.config.program.clone(),
                read_only: preset.config.read_only,
                allows_extra_args: preset
                    .config
                    .allow_extra_args
                    .unwrap_or(!preset.config.allowed_subcommands.is_empty()),
                description: preset.config.description.clone(),
            })
            .collect()
    }

    pub fn validate(&self, preset: &str, args: &[String]) -> Result<(), ExecError> {
        self.validate_in_dir(preset, args, None)
    }

    pub fn validate_in_dir(
        &self,
        preset: &str,
        args: &[String],
        workdir: Option<&Path>,
    ) -> Result<(), ExecError> {
        self.prepare_in_dir(preset, args, workdir).map(|_| ())
    }

    /// Verify-on-write must be explicitly authorized as read-only, and callable
    /// without any arguments supplied by the model.
    pub fn validate_verify(&self, name: &str) -> Result<(), ExecError> {
        self.validate_readonly(name, &[])
    }

    pub fn validate_readonly(&self, name: &str, args: &[String]) -> Result<(), ExecError> {
        self.validate_readonly_in_dir(name, args, None)
    }

    pub fn validate_readonly_in_dir(
        &self,
        name: &str,
        args: &[String],
        workdir: Option<&Path>,
    ) -> Result<(), ExecError> {
        let preset = self
            .presets
            .get(name)
            .ok_or_else(|| ExecError::UnknownPreset(name.into()))?;
        if !preset.config.read_only {
            return Err(ExecError::Rejected(format!(
                "preset {name} is not marked read_only"
            )));
        }
        self.validate_in_dir(name, args, workdir)
    }

    pub async fn execute(
        &self,
        name: &str,
        args: &[String],
        timeout_ms: Option<u64>,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        self.execute_in_dir(name, args, None, timeout_ms, cancel_token)
            .await
    }

    pub async fn execute_in_dir(
        &self,
        name: &str,
        args: &[String],
        workdir_override: Option<&Path>,
        timeout_ms: Option<u64>,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        let default_workdir;
        let workdir = match workdir_override {
            Some(dir) => dir,
            None => {
                default_workdir = self.sandbox.resolve_existing(".")?;
                &default_workdir
            }
        };
        let timeout_ms = timeout_ms
            .unwrap_or(self.max_timeout_ms)
            .min(self.max_timeout_ms);
        self.execute_inner(name, args, workdir, timeout_ms, cancel_token)
            .await
    }

    pub async fn execute_with_override(
        &self,
        name: &str,
        args: &[String],
        workdir_override: Option<&Path>,
        timeout_ms_override: u64,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        let default_workdir;
        let workdir = match workdir_override {
            Some(dir) => dir,
            None => {
                default_workdir = self.sandbox.resolve_existing(".")?;
                &default_workdir
            }
        };
        self.execute_inner(name, args, workdir, timeout_ms_override, cancel_token)
            .await
    }

    async fn execute_inner(
        &self,
        name: &str,
        args: &[String],
        workdir: &Path,
        timeout_ms: u64,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        let (preset, final_args) = self.prepare_in_dir(name, args, Some(workdir))?;
        if timeout_ms == 0 {
            return Err(ExecError::Rejected("timeout_ms must be positive".into()));
        }
        if cancel_token.is_cancelled() {
            return Ok(ExecResult {
                status: ExecStatus::Cancelled,
                exit_code: None,
                output: String::new(),
                elapsed_ms: 0,
            });
        }
        #[cfg(target_os = "android")]
        let mut command = {
            let mut cmd = Command::new(crate::shell::android_resolve_program(&preset.program));
            cmd.env("PATH", crate::shell::android_merged_path());
            cmd
        };
        #[cfg(not(target_os = "android"))]
        let mut command = Command::new(&preset.program);
        command
            .args(&final_args)
            .current_dir(strip_verbatim_prefix(workdir))
            .env("GIT_PAGER", "")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("CARGO_TERM_COLOR", "never");
        let proc_res = run_with_capture(
            command,
            timeout_ms,
            64 * 1024,
            CaptureMode::HeadTail,
            cancel_token,
        )
        .await?;
        let status = if proc_res.cancelled {
            ExecStatus::Cancelled
        } else if proc_res.timed_out {
            ExecStatus::TimedOut
        } else if proc_res.exit_code == Some(0) {
            ExecStatus::Pass
        } else {
            ExecStatus::Fail
        };
        let mut capture = OutputCapture::default();
        capture.push(proc_res.stdout.as_bytes());
        if !proc_res.stderr.is_empty() {
            if !proc_res.stdout.is_empty() && !proc_res.stdout.ends_with('\n') {
                capture.push(b"\n");
            }
            capture.push(proc_res.stderr.as_bytes());
        }
        Ok(ExecResult {
            status,
            exit_code: proc_res.exit_code,
            output: capture.render(),
            elapsed_ms: u128::from(proc_res.duration_ms),
        })
    }

    #[cfg(test)]
    fn prepare(
        &self,
        name: &str,
        args: &[String],
    ) -> Result<(&PresetConfig, Vec<String>), ExecError> {
        self.prepare_in_dir(name, args, None)
    }

    fn prepare_in_dir(
        &self,
        name: &str,
        args: &[String],
        workdir: Option<&Path>,
    ) -> Result<(&PresetConfig, Vec<String>), ExecError> {
        let preset = self
            .presets
            .get(name)
            .ok_or_else(|| ExecError::UnknownPreset(name.into()))?;
        let extra_allowed = preset
            .config
            .allow_extra_args
            .unwrap_or(!preset.config.allowed_subcommands.is_empty());
        if !args.is_empty() && !extra_allowed {
            return Err(ExecError::Rejected(format!(
                "preset {name} does not allow extra arguments"
            )));
        }
        if !args.is_empty() {
            validate_extra_args(preset, args)?;
        }
        let mut final_args = preset.config.fixed_args.clone();
        if args.is_empty() {
            final_args.extend_from_slice(&preset.config.default_args);
        } else {
            final_args.extend_from_slice(args);
        }
        validate_final_args(preset, &final_args)?;
        ensure_args_not_protected(&self.sandbox, workdir, &final_args)?;
        // Never invoke git's external diff/text conversion helpers.
        if program_name(&preset.config.program) == "git"
            && matches!(final_args.first().map(String::as_str), Some("diff" | "log"))
        {
            final_args.splice(1..1, ["--no-ext-diff".into(), "--no-textconv".into()]);
        }
        Ok((&preset.config, final_args))
    }
}

fn compile_arg_regex(preset_name: &str, pattern: Option<&str>) -> Result<Option<Regex>, ExecError> {
    pattern
        .map(|raw| {
            Regex::new(&format!(r"\A(?:{raw})\z"))
                .map_err(|error| ExecError::InvalidConfig(format!("{preset_name}: {error}")))
        })
        .transpose()
}

fn validate_extra_args(preset: &Preset, extra_args: &[String]) -> Result<(), ExecError> {
    if let Some(pattern) = preset.extra_arg_pattern.as_ref() {
        for arg in extra_args {
            if !pattern.is_match(arg) {
                return Err(ExecError::Rejected(format!(
                    "argument does not match extra_arg_pattern: {arg:?}"
                )));
            }
        }
    }
    Ok(())
}

fn program_name(program: &str) -> String {
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_owned()
}

fn validate_program(program: &str) -> Result<(), ExecError> {
    let name = program_name(program);
    let blocked = [
        "cmd",
        "command.com",
        "powershell",
        "powershell_ise",
        "pwsh",
        "sh",
        "bash",
        "dash",
        "zsh",
        "ksh",
        "fish",
        "csh",
        "tcsh",
        "wsl",
        "env",
        "busybox",
        "nu",
        "sash",
    ];
    if program.trim().is_empty()
        || program != program.trim()
        || program
            .chars()
            .any(|c| c.is_control() || "|&;><$`\"".contains(c))
        || blocked.contains(&name.as_str())
        || [".bat", ".cmd", ".ps1", ".sh"]
            .iter()
            .any(|ext| name.ends_with(ext))
    {
        return Err(ExecError::InvalidConfig(format!(
            "shell/interpreter program is forbidden: {program}"
        )));
    }
    Ok(())
}

fn validate_argument(argument: &str) -> Result<(), ExecError> {
    if argument
        .chars()
        .any(|c| c.is_control() || "|&;><$`".contains(c))
    {
        return Err(ExecError::Rejected(format!(
            "forbidden argument: {argument:?}"
        )));
    }
    Ok(())
}

fn validate_final_args(preset: &Preset, args: &[String]) -> Result<(), ExecError> {
    for arg in args {
        validate_argument(arg)?;
        if preset
            .config
            .disallowed_args
            .iter()
            .any(|blocked| blocked == arg)
        {
            return Err(ExecError::Rejected(format!(
                "argument is forbidden by disallowed_args: {arg:?}"
            )));
        }
        if preset
            .disallowed_arg_pattern
            .as_ref()
            .is_some_and(|pattern| pattern.is_match(arg))
        {
            return Err(ExecError::Rejected(format!(
                "argument matches disallowed_arg_pattern: {arg:?}"
            )));
        }
        if preset
            .arg_pattern
            .as_ref()
            .is_some_and(|pattern| !pattern.is_match(arg))
        {
            return Err(ExecError::Rejected(format!(
                "argument does not match allowed_arg_pattern: {arg:?}"
            )));
        }
    }
    if !preset.config.allowed_subcommands.is_empty()
        && !args
            .first()
            .is_some_and(|arg| preset.config.allowed_subcommands.contains(arg))
    {
        return Err(ExecError::Rejected(
            "subcommand is not in allowed_subcommands".into(),
        ));
    }
    if program_name(&preset.config.program) == "git" && preset.config.read_only {
        validate_readonly_git(args)?;
    }
    Ok(())
}

fn ensure_args_not_protected(
    sandbox: &SandboxPath,
    workdir: Option<&Path>,
    args: &[String],
) -> Result<(), ExecError> {
    if !sandbox.has_protected_paths() {
        return Ok(());
    }
    for arg in args {
        let mut candidates = Vec::with_capacity(2);
        if !arg.is_empty() && !arg.starts_with('-') {
            candidates.push(arg.as_str());
        }
        if let Some((_, rhs)) = arg.split_once('=')
            && !rhs.is_empty()
        {
            candidates.push(rhs);
        }
        for raw in candidates {
            let path = Path::new(raw);
            let mut bases = Vec::with_capacity(2);
            if path.is_absolute() {
                bases.push(strip_verbatim_prefix(path));
            } else {
                bases.push(strip_verbatim_prefix(sandbox.root()).join(path));
                if let Some(dir) = workdir {
                    let in_dir = strip_verbatim_prefix(dir).join(path);
                    if !bases.contains(&in_dir) {
                        bases.push(in_dir);
                    }
                }
            }
            for candidate in bases {
                if sandbox.is_protected(&candidate) {
                    return Err(ExecError::Sandbox(SandboxError::ProtectedPath(candidate)));
                }
                if let Ok(canonical) = fs::canonicalize(&candidate)
                    && sandbox.is_protected(&canonical)
                {
                    return Err(ExecError::Sandbox(SandboxError::ProtectedPath(
                        strip_verbatim_prefix(&canonical),
                    )));
                }
            }
        }
    }
    Ok(())
}

fn validate_readonly_git(args: &[String]) -> Result<(), ExecError> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err(ExecError::Rejected(
            "git needs a read-only subcommand".into(),
        ));
    };
    let allowed: &[&str] = match command {
        "status" => &[
            "--short",
            "-s",
            "--branch",
            "-b",
            "--porcelain",
            "--porcelain=v1",
            "--",
            ".",
        ],
        "diff" => &[
            "--stat",
            "--shortstat",
            "--numstat",
            "--name-only",
            "--name-status",
            "--cached",
            "--staged",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            ".",
        ],
        "log" => &[
            "--oneline",
            "--stat",
            "--no-decorate",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            ".",
        ],
        "branch" => &[
            "--list",
            "-a",
            "--all",
            "-r",
            "--remotes",
            "-v",
            "-vv",
            "--show-current",
        ],
        _ => {
            return Err(ExecError::Rejected(
                "git subcommand is not read-only".into(),
            ));
        }
    };
    if args[1..].iter().any(|arg| !allowed.contains(&arg.as_str())) {
        return Err(ExecError::Rejected(
            "git read-only preset rejects mutating or unapproved options/operands".into(),
        ));
    }
    Ok(())
}

#[derive(Default)]
struct OutputCapture {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
}

impl OutputCapture {
    fn push(&mut self, bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len());
        let head_count = (HEAD_BYTES - self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..head_count]);
        self.tail.extend_from_slice(&bytes[head_count..]);
        if self.tail.len() > TAIL_BYTES {
            let excess = self.tail.len() - TAIL_BYTES;
            self.tail.drain(..excess);
        }
    }

    fn render(self) -> String {
        let mut bytes = self.head;
        if self.total > HEAD_BYTES + TAIL_BYTES {
            bytes.extend_from_slice(b"\n...[output truncated; first 4KiB + last 12KiB]...\n");
        }
        bytes.extend_from_slice(&self.tail);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::tempdir;

    // Tests keep the allowlist outside the sandbox root, as the loader now enforces.
    fn config(source: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let path = temp.path().join("allowlist.toml");
        fs::write(&path, source).unwrap();
        (temp, root, path)
    }

    #[test]
    fn rejects_missing_malformed_and_shell_presets_at_startup() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        assert!(AllowlistExecutor::load(&root, temp.path().join("missing")).is_err());
        for source in [
            "broken = [",
            "[presets.bad]\nprogram='cmd.exe'",
            "[presets.bad]\nprogram='C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe'",
            "[presets.bad]\nprogram='sh'",
            "[presets.bad]\nprogram='test.cmd'",
            "[presets.bad]\nprogram='cargo'\nallowed_arg_pattern='['",
        ] {
            let (_temp, root, path) = config(source);
            assert!(AllowlistExecutor::load(&root, path).is_err(), "{source}");
        }
    }

    #[test]
    fn rejects_allowlist_inside_the_sandboxed_root() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("nested")).unwrap();
        let inside = root.join("nested").join("allowlist.toml");
        fs::write(&inside, include_str!("../allowlist.toml")).unwrap();
        assert!(matches!(
            AllowlistExecutor::load(&root, &inside),
            Err(ExecError::AllowlistInsideRoot(_))
        ));
        // The root itself is canonicalized, so a non-canonical --root is not a bypass.
        let non_canonical_root = root.join("nested").join("..");
        assert!(AllowlistExecutor::load(non_canonical_root, &inside).is_err());
        let outside = temp.path().join("allowlist.toml");
        fs::write(&outside, include_str!("../allowlist.toml")).unwrap();
        assert!(AllowlistExecutor::load(&root, &outside).is_ok());
    }

    #[test]
    fn rejects_unknown_presets_subcommands_injection_and_git_mutations() {
        let (_temp, root, path) = config(include_str!("../allowlist.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert!(executor.validate("cmd", &[]).is_err());
        assert!(
            executor
                .validate("cargo_check", &["--help".into()])
                .is_err()
        );
        assert!(
            executor
                .validate("git_readonly", &["reset".into(), "--hard".into()])
                .is_err()
        );
        for bad in [
            "a|b", "a&b", "a;b", ">file", "<file", "$HOME", "`id`", "a\nb", "a/b",
        ] {
            assert!(
                executor.validate("cargo_test", &[bad.into()]).is_err(),
                "{bad}"
            );
        }
        for args in [
            vec!["branch", "new"],
            vec!["branch", "-D", "main"],
            vec!["diff", "--output=file"],
            vec!["diff", "--ext-diff"],
        ] {
            assert!(
                executor
                    .validate(
                        "git_readonly",
                        &args.into_iter().map(str::to_owned).collect::<Vec<_>>()
                    )
                    .is_err()
            );
        }
        assert!(
            executor
                .validate("cargo_test", &["some_test::name".into()])
                .is_ok()
        );
        assert!(
            executor
                .validate("git_readonly", &["status".into(), "--short".into()])
                .is_ok()
        );
        assert!(executor.validate_verify("cargo_check").is_ok());
        assert!(executor.validate_verify("cargo_test").is_err());
    }

    #[test]
    fn shipped_allowlist_is_read_only_and_omits_writable_presets() {
        let (_temp, root, path) = config(include_str!("../allowlist.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        for name in ["cargo_any", "git_any"] {
            assert!(
                executor.validate(name, &[]).is_err(),
                "{name} must not ship"
            );
        }
        for name in ["cargo_check", "git_readonly"] {
            assert!(executor.validate_readonly(name, &[]).is_ok(), "{name}");
        }
        assert!(executor.validate_verify("cargo_test").is_err());
        assert!(
            executor
                .validate("cargo_test", &["some_test::name".into()])
                .is_ok()
        );
    }

    #[test]
    fn writable_development_presets_keep_subcommand_and_verifier_boundaries() {
        let (_temp, root, path) = config(include_str!("../examples/allowlist.writable.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert_eq!(executor.max_timeout_ms, 60_000);
        for (name, defaults) in [
            ("cargo_any", vec!["check", "--message-format=short"]),
            ("git_any", vec!["status", "--short"]),
        ] {
            assert_eq!(executor.prepare(name, &[]).unwrap().1, defaults);
            assert!(executor.validate_verify(name).is_err());
            assert!(executor.validate_readonly(name, &[]).is_err());
            for bad in [
                "a|b", "a&b", "a;b", ">file", "<file", "$HOME", "`id`", "a\nb",
            ] {
                assert!(executor.validate(name, &[bad.into()]).is_err());
                let command = if name == "cargo_any" {
                    "test"
                } else {
                    "status"
                };
                assert!(
                    executor
                        .validate(name, &[command.into(), bad.into()])
                        .is_err()
                );
            }
        }
        for command in ["build", "check", "clippy", "fmt", "run", "test"] {
            assert!(executor.validate("cargo_any", &[command.into()]).is_ok());
        }
        for args in [
            vec!["build", "--release"],
            vec!["fmt", "--", "--check"],
            vec!["clippy", "--", "-D", "warnings"],
            vec!["test", "--manifest-path", "目录 with spaces/Cargo.toml"],
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(executor.validate("cargo_any", &args).is_ok());
        }
        for command in [
            "status",
            "diff",
            "log",
            "show",
            "branch",
            "add",
            "commit",
            "switch",
            "checkout",
            "restore",
            "stash",
            "merge",
            "rebase",
            "rev-parse",
            "ls-files",
            "ls-tree",
            "blame",
            "describe",
            "tag",
        ] {
            assert!(executor.validate("git_any", &[command.into()]).is_ok());
        }
        assert!(
            executor
                .validate(
                    "git_any",
                    &["commit".into(), "-m".into(), "test message".into()]
                )
                .is_ok()
        );
        for command in ["install", "publish", "clean", "not-a-command"] {
            assert!(executor.validate("cargo_any", &[command.into()]).is_err());
        }
        for command in [
            "push",
            "pull",
            "fetch",
            "reset",
            "clean",
            "config",
            "not-a-command",
        ] {
            assert!(executor.validate("git_any", &[command.into()]).is_err());
        }
        assert!(
            executor
                .validate("git_any", &["-C".into(), "..".into(), "status".into()])
                .is_err()
        );
        // The opt-in example file contains only writable presets.
        assert!(executor.validate_verify("cargo_any").is_err());
        assert!(executor.validate_verify("git_any").is_err());
        assert!(executor.validate("cargo_any", &[]).is_ok());
        assert!(executor.validate("git_any", &[]).is_ok());
    }

    #[test]
    fn git_readonly_defaults_preserve_explicit_commands() {
        let (_temp, root, path) = config(include_str!("../allowlist.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert!(executor.validate_verify("git_readonly").is_ok());
        assert_eq!(
            executor.prepare("git_readonly", &[]).unwrap().1,
            ["status", "--short"]
        );
        for (args, expected) in [
            (vec!["status", "--short"], vec!["status", "--short"]),
            (
                vec!["diff", "--stat"],
                vec!["diff", "--no-ext-diff", "--no-textconv", "--stat"],
            ),
            (
                vec!["log", "--oneline"],
                vec!["log", "--no-ext-diff", "--no-textconv", "--oneline"],
            ),
            (vec!["branch", "--list"], vec!["branch", "--list"]),
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert_eq!(executor.prepare("git_readonly", &args).unwrap().1, expected);
        }
        assert!(
            executor
                .validate("git_readonly", &["status".into(), "& whoami".into()])
                .is_err()
        );
    }

    #[test]
    fn default_arguments_are_validated_at_startup() {
        for defaults in [
            "['reset', '--hard']",
            "['branch', '-D', 'main']",
            "['status', '& whoami']",
            "['status', '--output=file']",
        ] {
            let source = format!(
                "[presets.git_readonly]\nprogram='git'\nread_only=true\nallowed_subcommands=['status','diff','branch']\ndefault_args={defaults}\n"
            );
            let (_temp, root, path) = config(&source);
            assert!(AllowlistExecutor::load(&root, path).is_err(), "{source}");
        }
        let (_temp, root, path) = config(
            "[presets.git]\nprogram='git'\nread_only=true\nallowed_subcommands=['status']\ndefault_args=['status','--short']\nallowed_arg_pattern='status'\n",
        );
        assert!(AllowlistExecutor::load(&root, path).is_err());
    }

    #[test]
    fn defaults_extend_fixed_arguments_but_do_not_authorize_extra_arguments() {
        let (_temp, root, path) = config(
            "[presets.check]\nprogram='cargo'\nfixed_args=['check']\ndefault_args=['--message-format=short']\nread_only=true\nallow_extra_args=false\n",
        );
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert_eq!(
            executor.prepare("check", &[]).unwrap().1,
            ["check", "--message-format=short"]
        );
        assert!(executor.validate("check", &["--help".into()]).is_err());
        assert!(executor.validate_verify("check").is_ok());
    }

    #[test]
    fn subcommand_presets_without_defaults_still_require_arguments() {
        let (_temp, root, path) = config(
            "[presets.git]\nprogram='git'\nread_only=true\nallowed_subcommands=['status']\n",
        );
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert!(executor.validate_verify("git").is_err());
        assert!(executor.validate("git", &["status".into()]).is_ok());
    }

    #[test]
    fn config_cannot_raise_the_60_second_hard_limit() {
        let (_temp, root, path) = config(
            "max_timeout_ms=120000\n[presets.version]\nprogram='rustc'\nfixed_args=['--version']\n",
        );
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert_eq!(executor.max_timeout_ms, 60_000);
    }

    #[test]
    fn retains_exact_head_and_tail_with_bounded_memory() {
        let mut capture = OutputCapture::default();
        capture.push(&vec![b'A'; HEAD_BYTES]);
        capture.push(&vec![b'B'; 30_000]);
        capture.push(&vec![b'Z'; TAIL_BYTES]);
        assert_eq!(capture.head.len() + capture.tail.len(), 16384);
        let output = capture.render();
        assert!(output.starts_with(&"A".repeat(HEAD_BYTES)));
        assert!(output.contains("output truncated"));
        assert!(output.ends_with(&"Z".repeat(TAIL_BYTES)));
    }

    #[test]
    fn bundled_allowlist_examples_load_cleanly() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        fs::create_dir(&root).unwrap();

        let cases: &[(&str, &[&str], &[&str])] = &[
            (
                "allowlist.toml",
                &["cargo_check", "git_readonly"],
                &["cargo_test"],
            ),
            (
                "examples/allowlist.writable.toml",
                &[],
                &["cargo_any", "git_any"],
            ),
            (
                "examples/allowlist.python.toml",
                &["ruff_check", "mypy_check", "git_readonly"],
                &["pytest_run"],
            ),
            (
                "examples/allowlist.node.toml",
                &["tsc_check", "eslint_check", "git_readonly"],
                &["vitest_run", "npm_test"],
            ),
            (
                "examples/allowlist.go.toml",
                &["go_vet", "git_readonly"],
                &["go_test"],
            ),
        ];

        for (rel_path, readonly_presets, writable_presets) in cases {
            let allowlist_path = manifest_dir.join(rel_path);
            let executor = AllowlistExecutor::load(&root, &allowlist_path)
                .unwrap_or_else(|err| panic!("failed to load {rel_path}: {err}"));
            for preset in *readonly_presets {
                assert!(
                    executor.validate_verify(preset).is_ok(),
                    "{rel_path}: expected {preset} to be valid verify target"
                );
            }
            for preset in *writable_presets {
                assert!(
                    executor.validate_verify(preset).is_err(),
                    "{rel_path}: expected {preset} to be rejected as verify target"
                );
                assert!(
                    executor.validate(preset, &[]).is_ok(),
                    "{rel_path}: expected {preset} default invocation to validate"
                );
            }
        }
    }

    #[tokio::test]
    async fn execute_strips_verbatim_workdir_and_runs_via_process_supervisor() {
        let (_temp, root, path) = config(
            "[presets.rustc_ver]\nprogram='rustc'\nfixed_args=['--version']\nread_only=true\n",
        );
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        let verbatim_root = if cfg!(windows) {
            let stripped = strip_verbatim_prefix(&root);
            PathBuf::from(format!(r"\\?\{}", stripped.display()))
        } else {
            root.clone()
        };
        let res = executor
            .execute_with_override(
                "rustc_ver",
                &[],
                Some(&verbatim_root),
                5_000,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(res.passed(), "expected pass: {}", res.render());
        assert_eq!(res.exit_code, Some(0));
        assert!(res.output.contains("rustc"), "output: {}", res.output);
    }

    #[test]
    fn android_module_allowlist_loads_rich_readonly_catalog_and_blocks_mutations() {
        let (_temp, root, path) = config(include_str!("../android-module/allowlist.toml"));
        let executor = AllowlistExecutor::load_with_unrestricted(&root, path, false).unwrap();
        assert!(!executor.allow_shell_exec());
        assert!(executor.allow_unrestricted_fs());
        assert!(executor.auto_approve_hints());
        assert!(executor.all_presets_readonly());

        let expected_presets = [
            "id",
            "uname",
            "getenforce",
            "uptime",
            "date",
            "hostname",
            "getprop",
            "dmesg",
            "lsmod",
            "sysctl",
            "free",
            "blkid",
            "mount",
            "df",
            "du",
            "ps",
            "top",
            "top_threads",
            "pgrep",
            "pidof",
            "lsof",
            "ls",
            "stat",
            "readlink",
            "cat",
            "head",
            "tail",
            "grep",
            "find",
            "sha256sum",
            "wc",
            "which",
            "dumpsys",
            "logcat",
            "logcat_tail",
            "pm_list",
            "pm_path",
            "pm_dump",
            "settings_list",
            "settings_get",
            "service_list",
            "am_get_user",
            "am_get_config",
            "wm_size",
            "wm_density",
            "ip_addr",
            "ip_route",
            "ip_link",
            "ip_neigh",
            "ip_rule",
            "ss",
            "netstat",
            "ping",
            "iptables_list",
            "ip6tables_list",
        ];
        assert_eq!(executor.preset_summaries().len(), expected_presets.len());
        for preset in expected_presets {
            assert!(
                executor.is_readonly_preset(preset),
                "missing or non-readonly preset: {preset}"
            );
        }

        // Positive validation checks
        let valid_cases: &[(&str, &[&str])] = &[
            ("id", &[]),
            ("getprop", &["ro.build.version.release"]),
            ("sysctl", &["vm.swappiness"]),
            ("ps", &["-efZ"]),
            ("ls", &["-laZ", "/data/adb/modules"]),
            (
                "tail",
                &["-n", "50", "/data/adb/gemlatch/logs/gemlatch.log"],
            ),
            (
                "grep",
                &["-in", "error", "/data/adb/gemlatch/logs/supervisor.log"],
            ),
            ("find", &["/data/adb", "-maxdepth", "2", "-name", "*.sh"]),
            ("dumpsys", &["deviceidle"]),
            (
                "logcat",
                &["-b", "events", "-t", "100", "ActivityManager:I", "*:S"],
            ),
            ("pm_list", &["packages", "-3"]),
            ("settings_get", &["global", "device_name"]),
            ("ip_route", &["table", "all"]),
            ("ping", &["1.1.1.1"]),
            ("iptables_list", &["-S"]),
        ];
        for (preset, args) in valid_cases {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            assert!(
                executor.validate(preset, &owned).is_ok(),
                "{preset} rejected valid args {args:?}"
            );
        }

        // Security / mutation / hang rejection checks
        let invalid_cases: &[(&str, &[&str])] = &[
            ("dmesg", &["-c"]),
            ("date", &["01010101"]),
            ("hostname", &["evil"]),
            ("mount", &["-o", "remount,rw", "/system"]),
            ("sysctl", &["-w", "vm.swappiness=10"]),
            ("sysctl", &["vm.swappiness=10"]),
            ("tail", &["-f", "/data/adb/gemlatch/logs/gemlatch.log"]),
            ("tail", &["-F", "/data/adb/gemlatch/logs/gemlatch.log"]),
            (
                "tail",
                &["--follow", "/data/adb/gemlatch/logs/gemlatch.log"],
            ),
            ("logcat", &["-c"]),
            ("logcat", &["-f", "/data/local/tmp/out.log"]),
            ("logcat", &["-G", "4M"]),
            ("dumpsys", &["deviceidle", "step"]),
            ("dumpsys", &["gfxinfo", "com.example", "reset"]),
            ("dumpsys", &["batterystats", "--reset"]),
            ("find", &["/data", "-exec", "/system/bin/sh"]),
            ("find", &["/data", "-delete"]),
            ("find", &["/data", "-fprint", "/data/local/tmp/pwn"]),
            ("grep", &["-r", "secret", "/data/adb/gemlatch"]),
            ("grep", &["-f", "/data/adb/gemlatch/password.txt", "foo"]),
            ("ping", &["-f", "1.1.1.1"]),
            ("ping", &["-c", "999", "1.1.1.1"]),
            ("iptables_list", &["-F"]),
            ("iptables_list", &["-A", "INPUT"]),
            ("ip6tables_list", &["-D", "INPUT"]),
            ("settings_list", &["put"]),
        ];
        for (preset, args) in invalid_cases {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            assert!(
                executor.validate(preset, &owned).is_err(),
                "{preset} unexpectedly accepted dangerous args {args:?}"
            );
        }
    }

    #[test]
    fn protected_paths_are_rejected_by_scoped_exec() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        let allowlist = temp.path().join("allowlist.toml");
        let pw_file = temp.path().join("password.txt");
        fs::write(&allowlist, include_str!("../android-module/allowlist.toml")).unwrap();
        fs::write(&pw_file, "super-secret-password\n").unwrap();

        let executor = AllowlistExecutor::load_with_unrestricted(&root, &allowlist, true)
            .unwrap()
            .with_protected_paths([allowlist.clone(), pw_file.clone()]);

        for target in [
            pw_file.to_string_lossy().replace('\\', "/"),
            allowlist.to_string_lossy().replace('\\', "/"),
            "../password.txt".to_owned(),
        ] {
            let err = executor
                .validate("cat", std::slice::from_ref(&target))
                .unwrap_err();
            assert!(
                matches!(err, ExecError::Sandbox(SandboxError::ProtectedPath(_))),
                "expected ProtectedPath error for {target}, got {err:?}"
            );
        }
    }
}
