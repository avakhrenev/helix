use std::{fs::File, io::Write, path::Path, process::Command};

use tempfile::TempDir;

use crate::git;

fn exec_git_cmd(args: &str, git_dir: &Path) {
    let res = Command::new("git")
        .arg("-C")
        .arg(git_dir) // execute the git command in this directory
        .args(args.split_whitespace())
        .env_remove("GIT_DIR")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .env("GIT_TERMINAL_PROMPT", "false")
        .env("GIT_AUTHOR_DATE", "2000-01-01 00:00:00 +0000")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .env("GIT_AUTHOR_NAME", "author")
        .env("GIT_COMMITTER_DATE", "2000-01-02 00:00:00 +0000")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .env("GIT_COMMITTER_NAME", "committer")
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
        .env("GIT_CONFIG_VALUE_0", "false")
        .env("GIT_CONFIG_KEY_1", "init.defaultBranch")
        .env("GIT_CONFIG_VALUE_1", "main")
        .output()
        .unwrap_or_else(|_| panic!("`git {args}` failed"));
    if !res.status.success() {
        println!("{}", String::from_utf8_lossy(&res.stdout));
        eprintln!("{}", String::from_utf8_lossy(&res.stderr));
        panic!("`git {args}` failed (see output above)")
    }
}

fn create_commit(repo: &Path, add_modified: bool) {
    if add_modified {
        exec_git_cmd("add -A", repo);
    }
    exec_git_cmd("commit -m message", repo);
}

fn empty_git_repo() -> TempDir {
    let tmp = tempfile::tempdir().expect("create temp dir for git testing");
    exec_git_cmd("init", tmp.path());
    exec_git_cmd("config user.email test@helix.org", tmp.path());
    exec_git_cmd("config user.name helix-test", tmp.path());
    tmp
}

#[test]
fn missing_file() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    File::create(&file).unwrap().write_all(b"foo").unwrap();

    assert!(git::get_diff_base(&file, true).is_err());
}

#[test]
fn unmodified_file() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    let contents = b"foo".as_slice();
    File::create(&file).unwrap().write_all(contents).unwrap();
    create_commit(temp_git.path(), true);
    assert_eq!(
        git::get_diff_base(&file, true).unwrap(),
        Vec::from(contents)
    );
}

#[test]
fn modified_file() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    let contents = b"foo".as_slice();
    File::create(&file).unwrap().write_all(contents).unwrap();
    create_commit(temp_git.path(), true);
    File::create(&file).unwrap().write_all(b"bar").unwrap();

    assert_eq!(
        git::get_diff_base(&file, true).unwrap(),
        Vec::from(contents)
    );
}

/// Test that `get_file_head` does not return content for a directory.
/// This is important to correctly cover cases where a directory is removed and replaced by a file.
/// If the contents of the directory object were returned a diff between a path and the directory children would be produced.
#[test]
fn directory() {
    let temp_git = empty_git_repo();
    let dir = temp_git.path().join("file.txt");
    std::fs::create_dir(&dir).expect("");
    let file = dir.join("file.txt");
    let contents = b"foo".as_slice();
    File::create(file).unwrap().write_all(contents).unwrap();

    create_commit(temp_git.path(), true);

    std::fs::remove_dir_all(&dir).unwrap();
    File::create(&dir).unwrap().write_all(b"bar").unwrap();
    assert!(git::get_diff_base(&dir, true).is_err());
}

/// Test that `get_diff_base` resolves symlinks so that the same diff base is
/// used as the target file.
///
/// This is important to correctly cover cases where a symlink is removed and
/// replaced by a file. If the contents of the symlink object were returned
/// a diff between a literal file path and the actual file content would be
/// produced (bad ui).
#[cfg(any(unix, windows))]
#[test]
fn symlink() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(not(unix))]
    use std::os::windows::fs::symlink_file as symlink;

    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    let contents = Vec::from(b"foo");
    File::create(&file).unwrap().write_all(&contents).unwrap();
    let file_link = temp_git.path().join("file_link.txt");

    symlink("file.txt", &file_link).unwrap();
    create_commit(temp_git.path(), true);

    assert_eq!(git::get_diff_base(&file_link, true).unwrap(), contents);
    assert_eq!(git::get_diff_base(&file, true).unwrap(), contents);
}

