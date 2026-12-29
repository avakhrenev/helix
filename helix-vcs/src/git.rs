use anyhow::{bail, Context, Result};
use arc_swap::ArcSwap;
use gix::filter::plumbing::driver::apply::Delay;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gix::bstr::ByteSlice;
use gix::diff::Rewrites;
use gix::dir::entry::Status;
use gix::objs::tree::EntryKind;
use gix::sec::trust::DefaultForLevel;
use gix::status::{
    index_worktree::Item as IndexWorktreeItem,
    plumbing::index_as_worktree::{Change, EntryStatus},
    tree_index, Item as StatusItem, UntrackedFiles,
};
use gix::{Commit, ObjectId, Repository, ThreadSafeRepository};

use crate::FileChange;

#[cfg(test)]
mod test;

#[inline]
fn get_repo_dir(file: &Path) -> Result<&Path> {
    file.parent().context("file has no parent directory")
}

pub fn resolve_diff_base(cwd: &Path, rev: &str, trust_full: bool) -> Result<String> {
    let repo = open_repo(cwd, trust_full)
        .context("failed to open git repo")?
        .to_thread_local();
    let commit = resolve_commit(&repo, Some(rev))?;
    Ok(commit.id.to_hex_with_len(8).to_string())
}

#[cfg(test)]
pub fn get_diff_base(file: &Path, trust_full: bool) -> Result<Vec<u8>> {
    get_diff_base_at(file, None, trust_full)
}

pub fn get_diff_base_at(file: &Path, base_rev: Option<&str>, trust_full: bool) -> Result<Vec<u8>> {
    debug_assert!(!file.exists() || file.is_file());
    debug_assert!(file.is_absolute());
    let file = gix::path::realpath(file).context("resolve symlinks")?;

    // TODO cache repository lookup

    let repo_dir = get_repo_dir(&file)?;
    let repo = open_repo(repo_dir, trust_full)
        .context("failed to open git repo")?
        .to_thread_local();
    let base_commit = resolve_commit(&repo, base_rev)?;
    let file_oid = match find_file_in_commit(&repo, &base_commit, &file)? {
        Some(oid) => oid,
        None => {
            if base_rev.is_some() && file.is_file() {
                // When reviewing against a custom base (e.g. `main` or `main...HEAD`),
                // files newly added since that base have an empty base so all lines show as added.
                return Ok(Vec::new());
            }
            bail!("file is untracked");
        }
    };

    let file_object = repo.find_object(file_oid)?;
    let data = file_object.detach().data;
    // Get the actual data that git would make out of the git object.
    // This will apply the user's git config or attributes like crlf conversions.
    //
    // The whole filter pipeline still runs in untrusted (`Trust::Reduced`) mode so built-in
    // conversions like autocrlf keep working, but gix drops `filter.*.clean` / `filter.*.smudge`
    // drivers defined in untrusted (repository-local) config, so those external programs are not
    // executed unless the workspace was explicitly trusted. This relies on `open_repo` forcing the
    // trust level instead of letting gix re-derive it from `.git` ownership; see the note there.
    if let Some(work_dir) = repo.workdir() {
        let rela_path = file.strip_prefix(work_dir)?;
        let rela_path = gix::path::try_into_bstr(rela_path)?;
        let (mut pipeline, _) = repo.filter_pipeline(None)?;
        let mut worktree_outcome =
            pipeline.convert_to_worktree(&data, rela_path.as_ref(), Delay::Forbid)?;
        let mut buf = Vec::with_capacity(data.len());
        worktree_outcome.read_to_end(&mut buf)?;
        Ok(buf)
    } else {
        Ok(data)
    }
}

pub fn get_current_head_name(file: &Path, trust_full: bool) -> Result<Arc<ArcSwap<Box<str>>>> {
    debug_assert!(!file.exists() || file.is_file());
    debug_assert!(file.is_absolute());
    let file = gix::path::realpath(file).context("resolve symlinks")?;

    let repo_dir = get_repo_dir(&file)?;
    let repo = open_repo(repo_dir, trust_full)
        .context("failed to open git repo")?
        .to_thread_local();
    let head_ref = repo.head_ref()?;
    let head_commit = repo.head_commit()?;

    let name = match head_ref {
        Some(reference) => reference.name().shorten().to_string(),
        None => head_commit.id.to_hex_with_len(8).to_string(),
    };

    Ok(Arc::new(ArcSwap::from_pointee(name.into_boxed_str())))
}

pub fn for_each_changed_file_at(
    cwd: &Path,
    base_rev: Option<&str>,
    trust_full: bool,
    f: impl Fn(Result<FileChange>) -> bool,
) -> Result<()> {
    let repo = open_repo(cwd, trust_full)?.to_thread_local();
    if let Some(rev) = base_rev {
        let base_commit = resolve_commit(&repo, Some(rev))?;
        status_against_base(&repo, &base_commit, f)
    } else {
        status(&repo, f)
    }
}

