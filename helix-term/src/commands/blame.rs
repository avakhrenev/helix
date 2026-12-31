use std::path::PathBuf;

use anyhow::{bail, Result};
use helix_vcs::{BlameLineMap, CommitDetails, CommitFileStatus};
use helix_view::{current, current_ref, DocumentId, Editor, ViewId};

use crate::commands::Context;
use crate::compositor::Compositor;
use crate::job::{self, Callback, Jobs};
use crate::ui::{self, Popup};

const MAX_POPUP_FILES: usize = 20;

fn doc_trust_full(editor: &Editor) -> bool {
    let (_, doc) = current_ref!(editor);
    editor
        .workspace_trust
        .query(
            doc.workspace_root(),
            helix_loader::workspace_trust::TrustQuery::Git,
        )
        .is_trusted()
}

fn spawn_blame_load(
    editor: &mut Editor,
    jobs: &mut Jobs,
    doc_id: DocumentId,
    view_id: ViewId,
    path: PathBuf,
    rev: Option<String>,
    repo_path: Option<String>,
    child_rev: Option<String>,
    push_parent: bool,
    hide_on_error: bool,
) {
    let trust_full = doc_trust_full(editor);
    let generation = {
        let Some(doc) = editor.documents.get_mut(&doc_id) else {
            return;
        };
        doc.blame_mut().begin_load()
    };
    let providers = editor.diff_providers.clone();

    let callback = async move {
        let result = tokio::task::spawn_blocking(move || {
            providers.blame_file(
                &path,
                rev.as_deref(),
                repo_path.as_deref(),
                child_rev.as_deref(),
                trust_full,
            )
        })
        .await;

        let call: job::Callback = Callback::Editor(Box::new(move |editor: &mut Editor| {
            let outcome = match result {
                Ok(res) => res,
                Err(join_err) => Err(anyhow::anyhow!("blame task failed: {join_err}")),
            };
            match outcome {
                Ok(info) => {
                    let is_head = info.is_head;
                    let short_rev = info.short_revision.clone();
                    let blamed_path = info.repo_path.clone();
                    if let Some(doc) = editor.documents.get_mut(&doc_id) {
                        let applied = if push_parent {
                            doc.blame_mut().push_parent_result(generation, info)
                        } else {
                            doc.blame_mut().set_result(generation, info)
                        };
                        if applied {
                            if is_head {
                                editor.set_status("Git blame enabled (HEAD)");
                            } else {
                                editor.set_status(format!(
                                    "Blaming revision {short_rev} ({blamed_path})"
                                ));
                            }
                        }
                    }
                }
                Err(err) => {
                    if let Some(doc) = editor.documents.get_mut(&doc_id) {
                        doc.blame_mut().finish_load_error(generation);
                    }
                    if hide_on_error && editor.tree.contains(view_id) {
                        editor.tree.get_mut(view_id).show_blame = false;
                    }
                    editor.set_error(format!("Git blame failed: {err}"));
                }
            }
        }));
        Ok(call)
    };

    jobs.callback(callback);
}

/// Toggles the left git-blame gutter on the active view.
pub(crate) fn git_blame_toggle(cx: &mut Context) {
    if let Err(err) = git_blame_toggle_impl(cx.editor, cx.jobs, None) {
        cx.editor.set_error(err.to_string());
    }
}

pub(crate) fn git_blame_toggle_impl(
    editor: &mut Editor,
    jobs: &mut Jobs,
    rev: Option<String>,
) -> Result<()> {
    let (view_id, doc_id, currently_shown, path) = {
        let (view, doc) = current_ref!(editor);
        (
            view.id,
            doc.id(),
            view.show_blame && (doc.blame().info().is_some() || doc.blame().is_loading()),
            doc.path().map(ToOwned::to_owned),
        )
    };

    // With no explicit revision, act as a toggle switch.
    if rev.is_none() && currently_shown {
        if editor.tree.contains(view_id) {
            editor.tree.get_mut(view_id).show_blame = false;
        }
        editor.set_status("Git blame hidden");
        return Ok(());
    }

    let Some(path) = path else {
        bail!("Cannot run git blame on an unsaved buffer");
    };

    if editor.tree.contains(view_id) {
        editor.tree.get_mut(view_id).show_blame = true;
    }

    spawn_blame_load(
        editor,
        jobs,
        doc_id,
        view_id,
        path,
        rev,
        None,
        None,
        false,
        !currently_shown,
    );

    Ok(())
}

