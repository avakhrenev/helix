//! `helix_vcs` provides types for working with diffs from a Version Control System (VCS).
//! Currently `git` is the only supported provider for diffs, but this architecture allows
//! for other providers to be added in the future.

use anyhow::{anyhow, bail, Result};
use arc_swap::ArcSwap;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(feature = "git")]
mod git;

pub mod blame;
mod diff;

pub use blame::{
    BlameCommit, BlameInfo, BlameLine, BlameLineMap, CommitDetails, CommitFileStat,
    CommitFileStatus,
};
pub use diff::{DiffHandle, Hunk};

mod status;

pub use status::FileChange;

/// Active comparison target for VCS diffs and the changed-file picker (`Space g`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DiffBase {
    /// Worktree (staged + unstaged + untracked) compared against `HEAD`.
    #[default]
    Head,
    /// Staged changes only (`HEAD` -> git index); buffer diffs compare against `HEAD`.
    Staged,
    /// Unstaged changes only (git index -> worktree); buffer diffs compare against the git index.
    Unstaged,
    /// Worktree compared against a custom revision spec (e.g. `main`, `HEAD~3`, `main...HEAD`).
    Rev(Box<str>),
}

impl DiffBase {
    /// Short statusline label when a non-default diff base is active.
    pub fn statusline_label(&self) -> Option<String> {
        match self {
            Self::Head => None,
            Self::Staged => Some("staged".to_owned()),
            Self::Unstaged => Some("unstaged".to_owned()),
            Self::Rev(rev) => Some(format!("vs {rev}")),
        }
    }
}

/// Contains all active diff providers. Diff providers are compiled in via features. Currently
/// only `git` is supported.
#[derive(Clone)]
pub struct DiffProviderRegistry {
    providers: Vec<DiffProvider>,
    diff_base: Arc<ArcSwap<DiffBase>>,
}

impl DiffProviderRegistry {
    /// Get the currently configured diff base mode/revision.
    pub fn diff_base(&self) -> DiffBase {
        self.diff_base.load().as_ref().clone()
    }

    /// Set the active diff base mode/revision.
    pub fn set_diff_base(&self, base: DiffBase) {
        let base = match base {
            DiffBase::Rev(r) => {
                let trimmed = r.trim();
                if trimmed.is_empty() {
                    DiffBase::Head
                } else {
                    DiffBase::Rev(trimmed.to_owned().into_boxed_str())
                }
            }
            other => other,
        };
        self.diff_base.store(Arc::new(base));
    }

    /// Validate and resolve a diff base revision in `cwd`, returning a short commit identifier.
    pub fn resolve_diff_base(&self, cwd: &Path, rev: &str, trust_full: bool) -> Result<String> {
        let mut last_err = None;
        for provider in &self.providers {
            match provider.resolve_diff_base(cwd, rev, trust_full) {
                Ok(resolved) => return Ok(resolved),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("no diff provider available")))
    }

    /// Lists VCS reference names (branches, remote branches, tags) for tab completion.
    pub fn list_refs(&self, cwd: &Path, trust_full: bool) -> Vec<String> {
        for provider in &self.providers {
            if let Ok(refs) = provider.list_refs(cwd, trust_full) {
                return refs;
            }
        }
        Vec::new()
    }

    /// Get the given file from the VCS. This provides the unedited document as a "base"
    /// for a diff to be created.
    pub fn get_diff_base(&self, file: &Path, trust_full: bool) -> Option<Vec<u8>> {
        let base = self.diff_base();
        self.providers.iter().find_map(|provider| {
            match provider.get_diff_base(file, &base, trust_full) {
                Ok(res) => Some(res),
                Err(err) => {
                    log::debug!("{err:#?}");
                    log::debug!("failed to open diff base for {}", file.display());
                    None
                }
            }
        })
    }

    /// Get the current name of the current [HEAD](https://stackoverflow.com/questions/2304087/what-is-head-in-git).
    pub fn get_current_head_name(
        &self,
        file: &Path,
        trust_full: bool,
    ) -> Option<Arc<ArcSwap<Box<str>>>> {
        self.providers.iter().find_map(|provider| {
            match provider.get_current_head_name(file, trust_full) {
                Ok(res) => Some(res),
                Err(err) => {
                    log::debug!("{err:#?}");
                    log::debug!("failed to obtain current head name for {}", file.display());
                    None
                }
            }
        })
    }

    /// Fire-and-forget changed file iteration. Runs everything in a background task. Keeps
    /// iteration until `on_change` returns `false`.
    pub fn for_each_changed_file(
        self,
        cwd: PathBuf,
        trust_full: bool,
        f: impl Fn(Result<FileChange>) -> bool + Send + 'static,
    ) {
        let base = self.diff_base();
        tokio::task::spawn_blocking(move || {
            if self
                .providers
                .iter()
                .find_map(|provider| {
                    provider
                        .for_each_changed_file(&cwd, &base, trust_full, &f)
                        .ok()
                })
                .is_none()
            {
                f(Err(anyhow!("no diff provider returns success")));
            }
        });
    }