fn open_repo(path: &Path, trust_full: bool) -> Result<ThreadSafeRepository> {
    // `trust_full` is the workspace-trust decision made by the caller, and it must be the
    // authority on the gix trust level. gix's own discovery (`discover_*`) ignores a
    // caller-supplied trust level: it always re-derives trust from `.git` ownership, so a malicious
    // `.git/config` in a user-owned directory would be opened as `Trust::Full` regardless of our
    // gate. Worse, the GIT_DIR-environment branch of that discovery panics because it never sets a
    // trust level at all. So we split discovery from opening: find the repository path ourselves,
    // then `open_opts(..).with(trust)`, which forces the trust level and skips gix's ownership
    // check. Under `Trust::Reduced`, gix then refuses to honor untrusted repository-local config
    // such as `filter.*` smudge/clean drivers.

    let trust = if trust_full {
        gix::sec::Trust::Full
    } else {
        gix::sec::Trust::Reduced
    };

    // On Windows various configuration options are bundled as part of the git installation. The
    // lookup is expensive; only do it there.
    let config = gix::open::permissions::Config {
        system: true,
        git: true,
        user: true,
        env: true,
        includes: true,
        git_binary: cfg!(windows),
    };

    let permissions = gix::open::Permissions {
        config,
        ..gix::open::Permissions::default_for_level(trust)
    };

    let discover_options = gix::discover::upwards::Options {
        dot_git_only: true,
        ..Default::default()
    };
    let (repo_path, _trust_from_ownership) = gix::discover::upwards_opts(path, discover_options)
        .context("failed to discover git repo")?;
    let (git_dir, _work_dir) = repo_path.into_repository_and_work_tree_directories();

    let options = gix::open::Options::default()
        .permissions(permissions)
        // `git_dir` is the discovered `.git` directory (or a linked-worktree git dir), so open it
        // as-is rather than letting gix append `.git` again.
        .open_path_as_is(true)
        .with(trust);

    Ok(ThreadSafeRepository::open_opts(git_dir, options)?)
}

fn map_index_worktree_item(
    work_dir: &Path,
    item: IndexWorktreeItem,
) -> Result<Option<FileChange>> {
    let change = match item {
        IndexWorktreeItem::Modification {
            rela_path, status, ..
        } => {
            let path = work_dir.join(rela_path.to_path()?);
            match status {
                EntryStatus::Conflict { .. } => FileChange::Conflict { path },
                EntryStatus::Change(Change::Removed) => FileChange::Deleted { path },
                EntryStatus::Change(Change::Modification { .. }) => FileChange::Modified { path },
                // Files marked with `git add --intent-to-add`. Such files
                // still show up as new in `git status`, so it's appropriate
                // to show them the same way as untracked files in the
                // "changed file" picker. One example of this being used
                // is Jujutsu, a Git-compatible VCS. It marks all new files
                // with `--intent-to-add` automatically.
                EntryStatus::IntentToAdd => FileChange::Untracked { path },
                _ => return Ok(None),
            }
        }
        IndexWorktreeItem::DirectoryContents { entry, .. } if entry.status == Status::Untracked => {
            FileChange::Untracked {
                path: work_dir.join(entry.rela_path.to_path()?),
            }
        }
        IndexWorktreeItem::Rewrite {
            source,
            dirwalk_entry,
            ..
        } => FileChange::Renamed {
            from_path: work_dir.join(source.rela_path().to_path()?),
            to_path: work_dir.join(dirwalk_entry.rela_path.to_path()?),
        },
        _ => return Ok(None),
    };
    Ok(Some(change))
}

/// Emulates the result of running `git status` from the command line.
fn status(repo: &Repository, f: impl Fn(Result<FileChange>) -> bool) -> Result<()> {
    let work_dir = repo
        .workdir()
        .ok_or_else(|| anyhow::anyhow!("working tree not found"))?
        .to_path_buf();

    let status_platform = repo
        .status(gix::progress::Discard)?
        // Here we discard the `status.showUntrackedFiles` config, as it makes little sense in
        // our case to not list new (untracked) files. We could have respected this config
        // if the default value weren't `Collapsed` though, as this default value would render
        // the feature unusable to many.
        .untracked_files(UntrackedFiles::Files)
        // Turn on file rename detection, which is off by default.
        .index_worktree_rewrites(Some(Rewrites {
            copies: None,
            percentage: Some(0.5),
            limit: 1000,
            ..Default::default()
        }));

    // No filtering based on path
    let empty_patterns = vec![];

    let status_iter = status_platform.into_index_worktree_iter(empty_patterns)?;

    for item in status_iter {
        let Ok(item) = item.map_err(|err| f(Err(err.into()))) else {
            continue;
        };
        let Some(change) = map_index_worktree_item(&work_dir, item)? else {
            continue;
        };
        if !f(Ok(change)) {
            break;
        }
    }

    Ok(())
}