/// Opens a scrollable popup with full commit details, changed-file stats,
/// and the commit's unified diff for the current file at the cursor line.
pub(crate) fn git_blame_show(cx: &mut Context) {
    if let Err(err) = git_blame_show_impl(cx.editor, cx.jobs) {
        cx.editor.set_error(err.to_string());
    }
}

pub(crate) fn git_blame_show_impl(editor: &mut Editor, jobs: &mut Jobs) -> Result<()> {
    let (view, doc) = current_ref!(editor);
    let Some(path) = doc.path().map(ToOwned::to_owned) else {
        bail!("Cannot inspect git blame on an unsaved buffer");
    };
    let doc_id = doc.id();
    let doc_text = doc.text().clone();
    let doc_version = doc.version();
    let cursor_line = doc
        .selection(view.id)
        .primary()
        .cursor_line(doc_text.slice(..));
    let trust_full = doc_trust_full(editor);
    let providers = editor.diff_providers.clone();

    if let Some(info) = doc.blame().info() {
        let Some((_info, blame_line, commit)) =
            doc.blame()
                .resolve_line(doc_version, &doc_text, cursor_line)
        else {
            if info.is_head {
                editor.set_status("Line is not committed yet");
            } else {
                editor.set_status(format!(
                    "Line was modified after revision {}",
                    info.short_revision
                ));
            }
            return Ok(());
        };

        let commit_id = commit.id;
        let source_path = blame_line.source_path;
        let orig_line = blame_line.orig_line;

        let callback = async move {
            let result = tokio::task::spawn_blocking(move || {
                providers.get_commit_details(
                    &path,
                    &commit_id,
                    Some(&source_path),
                    Some(orig_line),
                    trust_full,
                )
            })
            .await;

            let call: job::Callback = Callback::EditorCompositor(Box::new(
                move |editor: &mut Editor, compositor: &mut Compositor| {
                    let outcome = match result {
                        Ok(res) => res,
                        Err(join_err) => Err(anyhow::anyhow!("commit lookup failed: {join_err}")),
                    };
                    match outcome {
                        Ok(details) => {
                            let contents = format_commit_details_markdown(&details);
                            let markdown = ui::Markdown::new(contents, editor.syn_loader.clone());
                            let popup = Popup::new("blame-commit", markdown).auto_close(true);
                            compositor.replace_or_push("blame-commit", popup);
                        }
                        Err(err) => {
                            editor.set_error(format!("Failed to load commit details: {err}"));
                        }
                    }
                },
            ));
            Ok(call)
        };
        jobs.callback(callback);
        return Ok(());
    }

    // Blame has not been loaded yet: compute HEAD blame on the fly, cache it, and show commit.
    let generation = {
        let (_, doc) = current!(editor);
        doc.blame_mut().begin_load()
    };

    let callback = async move {
        let result = tokio::task::spawn_blocking(move || {
            let info = providers.blame_file(&path, None, None, None, trust_full)?;
            let map = BlameLineMap::compute(&info.base_text, &doc_text);
            let details = match map
                .map_doc_line(cursor_line)
                .and_then(|base_line| info.line_commit(base_line))
            {
                Some((blame_line, commit)) => {
                    let details = providers.get_commit_details(
                        &path,
                        &commit.id,
                        Some(&blame_line.source_path),
                        Some(blame_line.orig_line),
                        trust_full,
                    )?;
                    Some(details)
                }
                None => None,
            };
            Ok::<_, anyhow::Error>((info, details))
        })
        .await;

        let call: job::Callback = Callback::EditorCompositor(Box::new(
            move |editor: &mut Editor, compositor: &mut Compositor| {
                let outcome = match result {
                    Ok(res) => res,
                    Err(join_err) => Err(anyhow::anyhow!("blame task failed: {join_err}")),
                };
                match outcome {
                    Ok((info, details)) => {
                        if let Some(doc) = editor.documents.get_mut(&doc_id) {
                            doc.blame_mut().set_result(generation, info);
                        }
                        match details {
                            Some(details) => {
                                let contents = format_commit_details_markdown(&details);
                                let markdown =
                                    ui::Markdown::new(contents, editor.syn_loader.clone());
                                let popup = Popup::new("blame-commit", markdown).auto_close(true);
                                compositor.replace_or_push("blame-commit", popup);
                            }
                            None => {
                                editor.set_status("Line is not committed yet");
                            }
                        }
                    }
                    Err(err) => {
                        if let Some(doc) = editor.documents.get_mut(&doc_id) {
                            doc.blame_mut().finish_load_error(generation);
                        }
                        editor.set_error(format!("Git blame failed: {err}"));
                    }
                }
            },
        ));
        Ok(call)
    };
    jobs.callback(callback);
    Ok(())
}