/// Test that `get_diff_base` returns content when the file is a symlink to
/// another file that is in a git repo, but the symlink itself is not.
#[cfg(any(unix, windows))]
#[test]
fn symlink_to_git_repo() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(not(unix))]
    use std::os::windows::fs::symlink_file as symlink;

    let temp_dir = tempfile::tempdir().expect("create temp dir");
    let temp_git = empty_git_repo();

    let file = temp_git.path().join("file.txt");
    let contents = Vec::from(b"foo");
    File::create(&file).unwrap().write_all(&contents).unwrap();
    create_commit(temp_git.path(), true);

    let file_link = temp_dir.path().join("file_link.txt");
    symlink(&file, &file_link).unwrap();

    assert_eq!(git::get_diff_base(&file_link, true).unwrap(), contents);
    assert_eq!(git::get_diff_base(&file, true).unwrap(), contents);
}

#[test]
fn diff_base_against_branch_and_parent() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("file.txt");
    File::create(&file).unwrap().write_all(b"v1\n").unwrap();
    create_commit(temp_git.path(), true);

    exec_git_cmd("checkout -b feature", temp_git.path());
    File::create(&file).unwrap().write_all(b"v2\n").unwrap();
    let new_file = temp_git.path().join("added.txt");
    File::create(&new_file)
        .unwrap()
        .write_all(b"brand new\n")
        .unwrap();
    create_commit(temp_git.path(), true);

    // Default HEAD base sees v2
    assert_eq!(git::get_diff_base_at(&file, None, true).unwrap(), b"v2\n");
    // Branch ref `main` and parent ref `HEAD~1` both see v1
    assert_eq!(
        git::get_diff_base_at(&file, Some("main"), true).unwrap(),
        b"v1\n"
    );
    assert_eq!(
        git::get_diff_base_at(&file, Some("HEAD~1"), true).unwrap(),
        b"v1\n"
    );

    // Short commit hash prefix works as diff base
    let main_short = git::resolve_diff_base(temp_git.path(), "main", true).unwrap();
    assert_eq!(
        git::get_diff_base_at(&file, Some(&main_short), true).unwrap(),
        b"v1\n"
    );

    // Newly added branch file has empty base relative to `main`
    assert_eq!(
        git::get_diff_base_at(&new_file, Some("main"), true).unwrap(),
        b""
    );
}

#[test]
fn diff_base_merge_base() {
    let temp_git = empty_git_repo();
    let shared = temp_git.path().join("shared.txt");
    let main_only = temp_git.path().join("main_only.txt");

    File::create(&shared)
        .unwrap()
        .write_all(b"common\n")
        .unwrap();
    File::create(&main_only)
        .unwrap()
        .write_all(b"main-v1\n")
        .unwrap();
    create_commit(temp_git.path(), true);

    // Branch off from common base
    exec_git_cmd("checkout -b feature", temp_git.path());
    File::create(&shared)
        .unwrap()
        .write_all(b"feature-edit\n")
        .unwrap();
    create_commit(temp_git.path(), true);

    // Advance main independently with an unrelated change
    exec_git_cmd("checkout main", temp_git.path());
    File::create(&main_only)
        .unwrap()
        .write_all(b"main-v2\n")
        .unwrap();
    create_commit(temp_git.path(), true);

    // Return to feature branch
    exec_git_cmd("checkout feature", temp_git.path());

    // Direct diff against `main` sees `main-v2`, whereas merge-base `main...HEAD` sees `main-v1`
    assert_eq!(
        git::get_diff_base_at(&main_only, Some("main"), true).unwrap(),
        b"main-v2\n"
    );
    assert_eq!(
        git::get_diff_base_at(&main_only, Some("main...HEAD"), true).unwrap(),
        b"main-v1\n"
    );
    assert_eq!(
        git::get_diff_base_at(&shared, Some("main..."), true).unwrap(),
        b"common\n"
    );
}