    /// Computes per-line blame for `file` at `rev` (default: `HEAD`).
    pub fn blame_file(
        &self,
        file: &Path,
        rev: Option<&str>,
        repo_path: Option<&str>,
        child_rev: Option<&str>,
        trust_full: bool,
    ) -> Result<BlameInfo> {
        let mut last_err = None;
        for provider in &self.providers {
            match provider.blame_file(file, rev, repo_path, child_rev, trust_full) {
                Ok(info) => return Ok(info),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("no VCS provider available")))
    }

    /// Fetches full commit details, changed-file stats, and the diff for `target_repo_path`.
    pub fn get_commit_details(
        &self,
        file: &Path,
        commit_rev: &str,
        target_repo_path: Option<&str>,
        focus_line: Option<u32>,
        trust_full: bool,
    ) -> Result<CommitDetails> {
        let mut last_err = None;
        for provider in &self.providers {
            match provider.get_commit_details(
                file,
                commit_rev,
                target_repo_path,
                focus_line,
                trust_full,
            ) {
                Ok(details) => return Ok(details),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("no VCS provider available")))
    }
}

impl Default for DiffProviderRegistry {
    fn default() -> Self {
        // currently only git is supported
        // TODO make this configurable when more providers are added
        let providers = vec![
            #[cfg(feature = "git")]
            DiffProvider::Git,
            DiffProvider::None,
        ];
        DiffProviderRegistry {
            providers,
            diff_base: Arc::new(ArcSwap::from_pointee(DiffBase::Head)),
        }
    }
}

/// A union type that includes all types that implement [DiffProvider]. We need this type to allow
/// cloning [DiffProviderRegistry] as `Clone` cannot be used in trait objects.
///
/// `Copy` is simply to ensure the `clone()` call is the simplest it can be.
#[derive(Copy, Clone)]
enum DiffProvider {
    #[cfg(feature = "git")]
    Git,
    None,
}

#[cfg_attr(not(feature = "git"), allow(unused_variables))]
impl DiffProvider {
    fn resolve_diff_base(&self, cwd: &Path, rev: &str, trust_full: bool) -> Result<String> {
        match self {
            #[cfg(feature = "git")]
            Self::Git => git::resolve_diff_base(cwd, rev, trust_full),
            Self::None => bail!("No diff support compiled in"),
        }
    }

    fn list_refs(&self, cwd: &Path, trust_full: bool) -> Result<Vec<String>> {
        match self {
            #[cfg(feature = "git")]
            Self::Git => git::list_refs(cwd, trust_full),
            Self::None => bail!("No diff support compiled in"),
        }
    }

    fn get_diff_base(&self, file: &Path, base: &DiffBase, trust_full: bool) -> Result<Vec<u8>> {
        match self {
            #[cfg(feature = "git")]
            Self::Git => git::get_diff_base_for(file, base, trust_full),
            Self::None => bail!("No diff support compiled in"),
        }
    }

    fn get_current_head_name(
        &self,
        file: &Path,
        trust_full: bool,
    ) -> Result<Arc<ArcSwap<Box<str>>>> {
        match self {
            #[cfg(feature = "git")]
            Self::Git => git::get_current_head_name(file, trust_full),
            Self::None => bail!("No diff support compiled in"),
        }
    }

    fn for_each_changed_file(
        &self,
        cwd: &Path,
        base: &DiffBase,
        trust_full: bool,
        f: impl Fn(Result<FileChange>) -> bool,
    ) -> Result<()> {
        match self {
            #[cfg(feature = "git")]
            Self::Git => git::for_each_changed_file_for(cwd, base, trust_full, f),
            Self::None => bail!("No diff support compiled in"),
        }
    }

    fn blame_file(
        &self,
        file: &Path,
        rev: Option<&str>,
        repo_path: Option<&str>,
        child_rev: Option<&str>,
        trust_full: bool,
    ) -> Result<BlameInfo> {
        match self {
            #[cfg(feature = "git")]
            Self::Git => git::blame_file_at(file, rev, repo_path, child_rev, trust_full),
            Self::None => bail!("No VCS support compiled in"),
        }
    }

    fn get_commit_details(
        &self,
        file: &Path,
        commit_rev: &str,
        target_repo_path: Option<&str>,
        focus_line: Option<u32>,
        trust_full: bool,
    ) -> Result<CommitDetails> {
        match self {
            #[cfg(feature = "git")]
            Self::Git => {
                git::get_commit_details(file, commit_rev, target_repo_path, focus_line, trust_full)
            }
            Self::None => bail!("No VCS support compiled in"),
        }
    }
}