/// Lists all files changed between `base_commit` and the current working tree
/// (including committed branch changes, staged changes, unstaged edits, and untracked files).
fn status_against_base(
    repo: &Repository,
    base_commit: &Commit,
    f: impl Fn(Result<FileChange>) -> bool,
) -> Result<()> {
    let work_dir = repo
        .workdir()
        .ok_or_else(|| anyhow::anyhow!("working tree not found"))?
        .to_path_buf();
    let base_tree_id = base_commit.tree_id()?.detach();

    let rewrites = Rewrites {
        copies: None,
        percentage: Some(0.5),
        limit: 1000,
        ..Default::default()
    };

    let status_platform = repo
        .status(gix::progress::Discard)?
        .head_tree(base_tree_id)
        .untracked_files(UntrackedFiles::Files)
        .index_worktree_rewrites(Some(rewrites))
        .tree_index_track_renames(tree_index::TrackRenames::Given(rewrites));

    let empty_patterns = vec![];
    let status_iter = status_platform.into_iter(empty_patterns)?;

    let mut tree_changes: HashMap<PathBuf, FileChange> = HashMap::new();
    let mut worktree_changes: HashMap<PathBuf, FileChange> = HashMap::new();

    for item in status_iter {
        let Ok(item) = item.map_err(|err| f(Err(err.into()))) else {
            continue;
        };
        match item {
            StatusItem::IndexWorktree(iw_item) => {
                if let Some(change) = map_index_worktree_item(&work_dir, iw_item)? {
                    worktree_changes.insert(change.path().to_path_buf(), change);
                }
            }
            StatusItem::TreeIndex(ti_change) => {
                let change = match ti_change {
                    gix::diff::index::Change::Addition { location, .. } => FileChange::Added {
                        path: work_dir.join(location.to_path()?),
                    },
                    gix::diff::index::Change::Deletion { location, .. } => FileChange::Deleted {
                        path: work_dir.join(location.to_path()?),
                    },
                    gix::diff::index::Change::Modification { location, .. } => {
                        FileChange::Modified {
                            path: work_dir.join(location.to_path()?),
                        }
                    }
                    gix::diff::index::Change::Rewrite {
                        source_location,
                        location,
                        ..
                    } => FileChange::Renamed {
                        from_path: work_dir.join(source_location.to_path()?),
                        to_path: work_dir.join(location.to_path()?),
                    },
                };
                tree_changes.insert(change.path().to_path_buf(), change);
            }
        }
    }

    for (path, wt_change) in worktree_changes {
        match (tree_changes.get(&path), &wt_change) {
            (_, FileChange::Conflict { .. }) => {
                tree_changes.insert(path, wt_change);
            }
            (Some(FileChange::Added { .. }), FileChange::Deleted { .. }) => {
                tree_changes.remove(&path);
            }
            (Some(FileChange::Added { .. }), FileChange::Modified { .. }) => {}
            (Some(FileChange::Deleted { .. }), FileChange::Untracked { .. }) => {
                tree_changes.insert(path.clone(), FileChange::Modified { path });
            }
            _ => {
                tree_changes.insert(path, wt_change);
            }
        }
    }

    let mut changes: Vec<FileChange> = tree_changes.into_values().collect();
    changes.sort_by(|a, b| a.path().cmp(b.path()));

    for change in changes {
        if !f(Ok(change)) {
            break;
        }
    }

    Ok(())
}

/// Resolves an optional diff base revision specification to a commit.
/// Supports `None`/`"HEAD"`, branch/tag/remote refs, full or abbreviated commit hashes,
/// parent chains (`~N`, `^N`), and merge-base syntax (`A...B` / `A...`).
fn resolve_commit<'repo>(repo: &'repo Repository, base_rev: Option<&str>) -> Result<Commit<'repo>> {
    let Some(spec) = base_rev.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(repo.head_commit()?);
    };

    if let Some((left, right)) = spec.split_once("...") {
        let left_rev = if left.is_empty() { "HEAD" } else { left };
        let right_rev = if right.is_empty() { "HEAD" } else { right };
        let commit_a = resolve_single_commit(repo, left_rev)?;
        let commit_b = resolve_single_commit(repo, right_rev)?;
        return find_merge_base(repo, commit_a, commit_b);
    }

    resolve_single_commit(repo, spec)
}