/// Annotates the parent revision of the commit that introduced the current cursor line,
/// pushing the current blame snapshot onto the forward history stack.
pub(crate) fn git_blame_parent(cx: &mut Context) {
    if let Err(err) = git_blame_parent_impl(cx.editor, cx.jobs) {
        cx.editor.set_error(err.to_string());
    }
}

pub(crate) fn git_blame_parent_impl(editor: &mut Editor, jobs: &mut Jobs) -> Result<()> {
    let (view_id, doc_id, path, parent_id, source_path, commit_id) = {
        let (view, doc) = current_ref!(editor);
        let Some(path) = doc.path().map(ToOwned::to_owned) else {
            bail!("Cannot run git blame on an unsaved buffer");
        };
        if doc.blame().info().is_none() {
            bail!("Blame is not active; enable it first with :blame");
        }
        let cursor_line = doc
            .selection(view.id)
            .primary()
            .cursor_line(doc.text().slice(..));
        let Some((_info, blame_line, commit)) =
            doc.blame()
                .resolve_line(doc.version(), doc.text(), cursor_line)
        else {
            bail!("Current line has no committed revision to step back from");
        };
        let Some(parent_id) = commit.parent_id else {
            bail!("Commit {} is a root commit (no parent)", commit.short_id);
        };
        (
            view.id,
            doc.id(),
            path,
            parent_id,
            blame_line.source_path,
            commit.id,
        )
    };

    if editor.tree.contains(view_id) {
        editor.tree.get_mut(view_id).show_blame = true;
    }

    spawn_blame_load(
        editor,
        jobs,
        doc_id,
        view_id,
        path,
        Some(parent_id),
        Some(source_path),
        Some(commit_id),
        true,
        false,
    );
    Ok(())
}

/// Steps forward to the next newer revision previously visited before `:blame-parent`.
pub(crate) fn git_blame_child(cx: &mut Context) {
    if let Err(err) = git_blame_child_impl(cx.editor) {
        cx.editor.set_error(err.to_string());
    }
}

pub(crate) fn git_blame_child_impl(editor: &mut Editor) -> Result<()> {
    let (view, doc) = current!(editor);
    if let Some(info) = doc.blame_mut().step_forward() {
        view.show_blame = true;
        if info.is_head {
            editor.set_status("Blame returned to HEAD");
        } else {
            editor.set_status(format!(
                "Blame returned to revision {} ({})",
                info.short_revision, info.repo_path
            ));
        }
    } else {
        editor.set_status("Already at newest blame revision");
    }
    Ok(())
}

/// Resets the blame annotation back to `HEAD` and clears the history stack.
pub(crate) fn git_blame_reset(cx: &mut Context) {
    if let Err(err) = git_blame_reset_impl(cx.editor, cx.jobs) {
        cx.editor.set_error(err.to_string());
    }
}

pub(crate) fn git_blame_reset_impl(editor: &mut Editor, jobs: &mut Jobs) -> Result<()> {
    let (view_id, doc_id, path) = {
        let (view, doc) = current_ref!(editor);
        let Some(path) = doc.path().map(ToOwned::to_owned) else {
            bail!("Cannot run git blame on an unsaved buffer");
        };
        (view.id, doc.id(), path)
    };

    if editor.tree.contains(view_id) {
        editor.tree.get_mut(view_id).show_blame = true;
    }

    spawn_blame_load(
        editor, jobs, doc_id, view_id, path, None, None, None, false, false,
    );
    Ok(())
}

