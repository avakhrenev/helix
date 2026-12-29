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

mod diff;

pub use diff::{DiffHandle, Hunk};

mod status;

pub use status::FileChange;

/// Contains all active diff providers. Diff providers are compiled in via features. Currently
/// only `git` is supported.
#[derive(Clone)]
pub struct DiffProviderRegistry {
    providers: Vec<DiffProvider>,
    diff_base: Arc<ArcSwap<Option<Box<str>>>>,
}

impl DiffProviderRegistry {
    /// Get the currently configured custom diff base revision, if any.
    /// `None` means the VCS default (`HEAD`).
    pub fn diff_base(&self) -> Option<Box<str>> {
        self.diff_base.load().as_ref().clone()
    }

    /// Set or clear the custom diff base revision.
    /// Passing `None` resets to the VCS default (`HEAD`).
    pub fn set_diff_base(&self, rev: Option<String>) {
        let rev = rev
            .map(|r| r.trim().to_owned())
            .filter(|r| !r.is_empty())
            .map(String::into_boxed_str);
        self.diff_base.store(Arc::new(rev));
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

    /// Get the given file from the VCS. This provides the unedited document as a "base"
    /// for a diff to be created.
    pub fn get_diff_base(&self, file: &Path, trust_full: bool) -> Option<Vec<u8>> {
        let base_rev = self.diff_base();
        self.providers.iter().find_map(|provider| {
            match provider.get_diff_base(file, base_rev.as_deref(), trust_full) {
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
        let base_rev = self.diff_base();
        tokio::task::spawn_blocking(move || {
            if self
                .providers
                .iter()
                .find_map(|provider| {
                    provider
                        .for_each_changed_file(&cwd, base_rev.as_deref(), trust_full, &f)
                        .ok()
                })
                .is_none()
            {
                f(Err(anyhow!("no diff provider returns success")));
            }
        });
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
            diff_base: Arc::new(ArcSwap::from_pointee(None)),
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

    fn get_diff_base(&self, file: &Path, base_rev: Option<&str>, trust_full: bool) -> Result<Vec<u8>> {
        match self {
            #[cfg(feature = "git")]
            Self::Git => git::get_diff_base_at(file, base_rev, trust_full),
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
        base_rev: Option<&str>,
        trust_full: bool,
        f: impl Fn(Result<FileChange>) -> bool,
    ) -> Result<()> {
        match self {
            #[cfg(feature = "git")]
            Self::Git => git::for_each_changed_file_at(cwd, base_rev, trust_full, f),
            Self::None => bail!("No diff support compiled in"),
        }
    }
}
