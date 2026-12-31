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

use crate::blame::{
    format_unified_diff, BlameCommit, BlameInfo, BlameLine, CommitDetails, CommitFileStat,
    CommitFileStatus,
};
use crate::{DiffBase, FileChange};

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

/// Lists short reference names (local branches, remote branches, and tags) for tab completion.
pub fn list_refs(cwd: &Path, trust_full: bool) -> Result<Vec<String>> {
    let repo = open_repo(cwd, trust_full)
        .context("failed to open git repo")?
        .to_thread_local();
    let platform = repo.references()?;

    let mut seen = HashSet::new();
    let mut out = Vec::new();

    let mut collect = |mut items: Vec<String>| {
        items.sort();
        for name in items {
            if seen.insert(name.clone()) {
                out.push(name);
            }
        }
    };

    if let Ok(iter) = platform.local_branches() {
        let locals = iter
            .filter_map(Result::ok)
            .map(|r| r.name().shorten().to_str_lossy().into_owned())
            .collect();
        collect(locals);
    }

    if let Ok(iter) = platform.remote_branches() {
        let remotes = iter
            .filter_map(Result::ok)
            .map(|r| r.name().shorten().to_str_lossy().into_owned())
            .filter(|name| !name.ends_with("/HEAD"))
            .collect();
        collect(remotes);
    }

    if let Ok(iter) = platform.tags() {
        let tags = iter
            .filter_map(Result::ok)
            .map(|r| r.name().shorten().to_str_lossy().into_owned())
            .collect();
        collect(tags);
    }

    Ok(out)
}

#[cfg(test)]
pub fn get_diff_base(file: &Path, trust_full: bool) -> Result<Vec<u8>> {
    get_diff_base_for(file, &DiffBase::Head, trust_full)
}

#[cfg(test)]
pub fn get_diff_base_at(file: &Path, base_rev: Option<&str>, trust_full: bool) -> Result<Vec<u8>> {
    let base = match base_rev {
        Some(rev) => DiffBase::Rev(rev.into()),
        None => DiffBase::Head,
    };
    get_diff_base_for(file, &base, trust_full)
}