#[test]
fn changed_files_against_branch_base() {
    use crate::FileChange;
    use std::sync::{Arc, Mutex};

    let temp_git = empty_git_repo();
    let modified = temp_git.path().join("modified.txt");
    let deleted = temp_git.path().join("deleted.txt");
    let untouched = temp_git.path().join("untouched.txt");

    File::create(&modified).unwrap().write_all(b"a\n").unwrap();
    File::create(&deleted).unwrap().write_all(b"bye\n").unwrap();
    File::create(&untouched).unwrap().write_all(b"same\n").unwrap();
    create_commit(temp_git.path(), true);

    exec_git_cmd("checkout -b feature", temp_git.path());
    File::create(&modified).unwrap().write_all(b"b\n").unwrap();
    std::fs::remove_file(&deleted).unwrap();
    let added = temp_git.path().join("added.txt");
    File::create(&added).unwrap().write_all(b"new\n").unwrap();
    create_commit(temp_git.path(), true);

    // Also add an unstaged worktree edit on top of the committed branch
    let worktree_edit = temp_git.path().join("untracked.txt");
    File::create(&worktree_edit)
        .unwrap()
        .write_all(b"wip\n")
        .unwrap();

    let found = Arc::new(Mutex::new(Vec::new()));
    let found_clone = found.clone();
    git::for_each_changed_file_at(temp_git.path(), Some("main...HEAD"), true, move |res| {
        if let Ok(change) = res {
            let kind = match &change {
                FileChange::Added { .. } => "added",
                FileChange::Modified { .. } => "modified",
                FileChange::Deleted { .. } => "deleted",
                FileChange::Untracked { .. } => "untracked",
                FileChange::Renamed { .. } => "renamed",
                FileChange::Conflict { .. } => "conflict",
            };
            let name = change
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            found_clone.lock().unwrap().push((name, kind));
        }
        true
    })
    .unwrap();

    let mut found = found.lock().unwrap().clone();
    found.sort();
    assert_eq!(
        found,
        vec![
            ("added.txt".to_owned(), "added"),
            ("deleted.txt".to_owned(), "deleted"),
            ("modified.txt".to_owned(), "modified"),
            ("untracked.txt".to_owned(), "untracked"),
        ]
    );
}

