use std::fs;
use std::path::{Component, Path, PathBuf};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("sandbox root must be a non-empty existing directory")]
    InvalidRoot,
    #[error("path must not contain a parent traversal segment: {0}")]
    ParentTraversal(PathBuf),
    #[error("path is empty")]
    EmptyPath,
    #[error("path escapes the sandbox root: {0}")]
    OutsideRoot(PathBuf),
    #[error("could not find an existing parent for path: {0}")]
    MissingParent(PathBuf),
    #[error("path is a protected gateway control file: {0}")]
    ProtectedPath(PathBuf),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Resolves paths while keeping filesystem access inside a canonical root
/// unless explicit unrestricted mode is enabled.
#[derive(Clone, Debug)]
pub struct SandboxPath {
    root: PathBuf,
    unrestricted: bool,
    protected_paths: Vec<PathBuf>,
}

impl SandboxPath {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, SandboxError> {
        let root = root.as_ref();
        if root.as_os_str().is_empty() {
            return Err(SandboxError::InvalidRoot);
        }

        let canonical_root = fs::canonicalize(root)?;
        if !canonical_root.is_dir() {
            return Err(SandboxError::InvalidRoot);
        }

        Ok(Self {
            root: canonical_root,
            unrestricted: false,
            protected_paths: Vec::new(),
        })
    }

    pub fn with_unrestricted(mut self, enabled: bool) -> Self {
        self.unrestricted = enabled;
        self
    }