fn read_filtered_blob(repo: &Repository, file_oid: ObjectId, file: &Path) -> Result<Vec<u8>> {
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

fn find_file_in_index(repo: &Repository, file: &Path) -> Result<Option<ObjectId>> {
    let repo_dir = repo.workdir().context("repo has no worktree")?;
    let rel_path = file.strip_prefix(repo_dir)?;
    let rel_bstr = gix::path::try_into_bstr(rel_path)?;
    let index = repo.index()?;
    let Some(entry) = index.entry_by_path(rel_bstr.as_ref()) else {
        return Ok(None);
    };
    if entry.mode == gix::index::entry::Mode::FILE
        || entry.mode == gix::index::entry::Mode::FILE_EXECUTABLE
    {
        Ok(Some(entry.id))
    } else {
        bail!("index entry at {} is not a blob", file.display())
    }
}

pub fn get_diff_base_for(file: &Path, base: &DiffBase, trust_full: bool) -> Result<Vec<u8>> {
    debug_assert!(!file.exists() || file.is_file());
    debug_assert!(file.is_absolute());
    let file = gix::path::realpath(file).context("resolve symlinks")?;

    // TODO cache repository lookup

    let repo_dir = get_repo_dir(&file)?;
    let repo = open_repo(repo_dir, trust_full)
        .context("failed to open git repo")?
        .to_thread_local();

    if matches!(base, DiffBase::Unstaged) {
        let Some(file_oid) = find_file_in_index(&repo, &file)? else {
            bail!("file is not in git index");
        };
        return read_filtered_blob(&repo, file_oid, &file);
    }

    let base_rev = match base {
        DiffBase::Rev(rev) => Some(rev.as_ref()),
        DiffBase::Head | DiffBase::Staged => None,
        DiffBase::Unstaged => unreachable!(),
    };

    let base_commit = match resolve_commit(&repo, base_rev) {
        Ok(commit) => Some(commit),
        Err(err) if base_rev.is_none() => {
            // Unborn repository (no HEAD commit yet): staged files have an empty base.
            if find_file_in_index(&repo, &file)?.is_some() {
                return Ok(Vec::new());
            }
            return Err(err);
        }
        Err(err) => return Err(err),
    };

    let file_oid = match base_commit
        .as_ref()
        .and_then(|c| find_file_in_commit(&repo, c, &file).transpose())
        .transpose()?
    {
        Some(oid) => oid,
        None => {
            // Newly added files relative to a custom base, or newly staged files relative to HEAD,
            // have an empty base so all lines render as insertions.
            if (base_rev.is_some() && file.is_file())
                || (base_rev.is_none() && find_file_in_index(&repo, &file)?.is_some())
            {
                return Ok(Vec::new());
            }
            bail!("file is untracked");
        }
    };

    read_filtered_blob(&repo, file_oid, &file)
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

#[cfg(test)]
pub fn for_each_changed_file_at(
    cwd: &Path,
    base_rev: Option<&str>,
    trust_full: bool,
    f: impl Fn(Result<FileChange>) -> bool,
) -> Result<()> {
    let base = match base_rev {
        Some(rev) => DiffBase::Rev(rev.into()),
        None => DiffBase::Head,
    };
    for_each_changed_file_for(cwd, &base, trust_full, f)
}

pub fn for_each_changed_file_for(
    cwd: &Path,
    base: &DiffBase,
    trust_full: bool,
    f: impl Fn(Result<FileChange>) -> bool,
) -> Result<()> {
    let repo = open_repo(cwd, trust_full)?.to_thread_local();
    match base {
        DiffBase::Head => {
            let tree_id = match repo.head_commit() {
                Ok(head) => head.tree_id()?.detach(),
                Err(_) => ObjectId::empty_tree(repo.object_hash()),
            };
            status_against_tree(&repo, tree_id, f)
        }
        DiffBase::Staged => {
            let tree_id = match repo.head_commit() {
                Ok(head) => head.tree_id()?.detach(),
                Err(_) => ObjectId::empty_tree(repo.object_hash()),
            };
            status_staged_only(&repo, tree_id, f)
        }
        DiffBase::Unstaged => status(&repo, f),
        DiffBase::Rev(rev) => {
            let base_commit = resolve_commit(&repo, Some(rev))?;
            status_against_tree(&repo, base_commit.tree_id()?.detach(), f)
        }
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

fn map_tree_index_change(
    work_dir: &Path,
    ti_change: gix::diff::index::Change,
) -> Result<FileChange> {
    let change = match ti_change {
        gix::diff::index::Change::Addition { location, .. } => FileChange::Added {
            path: work_dir.join(location.to_path()?),
        },
        gix::diff::index::Change::Deletion { location, .. } => FileChange::Deleted {
            path: work_dir.join(location.to_path()?),
        },
        gix::diff::index::Change::Modification { location, .. } => FileChange::Modified {
            path: work_dir.join(location.to_path()?),
        },
        gix::diff::index::Change::Rewrite {
            source_location,
            location,
            ..
        } => FileChange::Renamed {
            from_path: work_dir.join(source_location.to_path()?),
            to_path: work_dir.join(location.to_path()?),
        },
    };
    Ok(change)
}

/// Lists only staged changes between `base_tree_id` (typically `HEAD`) and the git index.
fn status_staged_only(
    repo: &Repository,
    base_tree_id: ObjectId,
    f: impl Fn(Result<FileChange>) -> bool,
) -> Result<()> {
    let work_dir = repo
        .workdir()
        .ok_or_else(|| anyhow::anyhow!("working tree not found"))?
        .to_path_buf();

    let rewrites = default_rewrites();
    let status_platform = repo
        .status(gix::progress::Discard)?
        .head_tree(base_tree_id)
        .untracked_files(UntrackedFiles::None)
        .tree_index_track_renames(tree_index::TrackRenames::Given(rewrites));

    let empty_patterns = vec![];
    let status_iter = status_platform.into_iter(empty_patterns)?;

    let mut changes: Vec<FileChange> = Vec::new();
    for item in status_iter {
        let Ok(item) = item.map_err(|err| f(Err(err.into()))) else {
            continue;
        };
        if let StatusItem::TreeIndex(ti_change) = item {
            changes.push(map_tree_index_change(&work_dir, ti_change)?);
        }
    }

    changes.sort_by(|a, b| a.path().cmp(b.path()));
    for change in changes {
        if !f(Ok(change)) {
            break;
        }
    }

    Ok(())
}

/// Lists all files changed between `base_tree_id` and the current working tree
/// (including committed branch changes, staged changes, unstaged edits, and untracked files).
fn status_against_tree(
    repo: &Repository,
    base_tree_id: ObjectId,
    f: impl Fn(Result<FileChange>) -> bool,
) -> Result<()> {
    let work_dir = repo
        .workdir()
        .ok_or_else(|| anyhow::anyhow!("working tree not found"))?
        .to_path_buf();

    let rewrites = default_rewrites();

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
                let change = map_tree_index_change(&work_dir, ti_change)?;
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

fn default_rewrites() -> Rewrites {
    Rewrites {
        copies: None,
        percentage: Some(0.5),
        limit: 1000,
        ..Default::default()
    }
}

struct CommitHeader {
    author: String,
    author_email: String,
    timestamp: i64,
    date_short: String,
    date_iso: String,
}

fn extract_commit_header(commit: &Commit) -> CommitHeader {
    let (author, author_email, time) = match commit.author() {
        Ok(sig) => {
            let t = sig.time().ok().or_else(|| commit.time().ok());
            (
                sig.name.to_str_lossy().into_owned(),
                sig.email.to_str_lossy().into_owned(),
                t,
            )
        }
        Err(_) => (String::new(), String::new(), commit.time().ok()),
    };
    let timestamp = time.map(|t| t.seconds).unwrap_or(0);
    let date_short = time
        .and_then(|t| t.format(gix::date::time::format::SHORT).ok())
        .unwrap_or_else(|| "0000-00-00".to_owned());
    let date_iso = time
        .and_then(|t| t.format(gix::date::time::format::ISO8601).ok())
        .unwrap_or_else(|| "0000-00-00".to_owned());

    CommitHeader {
        author,
        author_email,
        timestamp,
        date_short,
        date_iso,
    }
}

fn extract_blame_commit(repo: &Repository, oid: ObjectId) -> Result<BlameCommit> {
    let commit = repo.find_commit(oid)?;
    let header = extract_commit_header(&commit);
    let summary = commit
        .message()
        .map(|m| m.title.to_str_lossy().trim().to_owned())
        .unwrap_or_default();
    let parent_id = commit.parent_ids().next().map(|p| p.detach().to_string());

    Ok(BlameCommit {
        id: oid.to_string(),
        short_id: oid.to_hex_with_len(8).to_string(),
        author: header.author,
        author_email: header.author_email,
        timestamp: header.timestamp,
        date: header.date_short,
        summary,
        parent_id,
    })
}

/// Resolves the repo-relative path of a file in `target_commit`.
///
/// If `repo_path` does not exist in `target_commit` and `child_rev` is supplied,
/// checks whether `repo_path` was renamed between `target_commit` and `child_rev`.
fn resolve_path_at_commit(
    repo: &Repository,
    target_commit: &Commit,
    repo_path: &str,
    child_rev: Option<&str>,
) -> Result<String> {
    let target_tree = target_commit.tree()?;
    if target_tree.lookup_entry_by_path(repo_path)?.is_some() {
        return Ok(repo_path.to_owned());
    }

    if let Some(child_spec) = child_rev {
        if let Ok(child_commit) = resolve_commit(repo, Some(child_spec)) {
            if let Ok(child_tree) = child_commit.tree() {
                let diff_opts = gix::diff::Options::default().with_rewrites(Some(default_rewrites()));
                if let Ok(changes) =
                    repo.diff_tree_to_tree(Some(&target_tree), Some(&child_tree), Some(diff_opts))
                {
                    for change in changes {
                        if let gix::object::tree::diff::ChangeDetached::Rewrite {
                            source_location,
                            location,
                            ..
                        } = change
                        {
                            if location.to_str_lossy() == repo_path {
                                return Ok(source_location.to_str_lossy().into_owned());
                            }
                        }
                    }
                }
            }
        }
    }

    bail!(
        "file '{}' did not exist at revision {}",
        repo_path,
        target_commit.id.to_hex_with_len(8)
    )
}

/// Computes per-line git blame for `file` at `rev` (defaults to `HEAD`) using `gix`.
///
/// When stepping backward to a parent revision, pass `repo_path` (the path in the child
/// commit) and `child_rev` so renames introduced in `child_rev` are followed automatically.
pub fn blame_file_at(
    file: &Path,
    rev: Option<&str>,
    repo_path: Option<&str>,
    child_rev: Option<&str>,
    trust_full: bool,
) -> Result<BlameInfo> {
    let file = gix::path::realpath(file).context("resolve symlinks")?;
    let repo_dir = get_repo_dir(&file)?;
    let repo = open_repo(repo_dir, trust_full)
        .context("failed to open git repo")?
        .to_thread_local();

    let work_dir = repo.workdir().context("repo has no worktree")?;
    let initial_rel_path = match repo_path {
        Some(p) => p.to_owned(),
        None => {
            let rel = file.strip_prefix(work_dir)?;
            gix::path::try_into_bstr(rel)?
                .to_str_lossy()
                .into_owned()
        }
    };

    let head_id = repo.head_commit().ok().map(|c| c.id);
    let suspect = resolve_commit(&repo, rev)?;
    let is_head = head_id.is_some_and(|h| h == suspect.id);
    let resolved_path = resolve_path_at_commit(&repo, &suspect, &initial_rel_path, child_rev)?;

    let opts = gix::repository::blame_file::Options {
        diff_algorithm: Some(gix::diff::blob::Algorithm::Histogram),
        ranges: Default::default(),
        since: None,
        rewrites: Some(default_rewrites()),
    };

    let bstr_path = gix::bstr::BStr::new(resolved_path.as_bytes());
    let outcome = repo
        .blame_file(bstr_path, suspect.id, opts)
        .with_context(|| format!("failed to blame '{resolved_path}'"))?;

    let mut commit_indices: HashMap<ObjectId, usize> = HashMap::new();
    let mut commits: Vec<BlameCommit> = Vec::new();
    let mut min_timestamp = i64::MAX;
    let mut max_timestamp = i64::MIN;

    let total_lines = outcome
        .entries
        .iter()
        .map(|e| (e.start_in_blamed_file + e.len.get()) as usize)
        .max()
        .unwrap_or(0);

    let mut lines: Vec<Option<BlameLine>> = vec![None; total_lines];

    for entry in &outcome.entries {
        let commit_idx = if let Some(&idx) = commit_indices.get(&entry.commit_id) {
            idx
        } else {
            let info = extract_blame_commit(&repo, entry.commit_id)?;
            min_timestamp = min_timestamp.min(info.timestamp);
            max_timestamp = max_timestamp.max(info.timestamp);
            let idx = commits.len();
            commits.push(info);
            commit_indices.insert(entry.commit_id, idx);
            idx
        };

        let source_path = entry
            .source_file_name
            .as_ref()
            .map(|p| p.to_str_lossy().into_owned())
            .unwrap_or_else(|| resolved_path.clone());

        let start = entry.start_in_blamed_file as usize;
        let len = entry.len.get() as usize;
        for offset in 0..len {
            if let Some(slot) = lines.get_mut(start + offset) {
                *slot = Some(BlameLine {
                    commit_idx,
                    orig_line: entry.start_in_source_file + offset as u32,
                    source_path: source_path.clone(),
                });
            }
        }
    }

    if commits.is_empty() {
        min_timestamp = 0;
        max_timestamp = 0;
    }

    // Apply worktree line-ending filters to match buffer line endings when remapping dirty edits.
    let blob_bytes = repo
        .filter_pipeline(None)
        .ok()
        .and_then(|(mut pipeline, _)| {
            let mut worktree_outcome = pipeline
                .convert_to_worktree(&outcome.blob, bstr_path, Delay::Forbid)
                .ok()?;
            let mut buf = Vec::with_capacity(outcome.blob.len());
            worktree_outcome.read_to_end(&mut buf).ok()?;
            Some(buf)
        })
        .unwrap_or(outcome.blob);
    let base_text = helix_core::Rope::from_str(&String::from_utf8_lossy(&blob_bytes));

    let lines = lines
        .into_iter()
        .map(|slot| {
            slot.unwrap_or_else(|| BlameLine {
                commit_idx: 0,
                orig_line: 0,
                source_path: resolved_path.clone(),
            })
        })
        .collect();

    Ok(BlameInfo {
        revision: suspect.id.to_string(),
        short_revision: suspect.id.to_hex_with_len(8).to_string(),
        repo_path: resolved_path,
        is_head,
        commits,
        lines,
        base_text,
        min_timestamp,
        max_timestamp,
    })
}

const MAX_STAT_BLOB_BYTES: usize = 2 * 1024 * 1024;
const MAX_COMMIT_DIFF_LINES: usize = 160;

fn read_text_blob(repo: &Repository, oid: ObjectId) -> Option<String> {
    let obj = repo.find_object(oid).ok()?;
    let data = &obj.data;
    if data.len() > MAX_STAT_BLOB_BYTES || data.iter().take(8192).any(|&b| b == 0) {
        return None;
    }
    Some(String::from_utf8_lossy(data).into_owned())
}

fn count_line_changes(before: &str, after: &str) -> (usize, usize) {
    let input = imara_diff::InternedInput::new(before, after);
    let diff = imara_diff::Diff::compute(imara_diff::Algorithm::Histogram, &input);
    let mut insertions = 0usize;
    let mut deletions = 0usize;
    for hunk in diff.hunks() {
        deletions += hunk.before.len();
        insertions += hunk.after.len();
    }
    (insertions, deletions)
}

/// Fetches full commit metadata, changed-file stats, and the unified diff for `target_repo_path`
/// (if present in the commit) using `gix` and `imara-diff`.
pub fn get_commit_details(
    file: &Path,
    commit_rev: &str,
    target_repo_path: Option<&str>,
    focus_line: Option<u32>,
    trust_full: bool,
) -> Result<CommitDetails> {
    let file = gix::path::realpath(file).context("resolve symlinks")?;
    let repo_dir = get_repo_dir(&file)?;
    let repo = open_repo(repo_dir, trust_full)
        .context("failed to open git repo")?
        .to_thread_local();

    let commit = resolve_commit(&repo, Some(commit_rev))?;
    let header = extract_commit_header(&commit);

    let parents: Vec<String> = commit
        .parent_ids()
        .map(|p| p.detach().to_string())
        .collect();
    let message = commit
        .message_raw_sloppy()
        .to_str_lossy()
        .trim_end()
        .to_owned();

    let new_tree = commit.tree()?;
    let old_tree = match commit.parent_ids().next() {
        Some(parent_id) => Some(repo.find_commit(parent_id.detach())?.tree()?),
        None => None,
    };

    let diff_opts = gix::diff::Options::default().with_rewrites(Some(default_rewrites()));
    let changes = repo.diff_tree_to_tree(old_tree.as_ref(), Some(&new_tree), Some(diff_opts))?;

    let default_rel_path = repo.workdir().and_then(|wd| {
        file.strip_prefix(wd)
            .ok()
            .and_then(|rel| gix::path::try_into_bstr(rel).ok())
            .map(|b| b.to_str_lossy().into_owned())
    });
    let wanted_path = target_repo_path.or(default_rel_path.as_deref());

    let mut files = Vec::with_capacity(changes.len());
    let mut file_diff = None;
    let mut matched_file_path = None;

    for change in changes {
        use gix::object::tree::diff::ChangeDetached;

        let (path, status, old_id, new_id, alt_path) = match change {
            ChangeDetached::Addition {
                location,
                entry_mode,
                id,
                ..
            } => {
                if !entry_mode.is_blob() {
                    continue;
                }
                (
                    location.to_str_lossy().into_owned(),
                    CommitFileStatus::Added,
                    None,
                    Some(id),
                    None,
                )
            }
            ChangeDetached::Deletion {
                location,
                entry_mode,
                id,
                ..
            } => {
                if !entry_mode.is_blob() {
                    continue;
                }
                (
                    location.to_str_lossy().into_owned(),
                    CommitFileStatus::Deleted,
                    Some(id),
                    None,
                    None,
                )
            }
            ChangeDetached::Modification {
                location,
                entry_mode,
                previous_id,
                id,
                ..
            } => {
                if !entry_mode.is_blob() {
                    continue;
                }
                (
                    location.to_str_lossy().into_owned(),
                    CommitFileStatus::Modified,
                    Some(previous_id),
                    Some(id),
                    None,
                )
            }
            ChangeDetached::Rewrite {
                source_location,
                location,
                entry_mode,
                source_id,
                id,
                ..
            } => {
                if !entry_mode.is_blob() {
                    continue;
                }
                let from = source_location.to_str_lossy().into_owned();
                let to = location.to_str_lossy().into_owned();
                (
                    to,
                    CommitFileStatus::Renamed { from: from.clone() },
                    Some(source_id),
                    Some(id),
                    Some(from),
                )
            }
        };

        let before_text = old_id.and_then(|oid| read_text_blob(&repo, oid));
        let after_text = new_id.and_then(|oid| read_text_blob(&repo, oid));

        let (insertions, deletions) = match (old_id, new_id, &before_text, &after_text) {
            (None, Some(_), _, Some(after)) => (after.lines().count(), 0),
            (Some(_), None, Some(before), _) => (0, before.lines().count()),
            (Some(_), Some(_), Some(before), Some(after)) => count_line_changes(before, after),
            _ => (0, 0),
        };

        let is_target = wanted_path.is_some_and(|w| {
            path == w || alt_path.as_deref() == Some(w)
        });
        if is_target && file_diff.is_none() {
            matched_file_path = Some(path.clone());
            let before_s = before_text.as_deref().unwrap_or("");
            let after_s = after_text.as_deref().unwrap_or("");
            if before_text.is_some() || after_text.is_some() {
                file_diff = format_unified_diff(
                    before_s,
                    after_s,
                    3,
                    focus_line,
                    MAX_COMMIT_DIFF_LINES,
                );
            }
        }

        files.push(CommitFileStat {
            path,
            status,
            insertions,
            deletions,
        });
    }

    Ok(CommitDetails {
        id: commit.id.to_string(),
        short_id: commit.id.to_hex_with_len(8).to_string(),
        author: header.author,
        author_email: header.author_email,
        date: header.date_iso,
        timestamp: header.timestamp,
        parents,
        message,
        files,
        file_path: matched_file_path,
        file_diff,
    })
}
