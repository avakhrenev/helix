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