    pub fn with_protected_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.protected_paths = paths
            .into_iter()
            .map(|path| normalize_for_protection(&path))
            .collect();
        self
    }

    pub fn is_unrestricted(&self) -> bool {
        self.unrestricted
    }

    pub fn has_protected_paths(&self) -> bool {
        !self.protected_paths.is_empty()
    }

    pub fn is_protected(&self, resolved: &Path) -> bool {
        if self.protected_paths.is_empty() {
            return false;
        }
        let target = comparable_path(resolved);
        self.protected_paths
            .iter()
            .any(|protected| comparable_path(protected) == target)
    }

    pub fn display_path(&self, resolved: &Path) -> String {
        let stripped_resolved = strip_verbatim_prefix(resolved);
        let stripped_root = strip_verbatim_prefix(&self.root);
        if let Ok(rel) = resolved.strip_prefix(&self.root) {
            if rel.as_os_str().is_empty() {
                ".".into()
            } else {
                rel.to_string_lossy().replace('\\', "/")
            }
        } else if let Ok(rel) = stripped_resolved.strip_prefix(&stripped_root) {
            if rel.as_os_str().is_empty() {
                ".".into()
            } else {
                rel.to_string_lossy().replace('\\', "/")
            }
        } else {
            stripped_resolved.display().to_string()
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve an existing path and reject traversal or symlink escapes in sandbox mode.
    pub fn resolve_existing(&self, path: impl AsRef<Path>) -> Result<PathBuf, SandboxError> {
        let path = path.as_ref();
        if self.unrestricted {
            let candidate = self.candidate_unrestricted(path)?;
            let canonical_candidate = fs::canonicalize(&candidate)?;
            self.ensure_not_protected(&canonical_candidate)?;
            return Ok(canonical_candidate);
        }

        let candidate = self.candidate(path)?;
        let canonical_root = fs::canonicalize(&self.root)?;
        let canonical_candidate = fs::canonicalize(&candidate)?;
        self.ensure_inside(&canonical_root, &canonical_candidate)?;
        self.ensure_not_protected(&canonical_candidate)?;
        Ok(canonical_candidate)
    }

    /// Resolve a path that may not exist yet, validating its nearest existing
    /// ancestor after canonicalization so symlinks cannot redirect writes out.
    pub fn resolve_for_write(&self, path: impl AsRef<Path>) -> Result<PathBuf, SandboxError> {
        let path = path.as_ref();
        if self.unrestricted {
            let combined = self.candidate_unrestricted(path)?;
            let normalized = lexical_normalize(&combined)?;
            if fs::symlink_metadata(&normalized).is_ok() {
                let canonical_candidate = fs::canonicalize(&normalized)?;
                self.ensure_not_protected(&canonical_candidate)?;
                return Ok(canonical_candidate);
            }
            let resolved = resolve_nearest_existing(&normalized)?;
            self.ensure_not_protected(&resolved)?;
            return Ok(resolved);
        }

        let candidate = self.candidate(path)?;
        let canonical_root = fs::canonicalize(&self.root)?;

        // Existing targets (including symlinks) must resolve within the root.
        if fs::symlink_metadata(&candidate).is_ok() {
            let canonical_candidate = fs::canonicalize(&candidate)?;
            self.ensure_inside(&canonical_root, &canonical_candidate)?;
            self.ensure_not_protected(&canonical_candidate)?;
            return Ok(canonical_candidate);
        }

        let mut ancestor = candidate.as_path();
        let mut missing_segments = Vec::new();
        loop {
            match fs::symlink_metadata(ancestor) {
                Ok(_) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let name = ancestor
                        .file_name()
                        .ok_or_else(|| SandboxError::MissingParent(candidate.clone()))?;
                    missing_segments.push(name.to_os_string());
                    ancestor = ancestor
                        .parent()
                        .ok_or_else(|| SandboxError::MissingParent(candidate.clone()))?;
                }
                Err(error) => return Err(error.into()),
            }
        }

        // Canonicalizing the nearest existing entry detects both ordinary and
        // dangling symlink escapes before missing path components are appended.
        let canonical_ancestor = fs::canonicalize(ancestor)?;
        self.ensure_inside(&canonical_root, &canonical_ancestor)?;
        let mut resolved = canonical_ancestor;
        for segment in missing_segments.iter().rev() {
            resolved.push(segment);
        }
        self.ensure_not_protected(&resolved)?;
        Ok(resolved)
    }

    fn candidate(&self, path: &Path) -> Result<PathBuf, SandboxError> {
        if path.as_os_str().is_empty() {
            return Err(SandboxError::EmptyPath);
        }
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(SandboxError::ParentTraversal(path.to_path_buf()));
        }

        Ok(if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        })
    }

    fn candidate_unrestricted(&self, path: &Path) -> Result<PathBuf, SandboxError> {
        if path.as_os_str().is_empty() {
            return Err(SandboxError::EmptyPath);
        }
        Ok(if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        })
    }

    fn ensure_inside(&self, canonical_root: &Path, candidate: &Path) -> Result<(), SandboxError> {
        // Canonicalize both sides at the point of comparison, including on
        // Windows where canonicalize may return a `\\?\` verbatim prefix.
        let canonical_root = fs::canonicalize(canonical_root)?;
        let canonical_candidate = fs::canonicalize(candidate)?;
        if canonical_candidate.starts_with(&canonical_root) {
            Ok(())
        } else {
            Err(SandboxError::OutsideRoot(candidate.to_path_buf()))
        }
    }

    fn ensure_not_protected(&self, resolved: &Path) -> Result<(), SandboxError> {
        if self.is_protected(resolved) {
            return Err(SandboxError::ProtectedPath(strip_verbatim_prefix(resolved)));
        }
        Ok(())
    }
}

fn lexical_normalize(path: &Path) -> Result<PathBuf, SandboxError> {
    let mut out = PathBuf::new();
    let mut normal_depth = 0usize;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                out.push(prefix.as_os_str());
                normal_depth = 0;
            }
            Component::RootDir => {
                out.push(component.as_os_str());
                normal_depth = 0;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    out.pop();
                    normal_depth -= 1;
                } else if !out.has_root() {
                    return Err(SandboxError::ParentTraversal(path.to_path_buf()));
                }
            }
            Component::Normal(part) => {
                out.push(part);
                normal_depth += 1;
            }
        }
    }
    Ok(out)
}