fn exec_git_cmd_with_env(args: &[&str], git_dir: &Path, extra_env: &[(&str, &str)]) {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(git_dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .env("GIT_TERMINAL_PROMPT", "false")
        .env("GIT_AUTHOR_DATE", "2024-01-10 12:00:00 +0000")
        .env("GIT_AUTHOR_EMAIL", "alice@example.com")
        .env("GIT_AUTHOR_NAME", "Alice")
        .env("GIT_COMMITTER_DATE", "2024-01-10 12:00:00 +0000")
        .env("GIT_COMMITTER_EMAIL", "alice@example.com")
        .env("GIT_COMMITTER_NAME", "Alice")
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
        .env("GIT_CONFIG_VALUE_0", "false")
        .env("GIT_CONFIG_KEY_1", "init.defaultBranch")
        .env("GIT_CONFIG_VALUE_1", "main");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let res = cmd.output().expect("git command should run");
    assert!(
        res.status.success(),
        "git {args:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr)
    );
}

#[test]
fn blame_tracks_multiple_commits_and_authors() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("demo.txt");

    File::create(&file)
        .unwrap()
        .write_all(b"line0\nline1\nline2\n")
        .unwrap();
    exec_git_cmd_with_env(&["add", "-A"], temp_git.path(), &[]);
    exec_git_cmd_with_env(
        &["commit", "-m", "initial commit"],
        temp_git.path(),
        &[
            ("GIT_AUTHOR_NAME", "Alice"),
            ("GIT_AUTHOR_DATE", "2024-01-10 12:00:00 +0000"),
        ],
    );

    File::create(&file)
        .unwrap()
        .write_all(b"line0\nline1_edited\nline2\nline3_added\n")
        .unwrap();
    exec_git_cmd_with_env(&["add", "-A"], temp_git.path(), &[]);
    exec_git_cmd_with_env(
        &["commit", "-m", "second commit"],
        temp_git.path(),
        &[
            ("GIT_AUTHOR_NAME", "Bob"),
            ("GIT_AUTHOR_EMAIL", "bob@example.com"),
            ("GIT_AUTHOR_DATE", "2025-06-15 15:30:00 +0000"),
        ],
    );

    let info = git::blame_file_at(&file, None, None, None, true).unwrap();
    assert!(info.is_head);
    assert_eq!(info.repo_path, "demo.txt");
    assert_eq!(info.lines.len(), 4);
    assert_eq!(info.commits.len(), 2);
    assert!(info.min_timestamp < info.max_timestamp);

    let (_, c0) = info.line_commit(0).unwrap();
    let (_, c1) = info.line_commit(1).unwrap();
    let (_, c2) = info.line_commit(2).unwrap();
    let (_, c3) = info.line_commit(3).unwrap();

    assert_eq!(c0.author, "Alice");
    assert_eq!(c0.date, "2024-01-10");
    assert_eq!(c0.summary, "initial commit");
    assert!(c0.parent_id.is_none());

    assert_eq!(c1.author, "Bob");
    assert_eq!(c1.date, "2025-06-15");
    assert_eq!(c1.summary, "second commit");
    assert_eq!(c1.parent_id.as_deref(), Some(c0.id.as_str()));

    assert_eq!(c2.author, "Alice");
    assert_eq!(c3.author, "Bob");
}

#[test]
fn blame_parent_follows_renames() {
    let temp_git = empty_git_repo();
    let old_file = temp_git.path().join("old.txt");
    let new_file = temp_git.path().join("new.txt");

    File::create(&old_file)
        .unwrap()
        .write_all(b"alpha\nbeta\ngamma\ndelta\n")
        .unwrap();
    exec_git_cmd_with_env(&["add", "-A"], temp_git.path(), &[]);
    exec_git_cmd_with_env(
        &["commit", "-m", "add old.txt"],
        temp_git.path(),
        &[("GIT_AUTHOR_NAME", "Alice")],
    );

    exec_git_cmd_with_env(&["mv", "old.txt", "new.txt"], temp_git.path(), &[]);
    File::create(&new_file)
        .unwrap()
        .write_all(b"alpha\nbeta_mod\ngamma\ndelta\n")
        .unwrap();
    exec_git_cmd_with_env(&["add", "-A"], temp_git.path(), &[]);
    exec_git_cmd_with_env(
        &["commit", "-m", "rename and edit"],
        temp_git.path(),
        &[("GIT_AUTHOR_NAME", "Bob")],
    );

    let head_blame = git::blame_file_at(&new_file, None, None, None, true).unwrap();
    let (line1, commit1) = head_blame.line_commit(1).unwrap();
    assert_eq!(commit1.author, "Bob");
    let parent_id = commit1.parent_id.as_deref().unwrap();

    // Stepping to parent must follow the rename back to `old.txt`.
    let parent_blame = git::blame_file_at(
        &new_file,
        Some(parent_id),
        Some(&line1.source_path),
        Some(&commit1.id),
        true,
    )
    .unwrap();
    assert!(!parent_blame.is_head);
    assert_eq!(parent_blame.repo_path, "old.txt");
    assert_eq!(parent_blame.lines.len(), 4);
    let (_, orig_c1) = parent_blame.line_commit(1).unwrap();
    assert_eq!(orig_c1.author, "Alice");
    assert_eq!(orig_c1.summary, "add old.txt");
}