fn backtick_fence_for(body: &str) -> String {
    let mut max_ticks = 2usize;
    let mut run = 0usize;
    for b in body.bytes() {
        if b == b'`' {
            run += 1;
            max_ticks = max_ticks.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat(max_ticks + 1)
}

/// Formats [`CommitDetails`] into Markdown for the `:blame-show` popup.
pub(crate) fn format_commit_details_markdown(details: &CommitDetails) -> String {
    let mut out = String::new();

    // Header line: short SHA, author, email, timestamp
    out.push_str(&format!(
        "**`{}`** · {} · **{}**",
        details.short_id, details.date, details.author
    ));
    if !details.author_email.is_empty() {
        out.push_str(&format!(" <{}>", details.author_email));
    }
    out.push('\n');

    if !details.parents.is_empty() {
        let parents: Vec<String> = details
            .parents
            .iter()
            .map(|p| format!("`{}`", &p[..p.len().min(8)]))
            .collect();
        let label = if parents.len() == 1 {
            "Parent"
        } else {
            "Parents"
        };
        out.push_str(&format!("{label}: {}", parents.join(", ")));
        if let Some(fp) = &details.file_path {
            out.push_str(&format!(" · File: `{fp}`"));
        }
        out.push('\n');
    } else if let Some(fp) = &details.file_path {
        out.push_str(&format!("Root commit · File: `{fp}`\n"));
    }

    // Commit message
    if !details.message.is_empty() {
        out.push('\n');
        out.push_str(&details.message);
        out.push('\n');
    }

    // Changed files summary
    if !details.files.is_empty() {
        let total_ins: usize = details.files.iter().map(|f| f.insertions).sum();
        let total_del: usize = details.files.iter().map(|f| f.deletions).sum();
        out.push_str(&format!(
            "\n---\n**Changed files ({}):** +{total_ins} / -{total_del}\n",
            details.files.len()
        ));
        for stat in details.files.iter().take(MAX_POPUP_FILES) {
            let (tag, path_display) = match &stat.status {
                CommitFileStatus::Added => ("A", format!("`{}`", stat.path)),
                CommitFileStatus::Modified => ("M", format!("`{}`", stat.path)),
                CommitFileStatus::Deleted => ("D", format!("`{}`", stat.path)),
                CommitFileStatus::Renamed { from } => ("R", format!("`{from}` → `{}`", stat.path)),
            };
            out.push_str(&format!(
                "- `{tag}` {path_display} (+{} / -{})\n",
                stat.insertions, stat.deletions
            ));
        }
        if details.files.len() > MAX_POPUP_FILES {
            out.push_str(&format!(
                "- ... and {} more files\n",
                details.files.len() - MAX_POPUP_FILES
            ));
        }
    }

    // Current file diff hunk(s)
    if let Some(diff) = &details.file_diff {
        let fence = backtick_fence_for(diff);
        out.push('\n');
        out.push_str(&fence);
        out.push_str("diff\n");
        out.push_str(diff);
        if !diff.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&fence);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use helix_vcs::CommitFileStat;

    #[test]
    fn commit_details_markdown_includes_header_message_stats_and_diff() {
        let details = CommitDetails {
            id: "1234567890abcdef1234567890abcdef12345678".into(),
            short_id: "12345678".into(),
            author: "Alexey".into(),
            author_email: "a@example.com".into(),
            date: "2025-11-04 12:00:00 +0100".into(),
            timestamp: 1_762_254_000,
            parents: vec!["abcdef1234567890abcdef1234567890abcdef12".into()],
            message: "Fix edge case\n\nDetailed explanation.".into(),
            files: vec![
                CommitFileStat {
                    path: "src/lib.rs".into(),
                    status: CommitFileStatus::Modified,
                    insertions: 3,
                    deletions: 1,
                },
                CommitFileStat {
                    path: "src/new.rs".into(),
                    status: CommitFileStatus::Renamed {
                        from: "src/old.rs".into(),
                    },
                    insertions: 1,
                    deletions: 1,
                },
            ],
            file_path: Some("src/lib.rs".into()),
            file_diff: Some("@@ -1,2 +1,4 @@\n-old\n+new\n".into()),
        };

        let md = format_commit_details_markdown(&details);
        assert!(md.contains("**`12345678`**"));
        assert!(md.contains("**Alexey** <a@example.com>"));
        assert!(md.contains("Parent: `abcdef12`"));
        assert!(md.contains("Fix edge case"));
        assert!(md.contains("Changed files (2):"));
        assert!(md.contains("`src/old.rs` → `src/new.rs`"));
        assert!(md.contains("```diff\n@@ -1,2 +1,4 @@"));
    }
}
