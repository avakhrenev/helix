use std::sync::Arc;

use helix_core::Rope;
use helix_vcs::{BlameCommit, BlameInfo, BlameLine, BlameLineMap};
use parking_lot::RwLock;

/// Full width of the blame gutter on normal viewports:
/// `YYYY-MM-DD ` (11) + `AuthorName ` (12) + `▏` (1) = 24 cells.
pub const BLAME_GUTTER_WIDTH_FULL: u16 = 24;
/// Compact width on narrower splits:
/// `YY-MM-DD ` (9) + `Author` (6) + `▏` (1) = 16 cells.
pub const BLAME_GUTTER_WIDTH_COMPACT: u16 = 16;

/// Returns the blame gutter width in columns for a view of `area_width`,
/// or `0` if the viewport is too narrow to render blame alongside code.
pub fn blame_gutter_width_for_area(area_width: u16) -> u16 {
    if area_width >= 72 {
        BLAME_GUTTER_WIDTH_FULL
    } else if area_width >= 52 {
        BLAME_GUTTER_WIDTH_COMPACT
    } else {
        0
    }
}

/// Per-document blame state, revision history stack (`:blame-parent` / `:blame-child`),
/// and lazily cached line mapping for unsaved/edited buffers.
#[derive(Debug, Default)]
pub struct DocumentBlame {
    current: Option<Arc<BlameInfo>>,
    loading: bool,
    generation: u64,
    /// Newer blame snapshots pushed when stepping back via `:blame-parent`.
    forward_stack: Vec<Arc<BlameInfo>>,
    /// Cached `BlameLineMap` keyed by `(doc_version, blame_revision)`.
    cached_map: RwLock<Option<(i32, String, Arc<BlameLineMap>)>>,
}

impl DocumentBlame {
    pub fn info(&self) -> Option<&Arc<BlameInfo>> {
        self.current.as_ref()
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn can_step_forward(&self) -> bool {
        !self.forward_stack.is_empty()
    }

    /// Marks blame as loading and returns a fresh generation token so stale
    /// background results can be ignored.
    pub fn begin_load(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.loading = true;
        self.generation
    }

    /// Clears the loading flag if the generation matches (e.g. on error).
    pub fn finish_load_error(&mut self, generation: u64) {
        if self.generation == generation {
            self.loading = false;
        }
    }

    /// Stores a freshly loaded blame snapshot (e.g. initial `HEAD` blame or reset),
    /// clearing the forward history stack.
    pub fn set_result(&mut self, generation: u64, info: BlameInfo) -> bool {
        if self.generation != generation {
            return false;
        }
        self.loading = false;
        self.forward_stack.clear();
        self.current = Some(Arc::new(info));
        *self.cached_map.write() = None;
        true
    }

    /// Stores a parent-revision blame snapshot, pushing the previous snapshot onto
    /// `forward_stack` so `:blame-child` can return to it.
    pub fn push_parent_result(&mut self, generation: u64, info: BlameInfo) -> bool {
        if self.generation != generation {
            return false;
        }
        self.loading = false;
        if let Some(prev) = self.current.take() {
            self.forward_stack.push(prev);
        }
        self.current = Some(Arc::new(info));
        *self.cached_map.write() = None;
        true
    }

    /// Steps forward to the previously visited child revision, returning it if available.
    pub fn step_forward(&mut self) -> Option<Arc<BlameInfo>> {
        let next = self.forward_stack.pop()?;
        self.generation = self.generation.wrapping_add(1);
        self.loading = false;
        self.current = Some(next.clone());
        *self.cached_map.write() = None;
        Some(next)
    }

    /// Clears all cached blame state.
    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.loading = false;
        self.current = None;
        self.forward_stack.clear();
        *self.cached_map.write() = None;
    }

    /// Returns a cached [`BlameLineMap`] mapping `current_text` (at `doc_version`)
    /// onto the active [`BlameInfo::lines`].
    pub fn line_map(&self, doc_version: i32, current_text: &Rope) -> Option<Arc<BlameLineMap>> {
        let info = self.current.as_ref()?;
        {
            let guard = self.cached_map.read();
            if let Some((ver, rev, map)) = guard.as_ref() {
                if *ver == doc_version && *rev == info.revision {
                    return Some(Arc::clone(map));
                }
            }
        }

        let computed = Arc::new(BlameLineMap::compute(&info.base_text, current_text));
        let mut guard = self.cached_map.write();
        *guard = Some((doc_version, info.revision.clone(), Arc::clone(&computed)));
        Some(computed)
    }

    /// Resolves a 0-indexed document line to its `(BlameLine, BlameCommit)` pair,
    /// returning `None` if blame is unavailable or the line is uncommitted/modified.
    pub fn resolve_line(
        &self,
        doc_version: i32,
        current_text: &Rope,
        doc_line: usize,
    ) -> Option<(Arc<BlameInfo>, BlameLine, BlameCommit)> {
        let info = Arc::clone(self.current.as_ref()?);
        let map = self.line_map(doc_version, current_text)?;
        let base_line = map.map_doc_line(doc_line)?;
        let (line, commit) = {
            let (l, c) = info.line_commit(base_line)?;
            (l.clone(), c.clone())
        };
        Some((info, line, commit))
    }
}