fn resolve_single_commit<'repo>(repo: &'repo Repository, spec: &str) -> Result<Commit<'repo>> {
    let split_idx = spec.find(['~', '^']).unwrap_or(spec.len());
    let base_name = &spec[..split_idx];
    let modifiers = &spec[split_idx..];

    let mut commit = resolve_base_commit(repo, base_name)?;

    let bytes = modifiers.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let op = bytes[i] as char;
        i += 1;
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let n: usize = if num_start == i {
            1
        } else {
            modifiers[num_start..i]
                .parse()
                .with_context(|| format!("invalid revision modifier in '{spec}'"))?
        };
        match op {
            '~' => {
                for _ in 0..n {
                    let parent_id = commit
                        .parent_ids()
                        .next()
                        .with_context(|| format!("revision '{spec}' has no parent commit"))?
                        .detach();
                    commit = repo.find_commit(parent_id)?;
                }
            }
            '^' => {
                if n == 0 {
                    continue;
                }
                let parent_id = commit
                    .parent_ids()
                    .nth(n - 1)
                    .with_context(|| format!("revision '{spec}' has no parent #{n}"))?
                    .detach();
                commit = repo.find_commit(parent_id)?;
            }
            _ => bail!("unsupported revision modifier '{op}' in '{spec}'"),
        }
    }

    Ok(commit)
}

fn resolve_base_commit<'repo>(repo: &'repo Repository, name: &str) -> Result<Commit<'repo>> {
    if name.is_empty() || name == "HEAD" {
        return Ok(repo.head_commit()?);
    }

    if let Some(mut reference) = repo.try_find_reference(name)? {
        return Ok(reference.peel_to_commit()?);
    }

    if let Ok(oid) = ObjectId::from_hex(name.as_bytes()) {
        return Ok(repo.find_object(oid)?.peel_to_commit()?);
    }

    if name.len() >= 4 && name.len() < 40 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
        if let Ok(prefix) = gix::hash::Prefix::from_hex(name) {
            match repo.objects.lookup_prefix(prefix, None)? {
                Some(Ok(oid)) => return Ok(repo.find_object(oid)?.peel_to_commit()?),
                Some(Err(())) => bail!("ambiguous revision prefix '{name}'"),
                None => {}
            }
        }
    }

    bail!("unknown git revision '{name}'")
}

/// Computes a merge-base (lowest common ancestor by commit time) of two commits.
fn find_merge_base<'repo>(
    repo: &'repo Repository,
    a: Commit<'repo>,
    b: Commit<'repo>,
) -> Result<Commit<'repo>> {
    if a.id == b.id {
        return Ok(a);
    }

    let mut ancestors_a: HashSet<ObjectId> = HashSet::new();
    let mut queue = VecDeque::new();
    ancestors_a.insert(a.id);
    queue.push_back(a.id);
    while let Some(id) = queue.pop_front() {
        let commit = repo.find_commit(id)?;
        for parent in commit.parent_ids() {
            let pid = parent.detach();
            if ancestors_a.insert(pid) {
                queue.push_back(pid);
            }
        }
    }

    let mut visited_b: HashSet<ObjectId> = HashSet::new();
    let mut heap: BinaryHeap<(i64, ObjectId)> = BinaryHeap::new();
    let b_time = b.time().map(|t| t.seconds).unwrap_or(0);
    visited_b.insert(b.id);
    heap.push((b_time, b.id));

    while let Some((_, id)) = heap.pop() {
        if ancestors_a.contains(&id) {
            return Ok(repo.find_commit(id)?);
        }
        let commit = repo.find_commit(id)?;
        for parent in commit.parent_ids() {
            let pid = parent.detach();
            if visited_b.insert(pid) {
                let p_time = repo
                    .find_commit(pid)
                    .ok()
                    .and_then(|c| c.time().ok())
                    .map(|t| t.seconds)
                    .unwrap_or(0);
                heap.push((p_time, pid));
            }
        }
    }

    bail!("commits {} and {} have no common ancestor", a.id, b.id)
}

/// Finds the object that contains the contents of a file at a specific commit.
/// Returns `Ok(None)` if the file does not exist in `commit`.
fn find_file_in_commit(repo: &Repository, commit: &Commit, file: &Path) -> Result<Option<ObjectId>> {
    let repo_dir = repo.workdir().context("repo has no worktree")?;
    let rel_path = file.strip_prefix(repo_dir)?;
    let tree = commit.tree()?;
    let Some(tree_entry) = tree.lookup_entry_by_path(rel_path)? else {
        return Ok(None);
    };
    match tree_entry.mode().kind() {
        // not a file, everything is new, do not show diff
        mode @ (EntryKind::Tree | EntryKind::Commit | EntryKind::Link) => {
            bail!("entry at {} is not a file but a {mode:?}", file.display())
        }
        // found a file
        EntryKind::Blob | EntryKind::BlobExecutable => Ok(Some(tree_entry.object_id())),
    }
}
