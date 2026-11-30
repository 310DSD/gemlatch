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
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Resolves paths while keeping filesystem access inside a canonical root.
#[derive(Clone, Debug)]
pub struct SandboxPath {
    root: PathBuf,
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
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve an existing path and reject traversal or symlink escapes.
    pub fn resolve_existing(&self, path: impl AsRef<Path>) -> Result<PathBuf, SandboxError> {
        let candidate = self.candidate(path.as_ref())?;
        let canonical_root = fs::canonicalize(&self.root)?;
        let canonical_candidate = fs::canonicalize(&candidate)?;
        self.ensure_inside(&canonical_root, &canonical_candidate)?;
        Ok(canonical_candidate)
    }

    /// Resolve a path that may not exist yet, validating its nearest existing
    /// ancestor after canonicalization so symlinks cannot redirect writes out.
    pub fn resolve_for_write(&self, path: impl AsRef<Path>) -> Result<PathBuf, SandboxError> {
        let candidate = self.candidate(path.as_ref())?;
        let canonical_root = fs::canonicalize(&self.root)?;

        // Existing targets (including symlinks) must resolve within the root.
        if fs::symlink_metadata(&candidate).is_ok() {
            let canonical_candidate = fs::canonicalize(&candidate)?;
            self.ensure_inside(&canonical_root, &canonical_candidate)?;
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
}