fn resolve_nearest_existing(candidate: &Path) -> Result<PathBuf, SandboxError> {
    let mut ancestor = candidate;
    let mut missing_segments = Vec::new();
    loop {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = ancestor
                    .file_name()
                    .ok_or_else(|| SandboxError::MissingParent(candidate.to_path_buf()))?;
                missing_segments.push(name.to_os_string());
                ancestor = ancestor
                    .parent()
                    .ok_or_else(|| SandboxError::MissingParent(candidate.to_path_buf()))?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let mut resolved = fs::canonicalize(ancestor)?;
    for segment in missing_segments.iter().rev() {
        resolved.push(segment);
    }
    Ok(resolved)
}

fn normalize_for_protection(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return strip_verbatim_prefix(canonical);
    }
    let normalized = lexical_normalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Ok(resolved) = resolve_nearest_existing(&normalized) {
        return strip_verbatim_prefix(resolved);
    }
    strip_verbatim_prefix(normalized)
}

fn comparable_path(path: &Path) -> String {
    let stripped = strip_verbatim_prefix(path);
    let mut text = stripped.to_string_lossy().replace('\\', "/");
    while text.len() > 1 && text.ends_with('/') {
        if text.len() == 3 && text.as_bytes().get(1) == Some(&b':') {
            break;
        }
        text.pop();
    }
    #[cfg(windows)]
    {
        text.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        text
    }
}

/// Remove a Windows verbatim path prefix for readable logs and diffs.
pub fn strip_verbatim_prefix(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    let display = path.to_string_lossy();
    if let Some(stripped) = display.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = display.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{SandboxError, SandboxPath};

    #[test]
    fn resolves_relative_and_chinese_paths() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join("资料")).unwrap();
        fs::write(temp.path().join("资料/说明.txt"), "ok").unwrap();

        let sandbox = SandboxPath::new(temp.path()).unwrap();
        let relative = sandbox.resolve_existing("资料/说明.txt").unwrap();
        assert!(relative.ends_with("资料/说明.txt"));
        let writable = sandbox.resolve_for_write("资料/新文件.txt").unwrap();
        assert!(writable.ends_with("资料/新文件.txt"));
    }

    #[test]
    fn rejects_parent_traversal() {
        let temp = tempdir().unwrap();
        let sandbox = SandboxPath::new(temp.path()).unwrap();

        assert!(matches!(
            sandbox.resolve_for_write("../outside.txt"),
            Err(SandboxError::ParentTraversal(_))
        ));
        assert!(matches!(
            sandbox.resolve_existing("../outside.txt"),
            Err(SandboxError::ParentTraversal(_))
        ));
    }

    #[test]
    fn unrestricted_allows_cross_dir_and_blocks_protected_paths() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        let sibling = temp.path().join("sibling");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        let secret = temp.path().join("secret.key");
        let allowlist = temp.path().join("allowlist.toml");
        fs::write(&secret, "top-secret-key").unwrap();
        fs::write(&allowlist, "allow_shell_exec = false\n").unwrap();
        let sibling_file = sibling.join("note.txt");
        fs::write(&sibling_file, "hello").unwrap();

        let sandbox = SandboxPath::new(&root)
            .unwrap()
            .with_unrestricted(true)
            .with_protected_paths(vec![allowlist.clone(), secret.clone()]);

        let via_rel = sandbox.resolve_existing("../sibling/note.txt").unwrap();
        assert_eq!(
            super::strip_verbatim_prefix(&via_rel),
            super::strip_verbatim_prefix(fs::canonicalize(&sibling_file).unwrap())
        );
        assert!(sandbox.display_path(&via_rel).contains("note.txt"));

        let new_file = sandbox
            .resolve_for_write("../sibling/nested/created.txt")
            .unwrap();
        assert!(new_file.ends_with("created.txt"));

        assert!(matches!(
            sandbox.resolve_existing("../secret.key"),
            Err(SandboxError::ProtectedPath(_))
        ));
        assert!(matches!(
            sandbox.resolve_for_write(&allowlist),
            Err(SandboxError::ProtectedPath(_))
        ));

        let restricted = SandboxPath::new(&root)
            .unwrap()
            .with_protected_paths(vec![root.join("secret.key")]);
        fs::write(root.join("secret.key"), "bad").unwrap();
        assert!(matches!(
            restricted.resolve_existing("secret.key"),
            Err(SandboxError::ProtectedPath(_))
        ));
    }
}