#[test]
fn commit_details_includes_stats_and_file_diff() {
    use crate::CommitFileStatus;

    let temp_git = empty_git_repo();
    let file_a = temp_git.path().join("a.txt");
    let file_b = temp_git.path().join("b.txt");

    File::create(&file_a)
        .unwrap()
        .write_all(b"one\ntwo\nthree\n")
        .unwrap();
    exec_git_cmd_with_env(&["add", "-A"], temp_git.path(), &[]);
    exec_git_cmd_with_env(&["commit", "-m", "init"], temp_git.path(), &[]);

    File::create(&file_a)
        .unwrap()
        .write_all(b"one\ntwo_updated\nthree\nfour\n")
        .unwrap();
    File::create(&file_b)
        .unwrap()
        .write_all(b"extra\n")
        .unwrap();
    exec_git_cmd_with_env(&["add", "-A"], temp_git.path(), &[]);
    exec_git_cmd_with_env(
        &["commit", "-m", "update a and add b\n\nBody paragraph."],
        temp_git.path(),
        &[
            ("GIT_AUTHOR_NAME", "Bob"),
            ("GIT_AUTHOR_EMAIL", "bob@example.com"),
            ("GIT_AUTHOR_DATE", "2025-07-01 09:00:00 +0000"),
        ],
    );

    let details = git::get_commit_details(&file_a, "HEAD", Some("a.txt"), Some(1), true).unwrap();
    assert_eq!(details.author, "Bob");
    assert_eq!(details.author_email, "bob@example.com");
    assert!(details.message.contains("update a and add b"));
    assert!(details.message.contains("Body paragraph."));
    assert_eq!(details.parents.len(), 1);
    assert_eq!(details.files.len(), 2);

    let stat_a = details.files.iter().find(|f| f.path == "a.txt").unwrap();
    assert_eq!(stat_a.status, CommitFileStatus::Modified);
    assert_eq!((stat_a.insertions, stat_a.deletions), (2, 1));

    let stat_b = details.files.iter().find(|f| f.path == "b.txt").unwrap();
    assert_eq!(stat_b.status, CommitFileStatus::Added);
    assert_eq!((stat_b.insertions, stat_b.deletions), (1, 0));

    let diff = details.file_diff.as_deref().unwrap();
    assert!(diff.contains("-two"));
    assert!(diff.contains("+two_updated"));
    assert!(diff.contains("+four"));
}

#[test]
fn changed_files_and_diff_base_for_head_staged_and_unstaged() {
    use crate::{DiffBase, FileChange};
    use std::sync::{Arc, Mutex};

    let temp_git = empty_git_repo();
    let staged_only = temp_git.path().join("staged_only.txt");
    let unstaged_only = temp_git.path().join("unstaged_only.txt");
    let both = temp_git.path().join("both.txt");

    File::create(&staged_only).unwrap().write_all(b"v1\n").unwrap();
    File::create(&unstaged_only).unwrap().write_all(b"v1\n").unwrap();
    File::create(&both).unwrap().write_all(b"v1\n").unwrap();
    create_commit(temp_git.path(), true);

    // Staged-only edit + newly staged file
    File::create(&staged_only)
        .unwrap()
        .write_all(b"v2_staged\n")
        .unwrap();
    let newly_staged = temp_git.path().join("newly_staged.txt");
    File::create(&newly_staged)
        .unwrap()
        .write_all(b"brand_new\n")
        .unwrap();
    // Staged edit + further unstaged edit on `both.txt`
    File::create(&both)
        .unwrap()
        .write_all(b"v2_staged\n")
        .unwrap();
    exec_git_cmd("add staged_only.txt newly_staged.txt both.txt", temp_git.path());

    File::create(&both)
        .unwrap()
        .write_all(b"v3_worktree\n")
        .unwrap();
    File::create(&unstaged_only)
        .unwrap()
        .write_all(b"v2_worktree\n")
        .unwrap();
    let untracked = temp_git.path().join("untracked.txt");
    File::create(&untracked).unwrap().write_all(b"wip\n").unwrap();

    let collect = |base: &DiffBase| -> Vec<(String, &'static str)> {
        let found = Arc::new(Mutex::new(Vec::new()));
        let found_clone = found.clone();
        git::for_each_changed_file_for(temp_git.path(), base, true, move |res| {
            if let Ok(change) = res {
                let kind = match &change {
                    FileChange::Added { .. } => "added",
                    FileChange::Modified { .. } => "modified",
                    FileChange::Deleted { .. } => "deleted",
                    FileChange::Untracked { .. } => "untracked",
                    FileChange::Renamed { .. } => "renamed",
                    FileChange::Conflict { .. } => "conflict",
                };
                let name = change
                    .path()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                found_clone.lock().unwrap().push((name, kind));
            }
            true
        })
        .unwrap();
        let mut out = found.lock().unwrap().clone();
        out.sort();
        out
    };

    // Default HEAD mode shows staged + unstaged + untracked.
    assert_eq!(
        collect(&DiffBase::Head),
        vec![
            ("both.txt".to_owned(), "modified"),
            ("newly_staged.txt".to_owned(), "added"),
            ("staged_only.txt".to_owned(), "modified"),
            ("unstaged_only.txt".to_owned(), "modified"),
            ("untracked.txt".to_owned(), "untracked"),
        ]
    );

    // Staged mode shows only HEAD -> index changes.
    assert_eq!(
        collect(&DiffBase::Staged),
        vec![
            ("both.txt".to_owned(), "modified"),
            ("newly_staged.txt".to_owned(), "added"),
            ("staged_only.txt".to_owned(), "modified"),
        ]
    );

    // Unstaged mode shows only index -> worktree + untracked changes.
    assert_eq!(
        collect(&DiffBase::Unstaged),
        vec![
            ("both.txt".to_owned(), "modified"),
            ("unstaged_only.txt".to_owned(), "modified"),
            ("untracked.txt".to_owned(), "untracked"),
        ]
    );

    // Buffer diff bases match each mode's semantics.
    assert_eq!(
        git::get_diff_base_for(&both, &DiffBase::Head, true).unwrap(),
        b"v1\n"
    );
    assert_eq!(
        git::get_diff_base_for(&both, &DiffBase::Staged, true).unwrap(),
        b"v1\n"
    );
    assert_eq!(
        git::get_diff_base_for(&both, &DiffBase::Unstaged, true).unwrap(),
        b"v2_staged\n"
    );
    assert_eq!(
        git::get_diff_base_for(&newly_staged, &DiffBase::Head, true).unwrap(),
        b""
    );
    assert_eq!(
        git::get_diff_base_for(&newly_staged, &DiffBase::Staged, true).unwrap(),
        b""
    );
    assert_eq!(
        git::get_diff_base_for(&newly_staged, &DiffBase::Unstaged, true).unwrap(),
        b"brand_new\n"
    );
    assert!(git::get_diff_base_for(&untracked, &DiffBase::Head, true).is_err());
    assert!(git::get_diff_base_for(&untracked, &DiffBase::Unstaged, true).is_err());
}

#[test]
fn list_refs_returns_branches_and_tags() {
    let temp_git = empty_git_repo();
    let file = temp_git.path().join("f.txt");
    File::create(&file).unwrap().write_all(b"hi\n").unwrap();
    create_commit(temp_git.path(), true);

    exec_git_cmd("branch feature/demo", temp_git.path());
    exec_git_cmd("tag v1.0.0", temp_git.path());

    let refs = git::list_refs(temp_git.path(), true).unwrap();
    assert!(refs.contains(&"main".to_owned()), "refs: {refs:?}");
    assert!(refs.contains(&"feature/demo".to_owned()), "refs: {refs:?}");
    assert!(refs.contains(&"v1.0.0".to_owned()), "refs: {refs:?}");
}
