use gpui::{
    actions, div, fill, font, point, prelude::*, px, relative, rgb, rgba, size, App, Bounds,
    ClipboardItem, Context, CursorStyle, DispatchPhase, Element, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, FocusHandle, Focusable, GlobalElementId, InspectorElementId,
    KeyDownEvent, LayoutId, ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PaintQuad, Pixels, Point, ScrollWheelEvent, ShapedLine, SharedString, Style,
    TextRun, UTF16Selection, Window,
};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::field::{Edit, Field};
use crate::lsp::{parse_completions, CompItem, Lsp};
use crate::syntax::Highlighter;
use crate::theme::*;
use crate::{ICON_FONT, IC_COMMENT};

#[derive(Clone)]
struct Snapshot {
    content: String,
    cursor: usize,
}

actions!(
    editor,
    [
        Backspace,
        Delete,
        MoveLeft,
        MoveRight,
        MoveUp,
        MoveDown,
        Home,
        End,
        Newline,
        Indent,
        Save,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectHome,
        SelectEnd,
        SelectAll,
        Copy,
        Paste,
        Cut,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        Undo,
        Redo,
        DeleteLine,
        MoveLineUp,
        MoveLineDown,
        CompTrigger,
        CompDismiss,
        GotoDef,
        SearchOpen,
        DeleteWordLeft,
        DeleteWordRight,
        EnableEdit,
        DupLine,
        ToggleComment
    ]
);

/// Emitted when the gutter's "+" is used: comment on lines `line..=end`
/// (1-based, inclusive).
pub struct CommentRequest {
    pub line: usize,
    pub end: usize,
}

/// Emitted when the editor wants the workspace to open a file at a position
/// (e.g. go-to-definition). The workspace handles opening + cursor placement.
pub struct OpenLocation {
    pub path: PathBuf,
    pub line: usize, // 1-based
    pub col: usize,  // 1-based
}

impl gpui::EventEmitter<OpenLocation> for Editor {}
impl gpui::EventEmitter<CommentRequest> for Editor {}

/// Emitted when the user clicks the read-only hint to switch to edit mode.
/// The workspace flips read-only for all editors (same as the bottom-bar pill).
pub struct ToggleReadOnly;
impl gpui::EventEmitter<ToggleReadOnly> for Editor {}

const FONT: &str = "Menlo";
const FONT_SIZE: f32 = 13.0;
const LINE_HEIGHT: f32 = 20.0;

/// One visual (on-screen) row after soft-wrap. `start`/`end` are absolute byte
/// offsets into `content` (end exclusive, never past the logical line's newline);
/// `row` is the logical line it belongs to; `first` marks a logical line's first
/// visual row (the only one that shows a gutter number).
#[derive(Clone)]
struct VLine {
    start: usize,
    end: usize,
    row: usize,
    first: bool,
}

/// Break every logical line of `content` into visual rows of at most `cols`
/// columns, preferring to break after a space (soft word-wrap). Monospace, so a
/// column is one char. `starts` are the logical line start offsets.
/// Clamp a cached byte span to the current content *and* to char boundaries.
/// The vline cache can lag an edit by a frame, so its offsets may land mid-char
/// (any multi-byte char — an em dash, an emoji) and slicing there panics.
fn clamp_span(content: &str, a: usize, b: usize) -> (usize, usize) {
    let floor = |mut i: usize| {
        i = i.min(content.len());
        while i > 0 && !content.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    let (a, b) = (floor(a), floor(b));
    (a, b.max(a))
}

fn wrap_lines(content: &str, starts: &[usize], cols: usize) -> Vec<VLine> {
    let cols = cols.max(1);
    let mut out = Vec::new();
    for (row, &ls) in starts.iter().enumerate() {
        let le = if row + 1 < starts.len() {
            starts[row + 1] - 1
        } else {
            content.len()
        };
        let line = &content[ls..le];
        if line.is_empty() {
            out.push(VLine {
                start: ls,
                end: ls,
                row,
                first: true,
            });
            continue;
        }
        // (absolute byte offset, is-breakable-space) for each char
        let chars: Vec<(usize, bool)> = line
            .char_indices()
            .map(|(b, c)| (ls + b, c == ' ' || c == '\t'))
            .collect();
        let n = chars.len();
        let mut i = 0; // char index into this line
        let mut first = true;
        let mut segs = 0usize;
        while i < n {
            let seg_start = chars[i].0;
            if n - i <= cols {
                out.push(VLine {
                    start: seg_start,
                    end: le,
                    row,
                    first,
                });
                break;
            }
            if segs >= 4000 {
                // pathological (minified) line: stop wrapping after one more capped
                // row so we never shape a giant segment; the rest stays hidden
                let cut = (i + cols).min(n);
                let end_abs = if cut < n { chars[cut].0 } else { le };
                out.push(VLine {
                    start: seg_start,
                    end: end_abs,
                    row,
                    first,
                });
                break;
            }
            let hard = (i + cols).min(n);
            // last space in (i, hard) → break after it; else hard-break
            let mut brk = None;
            let mut j = hard - 1;
            while j > i {
                if chars[j].1 {
                    brk = Some(j);
                    break;
                }
                j -= 1;
            }
            let next = match brk {
                Some(s) => s + 1, // keep the space on this row, start next after it
                None => hard,
            };
            let end_abs = if next < n { chars[next].0 } else { le };
            out.push(VLine {
                start: seg_start,
                end: end_abs,
                row,
                first,
            });
            i = next;
            first = false;
            segs += 1;
        }
    }
    if out.is_empty() {
        out.push(VLine {
            start: 0,
            end: 0,
            row: 0,
            first: true,
        });
    }
    out
}
const GUTTER_PAD: f32 = 16.0; // px between gutter numbers and code

pub struct Editor {
    pub focus_handle: FocusHandle,
    pub path: Option<PathBuf>,
    content: String,
    /// cursor/selection as byte offsets into `content`; cursor is `end` (or `start` if reversed)
    selected_range: Range<usize>,
    selection_reversed: bool,
    /// per-line syntect runs: (byte_len, 0xRRGGBB)
    styles: Vec<Vec<(usize, u32)>>,
    scroll_y: Pixels,
    scroll_x: Pixels,
    // soft-wrap visual layout, rebuilt each prepaint; drives scroll bounds,
    // cursor/click mapping, and vertical movement
    vlines: Vec<VLine>,
    wrap_cols: usize, // columns the last layout wrapped at (for off-render reflow)
    /// A jump waiting for a layout, as `(start, end, room below)`. The scroll
    /// is computed with the wrap the editor knows, but a tab that has never
    /// painted doesn't know its width yet, so it is redone once the real one
    /// exists — which is what makes a jump into a freshly opened file land on
    /// the line rather than near it.
    pending_scroll: Option<(usize, usize, f32)>,
    hl: Highlighter,
    dirty: bool,
    read_only: bool, // when true, all edits are blocked (nav/select/copy still work)
    ro_hint: bool,   // briefly show a "read-only" hint at the cursor on a blocked edit
    ro_hint_gen: u64,
    blink_on: bool,
    blink_epoch: usize,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
    typing_run: bool,
    /// true while a left-drag text selection is in progress
    selecting: bool,

    // last-seen on-disk mtime, to detect external edits (another tool changing
    // the file while it's open here) and reload instead of showing stale content
    disk_mtime: Option<SystemTime>,
    // the file changed on disk while we had unsaved edits → show the reload prompt
    conflict: bool,

    // layout cache (filled during paint) for mouse mapping
    last_bounds: Option<Bounds<Pixels>>,
    last_char_width: Pixels,
    last_gutter_width: Pixels,
    /// 1-based inclusive line spans carrying a review comment. A span gets one
    /// icon and a bar down its side, rather than an icon per line.
    pub comment_spans: Vec<(usize, usize)>,
    /// Gutter row the pointer is over (drives the "+" affordance).
    pub gutter_hover: Option<usize>,
    /// In-flight drag from the "+": `(anchor line, current line)`, 1-based.
    pub gutter_drag: Option<(usize, usize)>,
    /// Span whose comment box is open but not yet saved — drawn like a real span
    /// so the bar doesn't vanish the moment the mouse is released.
    pub pending_span: Option<(usize, usize)>,
    /// The code-tour stop standing here, 1-based inclusive. The workspace sets
    /// it as you step; the editor washes those lines and bars the gutter, so a
    /// jump lands on something you can see rather than a cursor in a wall of
    /// text.
    pub tour_span: Option<(usize, usize)>,
    /// Blocks of empty space inserted *after* a logical line: `(line, height)`.
    /// The workspace parks review-comment UI and the tour card in them, and the
    /// text below moves down instead of being covered (GitHub-style inline
    /// forms). Line 0 is the space above the file's first line, which is where
    /// a card that belongs over its lines rather than under them goes.
    pub inline_gaps: Vec<(usize, f32)>,

    // LSP
    lsp: Option<Arc<Lsp>>,
    uri: String,
    version: i64,
    comp: Vec<CompItem>,
    comp_sel: usize,
    comp_open: bool,
    hover: Option<(String, f32, f32)>, // (text, x, y)
    hover_gen: u64,
    link: Option<Range<usize>>, // token shown as a cmd-clickable link
    /// Where the pointer last was over the text, so pressing ⌘ without
    /// moving the mouse can still show what a click would open.
    last_mouse: Option<Point<Pixels>>,

    // in-file search (cmd+f)
    search_open: bool,
    search_focus: FocusHandle,
    search_query: Field,
    search_matches: Vec<Range<usize>>,
    search_idx: usize,
    hl_gen: u64,
    // content changed since the last didChange we sent the language server
    lsp_dirty: bool,
    // generation counter for the debounced LSP sync
    sync_gen: u64,
}

impl Editor {
    pub fn new(lsp: Option<Arc<Lsp>>, cx: &mut Context<Self>) -> Self {
        Self {
            lsp,
            uri: String::new(),
            version: 0,
            comp: Vec::new(),
            comp_sel: 0,
            comp_open: false,
            hover: None,
            hover_gen: 0,
            link: None,
            last_mouse: None,
            search_open: false,
            search_focus: cx.focus_handle(),
            search_query: Field::default(),
            search_matches: Vec::new(),
            search_idx: 0,
            hl_gen: 0,
            lsp_dirty: false,
            sync_gen: 0,
            focus_handle: cx.focus_handle(),
            path: None,
            content: String::new(),
            selected_range: 0..0,
            selection_reversed: false,
            styles: Vec::new(),
            scroll_y: px(0.),
            scroll_x: px(0.),
            vlines: Vec::new(),
            wrap_cols: 80,
            pending_scroll: None,
            hl: Highlighter::new(),
            dirty: false,
            read_only: true, // read-only by default; the workspace sets it per editor
            ro_hint: false,
            ro_hint_gen: 0,
            blink_on: true,
            blink_epoch: 0,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            typing_run: false,
            selecting: false,
            disk_mtime: None,
            conflict: false,
            last_bounds: None,
            last_char_width: px(8.),
            last_gutter_width: px(56.),
            comment_spans: Vec::new(),
            tour_span: None,
            gutter_hover: None,
            gutter_drag: None,
            pending_span: None,
            inline_gaps: Vec::new(),
        }
    }

    pub fn load(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let content = std::fs::read_to_string(&path).unwrap_or_default();
        self.styles = highlight_guarded(&self.hl, &content, &path);
        // close the previously-open document on the server
        if let Some(lsp) = &self.lsp {
            if !self.uri.is_empty() {
                lsp.did_close(&self.uri);
            }
        }
        self.uri = format!("file://{}", path.display());
        self.version = 1;
        if let Some(lsp) = &self.lsp {
            lsp.did_open(&self.uri, lang_id(&path), self.version, &content);
        }
        self.content = content;
        self.reflow(); // the old file's wrap layout is not this file's
        self.path = Some(path);
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.selecting = false;
        self.scroll_y = px(0.);
        self.scroll_x = px(0.);
        self.dirty = false;
        self.comp_open = false;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.typing_run = false;
        self.disk_mtime = self.path.as_deref().and_then(file_mtime);
        self.restart_blink(cx);
        cx.notify();
    }

    pub fn save(&mut self, cx: &mut Context<Self>) {
        // Only write when there are unsaved edits. Saving a clean buffer would
        // rewrite the file with our in-memory copy — which clobbers any change
        // another tool (e.g. Claude Code) made on disk while it was open here.
        if !self.dirty {
            return;
        }
        if let Some(path) = &self.path {
            if std::fs::write(path, &self.content).is_ok() {
                self.dirty = false;
                self.conflict = false; // our version is now on disk
                self.disk_mtime = file_mtime(path);
                cx.notify();
            }
        }
    }

    /// Replace the buffer with `content` and resync highlighting + the LSP.
    fn reload_from(
        &mut self,
        content: String,
        disk: Option<SystemTime>,
        path: &Path,
        cx: &mut Context<Self>,
    ) {
        self.content = content;
        self.styles = highlight_guarded(&self.hl, &self.content, path);
        // keep the cursor in range; drop selection/undo from the old contents
        let caret = self.cursor_offset().min(self.content.len());
        self.selected_range = caret..caret;
        self.selection_reversed = false;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.dirty = false;
        self.conflict = false;
        self.disk_mtime = disk;
        if let Some(lsp) = &self.lsp {
            if !self.uri.is_empty() {
                self.version += 1;
                lsp.did_change(&self.uri, self.version, &self.content);
            }
        }
        cx.notify();
    }

    /// React to an on-disk change. With no unsaved edits, reload silently; with
    /// unsaved edits, raise a conflict so the user can choose (see the banner).
    pub fn reload_if_changed(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let Some(disk) = file_mtime(&path) else {
            return;
        };
        if Some(disk) == self.disk_mtime {
            return; // unchanged since we last read it
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            return;
        };
        if content == self.content {
            self.disk_mtime = Some(disk); // mtime moved but bytes are identical
            return;
        }
        if self.dirty {
            // external change collides with unsaved local edits → ask the user
            if !self.conflict {
                self.conflict = true;
                cx.notify();
            }
            return;
        }
        self.reload_from(content, Some(disk), &path, cx);
    }

    /// Conflict resolution: discard local edits and take the on-disk version.
    pub fn force_reload(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let Ok(content) = std::fs::read_to_string(&path) else {
            return;
        };
        let disk = file_mtime(&path);
        self.reload_from(content, disk, &path, cx);
    }

    /// Conflict resolution: keep local edits; stop flagging (a later save will
    /// overwrite the on-disk version).
    pub fn keep_local(&mut self, cx: &mut Context<Self>) {
        self.disk_mtime = self.path.as_deref().and_then(file_mtime);
        self.conflict = false;
        cx.notify();
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn set_read_only(&mut self, ro: bool) {
        self.read_only = ro;
        if !ro {
            self.ro_hint = false;
        }
    }

    /// Replace the buffer with plain log text (no highlight/LSP/undo). Used by
    /// the read-only Run console so its output is selectable/copyable. Tails to
    /// the bottom unless the user scrolled up to read.
    /// Current buffer text (used by the merge editor to write the result).
    pub fn text(&self) -> String {
        self.content.clone()
    }

    /// Put a document in this editor that didn't come from a file — a fetched
    /// pull-request body, say. Unlike `set_log` it starts at the top and drops
    /// the old selection, because it is something to read rather than a tail
    /// you were already following.
    pub fn set_document(&mut self, text: String, cx: &mut Context<Self>) {
        self.content = text;
        self.reflow();
        self.styles = Vec::new();
        self.selected_range = 0..0;
        self.scroll_y = px(0.);
        cx.notify();
    }

    pub fn set_log(&mut self, text: String, cx: &mut Context<Self>) {
        if self.content == text {
            return;
        }
        let vh = self
            .last_bounds
            .map(|b| f32::from(b.size.height))
            .unwrap_or(400.);
        // stick to bottom only if already near it (so scrolling up to read holds)
        let old_max = (self.line_count() as f32 * LINE_HEIGHT - vh).max(0.0);
        let stick = f32::from(self.scroll_y) >= old_max - LINE_HEIGHT * 2.0;
        self.content = text;
        self.reflow();
        self.styles = Vec::new();
        self.selected_range = self.selected_range.start.min(self.content.len())
            ..self.selected_range.end.min(self.content.len());
        if stick {
            let max = (self.line_count() as f32 * LINE_HEIGHT - vh).max(0.0);
            self.scroll_y = px(max);
        }
        cx.notify();
    }

    /// Flash a "read-only" hint at the cursor (when a blocked edit is attempted).
    fn show_ro_hint(&mut self, cx: &mut Context<Self>) {
        self.ro_hint = true;
        self.ro_hint_gen = self.ro_hint_gen.wrapping_add(1);
        let gen = self.ro_hint_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1600))
                .await;
            this.update(cx, |this, cx| {
                if this.ro_hint_gen == gen {
                    this.ro_hint = false;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The visual row a gap recorded against logical line `line` sits above:
    /// the first row of the line after it, so a wrapped line keeps its gap
    /// under all of its rows. Line 0 is the top of the file.
    fn gap_vi(&self, line: usize) -> usize {
        let starts = self.line_starts();
        match starts.get(line) {
            Some(off) => self.voffset(*off),
            None => self.vlines.len(),
        }
    }

    /// Pixels of inserted gap sitting above visual row `vi`.
    fn gap_above(&self, vi: usize) -> f32 {
        self.inline_gaps
            .iter()
            .filter(|(line, _)| self.gap_vi(*line) <= vi)
            .map(|(_, h)| *h)
            .sum()
    }

    fn gap_total(&self) -> f32 {
        self.inline_gaps.iter().map(|(_, h)| *h).sum()
    }

    /// Window-space rect of a logical line's first visual row: `(x, y, w, h)`,
    /// with `x` past the gutter. `None` when the line is scrolled out of view or
    /// the editor hasn't painted yet — callers then fall back to a centred UI.
    /// Lets the workspace park an inline widget (a review-comment box, a note)
    /// against a line even though the editor paints its own text.
    pub fn line_screen_rect(&self, line1: usize) -> Option<(f32, f32, f32, f32)> {
        let bounds = self.last_bounds?;
        let (x, y, w) = self.line_point(line1)?;
        let (top, bottom) = (f32::from(bounds.top()), f32::from(bounds.bottom()));
        if y < top - LINE_HEIGHT || y > bottom - LINE_HEIGHT {
            return None; // off-screen (or so close to the edge there's no room)
        }
        Some((x, y, w, LINE_HEIGHT))
    }

    /// Window-space `(x, y, width)` of a logical line's first visual row, with
    /// no check that it is anywhere near the window.
    fn line_point(&self, line1: usize) -> Option<(f32, f32, f32)> {
        let bounds = self.last_bounds?;
        let starts = self.line_starts();
        let off = *starts.get(line1.saturating_sub(1))?;
        let vi = self.voffset(off);
        let y = f32::from(bounds.top()) + (vi as f32) * LINE_HEIGHT + self.gap_above(vi)
            - f32::from(self.scroll_y);
        let x = f32::from(bounds.left()) + f32::from(self.last_gutter_width);
        let w = (f32::from(bounds.size.width) - f32::from(self.last_gutter_width) - 8.0).max(120.0);
        Some((x, y, w))
    }

    /// Window-space `(x, y, width)` of the top of the `h`-pixel gap inserted
    /// above logical line `line1`, for a widget that is drawn in it. `None`
    /// once that top edge leaves the pane: the widget is painted over the
    /// window rather than clipped by the editor, so it goes away instead of
    /// spilling over the tab bar.
    pub fn gap_screen_rect(&self, line1: usize, h: f32) -> Option<(f32, f32, f32)> {
        let bounds = self.last_bounds?;
        let (x, y, w) = self.line_point(line1)?;
        let y = y - h;
        let (top, bottom) = (f32::from(bounds.top()), f32::from(bounds.bottom()));
        if y < top || y > bottom - LINE_HEIGHT {
            return None;
        }
        Some((x, y, w))
    }

    /// Where inline notes should start: just past the longest line currently on
    /// screen, so they sit next to the code instead of hugging the window edge.
    /// `None` before the first paint.
    pub fn notes_anchor_x(&self) -> Option<f32> {
        let b = self.last_bounds?;
        let cw = f32::from(self.last_char_width).max(1.0);
        let first = (f32::from(self.scroll_y) / LINE_HEIGHT).floor().max(0.) as usize;
        let visible = (f32::from(b.size.height) / LINE_HEIGHT).ceil() as usize + 2;
        let last = (first + visible).min(self.vlines.len());
        let longest = self.vlines[first.min(self.vlines.len())..last]
            .iter()
            .map(|v| {
                let (a, b) = clamp_span(&self.content, v.start, v.end);
                self.content[a..b].chars().count()
            })
            .max()
            .unwrap_or(0);
        let x =
            f32::from(b.left()) + f32::from(self.last_gutter_width) + longest as f32 * cw + 16.0;
        // keep room for a readable chip even when a line runs long
        Some(
            x.min(f32::from(b.right()) - 180.0)
                .max(f32::from(b.left()) + f32::from(self.last_gutter_width)),
        )
    }

    /// 1-based inclusive line span the caret or selection covers — what a review
    /// comment attaches to.
    pub fn selected_lines(&self) -> (usize, usize) {
        let rows = self.selected_rows();
        (rows.start + 1, rows.end)
    }

    /// The text of lines `a..=b` (1-based), for a comment's quoted snippet.
    pub fn lines_text(&self, a: usize, b: usize) -> String {
        self.content
            .split('\n')
            .skip(a.saturating_sub(1))
            .take(b.saturating_sub(a) + 1)
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn cursor_line(&self) -> usize {
        self.offset_to_pos(self.cursor_offset()).0 + 1
    }

    fn rehighlight(&mut self) {
        if let Some(path) = &self.path {
            self.styles = highlight_guarded(&self.hl, &self.content, path);
        }
    }

    /// Re-highlight after a short idle, coalescing bursts of typing into one
    /// pass (full-file syntect highlighting is too heavy to run per keystroke).
    fn schedule_rehighlight(&mut self, cx: &mut Context<Self>) {
        self.hl_gen += 1;
        let gen = self.hl_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(60))
                .await;
            this.update(cx, |this, cx| {
                if this.hl_gen == gen {
                    this.rehighlight();
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    // ── line/offset helpers ────────────────────────────────────────────────

    /// Byte offset of the start of each line (len = line count).
    fn line_starts(&self) -> Vec<usize> {
        let mut starts = vec![0usize];
        for (i, b) in self.content.bytes().enumerate() {
            if b == b'\n' {
                starts.push(i + 1);
            }
        }
        starts
    }

    fn line_count(&self) -> usize {
        self.content.bytes().filter(|b| *b == b'\n').count() + 1
    }

    /// (row, byte offset within line) for a global byte offset.
    fn offset_to_pos(&self, offset: usize) -> (usize, usize) {
        let starts = self.line_starts();
        let mut row = 0;
        for (i, &s) in starts.iter().enumerate() {
            if s > offset {
                break;
            }
            row = i;
        }
        (row, offset - starts[row])
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn visual_count(&self) -> usize {
        self.vlines.len().max(1)
    }

    /// Rebuild the wrap cache from the current content (call after any edit so
    /// off-render offset/click/movement mapping never indexes stale ranges).
    fn reflow(&mut self) {
        self.vlines = wrap_lines(&self.content, &self.line_starts(), self.wrap_cols.max(1));
    }

    /// Index of the visual row containing byte offset `off`.
    fn voffset(&self, off: usize) -> usize {
        let off = off.min(self.content.len());
        for (vi, v) in self.vlines.iter().enumerate() {
            if off <= v.end {
                return vi;
            }
        }
        self.vlines.len().saturating_sub(1)
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let o = offset.min(self.content.len());
        self.selected_range = o..o;
        self.typing_run = false;
        self.comp_open = false;
        self.restart_blink(cx);
        cx.notify();
    }

    /// Does this file hold `word` as a whole identifier? The tour card asks
    /// before it draws an inline-code span as a link: a link that goes
    /// nowhere is worse than the plain text it replaced.
    pub fn has_word(&self, word: &str) -> bool {
        is_word_token(word) && first_word(&self.content, word, 0).is_some()
    }

    /// Select the occurrence of `word` closest to line `near` (1-based), which
    /// lights up every other occurrence through the editor's own same-word
    /// marks. Answers false when the file doesn't have the word, so the caller
    /// can say so instead of looking broken.
    ///
    /// The view only moves when the word is off screen. A card is usually
    /// sitting above the code being read from, and scrolling it away to show
    /// a line that was already there is the one thing this must not do.
    pub fn mark_word(&mut self, word: &str, near: usize, cx: &mut Context<Self>) -> bool {
        if !is_word_token(word) {
            return false;
        }
        let hits = word_occurrences(&self.content, word);
        let starts = self.line_starts();
        let line_of = |off: usize| starts.partition_point(|s| *s <= off);
        let Some(hit) = hits
            .into_iter()
            .min_by_key(|h| line_of(h.start).abs_diff(near.max(1)))
        else {
            return false;
        };
        self.selected_range = hit.clone();
        self.selection_reversed = false;
        self.typing_run = false;
        self.comp_open = false;
        if self.vlines.last().map(|v| v.end) != Some(self.content.len()) {
            self.reflow();
        }
        let vi = self.voffset(hit.start);
        let y = vi as f32 * LINE_HEIGHT + self.gap_above(vi) - f32::from(self.scroll_y);
        let vh = self
            .last_bounds
            .map(|b| f32::from(b.size.height))
            .unwrap_or(600.);
        if y < 0.0 || y > vh - LINE_HEIGHT {
            let top = vi as f32 * LINE_HEIGHT + self.gap_above(vi);
            self.scroll_y = px((top - vh / 2.0).max(0.));
        }
        self.restart_blink(cx);
        cx.notify();
        true
    }

    /// Bring `line1..=end1` into view with `room` pixels free above it, where
    /// the editor has parted the file for the tour's card. Centring the span
    /// alone would push the card, and with it the step's own text, off the top
    /// of the window. The caret goes to the start of the span, as `goto` does.
    pub fn reveal_span(&mut self, line1: usize, end1: usize, room: f32, cx: &mut Context<Self>) {
        if self.vlines.last().map(|v| v.end) != Some(self.content.len()) {
            self.reflow();
        }
        let starts = self.line_starts();
        if starts.is_empty() {
            return;
        }
        let at = |l: usize| starts[l.saturating_sub(1).min(starts.len() - 1)];
        let (a, b) = (at(line1), at(end1.max(line1)));
        self.move_to(a, cx);
        self.pending_scroll = Some((a, b, room));
        self.scroll_y = px(self.scroll_for(a, b, room));
        cx.notify();
    }

    /// Where the scroll has to be for `a..=b` plus the `room` above it to sit
    /// in the window: centred when the whole block fits, and otherwise with the
    /// room itself near the top, so the card is what you land on and the code
    /// runs on below it.
    fn scroll_for(&self, a: usize, b: usize, room: f32) -> f32 {
        let vh = self
            .last_bounds
            .map(|f| f32::from(f.size.height))
            .unwrap_or(600.);
        // `top` is where the room starts, since the gap is inserted above `a`,
        // and `bottom` is the end of line `b` with that gap counted in
        let top = self.voffset(a) as f32 * LINE_HEIGHT;
        let bottom = (self.voffset(b) + 1) as f32 * LINE_HEIGHT + room;
        let block = (bottom - top).max(LINE_HEIGHT);
        let target = if block <= vh {
            top - (vh - block) / 2.0
        } else {
            top - LINE_HEIGHT * 2.0
        };
        target.max(0.)
    }

    pub fn goto(&mut self, line1: usize, col1: usize, cx: &mut Context<Self>) {
        // the scroll is computed from the wrap layout, so it has to be this
        // content's. A jump straight after a load, or after an edit that
        // hasn't been painted yet, would otherwise scroll by the old one.
        if self.vlines.last().map(|v| v.end) != Some(self.content.len()) {
            self.reflow();
        }
        let starts = self.line_starts();
        if starts.is_empty() {
            return;
        }
        let row = line1.saturating_sub(1).min(starts.len() - 1);
        let line_start = starts[row];
        let line_end = if row + 1 < starts.len() {
            starts[row + 1] - 1
        } else {
            self.content.len()
        };
        let off = (line_start + col1.saturating_sub(1)).min(line_end);
        self.move_to(off, cx);
        self.pending_scroll = Some((off, off, 0.0));
        self.scroll_y = px(self.scroll_for(off, off, 0.0));
        let _ = row;
        cx.notify();
    }

    /// Make the cursor solid now, then resume blinking on a fresh ~530ms cycle.
    /// Bumping the epoch retires any previously-running blink loop.
    fn restart_blink(&mut self, cx: &mut Context<Self>) {
        self.blink_on = true;
        self.blink_epoch += 1;
        let epoch = self.blink_epoch;
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(530))
                .await;
            let keep_going = this
                .update(cx, |this, cx| {
                    if this.blink_epoch != epoch {
                        return false;
                    }
                    this.blink_on = !this.blink_on;
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !keep_going {
                break;
            }
        })
        .detach();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = offset.min(self.content.len());
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        self.restart_blink(cx);
        cx.notify();
    }

    /// Byte offset one *visual* row up/down from the cursor, keeping the column.
    fn vertical_target(&self, dir: i32) -> Option<usize> {
        if self.vlines.is_empty() {
            return None;
        }
        let off = self.cursor_offset();
        let vi = self.voffset(off);
        let col = off.saturating_sub(self.vlines[vi].start); // byte column in this visual row
        let ti = vi as i32 + dir;
        if ti < 0 || ti as usize >= self.vlines.len() {
            return None;
        }
        let t = &self.vlines[ti as usize];
        // clamp: the cache can lag a content shrink by a frame
        let (start, end) = clamp_span(&self.content, t.start, t.end);
        if start >= end {
            return Some(start);
        }
        let seg_len = end - start;
        // land on a char boundary within the target row
        let seg = &self.content[start..end];
        let byte = seg
            .char_indices()
            .map(|(b, _)| b)
            .chain(std::iter::once(seg_len))
            .find(|&b| b >= col.min(seg_len))
            .unwrap_or(seg_len);
        Some(start + byte)
    }

    fn prev_boundary(&self, offset: usize) -> usize {
        self.content[..offset]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content[offset..]
            .char_indices()
            .nth(1)
            .map(|(i, _)| offset + i)
            .unwrap_or(self.content.len())
    }

    fn is_word(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    /// Word boundary to the left: skip whitespace, then a run of same-class chars.
    fn prev_word(&self, offset: usize) -> usize {
        let mut i = offset;
        let prev = |i: usize| self.content[..i].char_indices().next_back();
        while let Some((st, c)) = prev(i) {
            if c.is_whitespace() {
                i = st
            } else {
                break;
            }
        }
        if let Some((_, c0)) = prev(i) {
            let w = Self::is_word(c0);
            while let Some((st, c)) = prev(i) {
                if !c.is_whitespace() && Self::is_word(c) == w {
                    i = st
                } else {
                    break;
                }
            }
        }
        i
    }

    /// Word boundary to the right.
    fn next_word(&self, offset: usize) -> usize {
        let mut i = offset;
        let cur = |i: usize| {
            self.content[i..]
                .chars()
                .next()
                .map(|c| (c, i + c.len_utf8()))
        };
        while let Some((c, nx)) = cur(i) {
            if c.is_whitespace() {
                i = nx
            } else {
                break;
            }
        }
        if let Some((c0, _)) = cur(i) {
            let w = Self::is_word(c0);
            while let Some((c, nx)) = cur(i) {
                if !c.is_whitespace() && Self::is_word(c) == w {
                    i = nx
                } else {
                    break;
                }
            }
        }
        i
    }

    // ── action handlers (bound to keys in main) ─────────────────────────────

    fn act_backspace(&mut self, _: &Backspace, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("backspace", w, cx);
    }
    fn act_delete(&mut self, _: &Delete, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("delete", w, cx);
    }
    fn act_left(&mut self, _: &MoveLeft, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("left", w, cx);
    }
    fn act_right(&mut self, _: &MoveRight, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("right", w, cx);
    }
    fn act_up(&mut self, _: &MoveUp, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("up", w, cx);
    }
    fn act_down(&mut self, _: &MoveDown, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("down", w, cx);
    }
    fn act_home(&mut self, _: &Home, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("home", w, cx);
    }
    fn act_end(&mut self, _: &End, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("end", w, cx);
    }
    fn act_newline(&mut self, _: &Newline, w: &mut Window, cx: &mut Context<Self>) {
        // in read-only: first Enter shows the hint; a second Enter (while the hint
        // is still visible) enables edit mode — so you don't flip in by accident
        if self.read_only {
            if self.ro_hint {
                cx.emit(ToggleReadOnly);
            } else {
                self.show_ro_hint(cx);
            }
            return;
        }
        self.on_key("enter", w, cx);
    }
    /// ⌘⏎ from a read-only editor asks the workspace to switch to edit mode
    /// (same effect as clicking the "enable EDIT" hint). A no-op when already
    /// editable, since the workspace only flips when currently read-only.
    fn act_enable_edit(&mut self, _: &EnableEdit, _w: &mut Window, cx: &mut Context<Self>) {
        cx.emit(ToggleReadOnly);
    }
    fn act_indent(&mut self, _: &Indent, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("tab", w, cx);
    }
    fn act_save(&mut self, _: &Save, _w: &mut Window, cx: &mut Context<Self>) {
        self.save(cx);
    }
    fn act_sel_left(&mut self, _: &SelectLeft, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("select-left", w, cx);
    }
    fn act_sel_right(&mut self, _: &SelectRight, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("select-right", w, cx);
    }
    fn act_sel_up(&mut self, _: &SelectUp, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("select-up", w, cx);
    }
    fn act_sel_down(&mut self, _: &SelectDown, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("select-down", w, cx);
    }
    fn act_sel_home(&mut self, _: &SelectHome, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("select-home", w, cx);
    }
    fn act_sel_end(&mut self, _: &SelectEnd, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("select-end", w, cx);
    }
    fn act_select_all(&mut self, _: &SelectAll, _w: &mut Window, cx: &mut Context<Self>) {
        self.select_all(cx);
    }
    fn act_copy(&mut self, _: &Copy, _w: &mut Window, cx: &mut Context<Self>) {
        self.copy(cx);
    }
    fn act_paste(&mut self, _: &Paste, _w: &mut Window, cx: &mut Context<Self>) {
        self.paste(cx);
    }
    fn act_cut(&mut self, _: &Cut, _w: &mut Window, cx: &mut Context<Self>) {
        self.cut(cx);
    }
    fn act_word_left(&mut self, _: &WordLeft, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("word-left", w, cx);
    }
    fn act_word_right(&mut self, _: &WordRight, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("word-right", w, cx);
    }
    fn act_sel_word_left(&mut self, _: &SelectWordLeft, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("select-word-left", w, cx);
    }
    fn act_sel_word_right(&mut self, _: &SelectWordRight, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("select-word-right", w, cx);
    }
    fn act_delete_word_left(&mut self, _: &DeleteWordLeft, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("delete-word-left", w, cx);
    }
    fn act_delete_word_right(
        &mut self,
        _: &DeleteWordRight,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.on_key("delete-word-right", w, cx);
    }
    fn act_undo(&mut self, _: &Undo, _w: &mut Window, cx: &mut Context<Self>) {
        self.undo(cx);
    }
    fn act_redo(&mut self, _: &Redo, _w: &mut Window, cx: &mut Context<Self>) {
        self.redo(cx);
    }
    fn act_delete_line(&mut self, _: &DeleteLine, _w: &mut Window, cx: &mut Context<Self>) {
        self.delete_line(cx);
    }
    fn act_dup_line(&mut self, _: &DupLine, _w: &mut Window, cx: &mut Context<Self>) {
        self.duplicate_lines(cx);
    }
    fn act_toggle_comment(&mut self, _: &ToggleComment, _w: &mut Window, cx: &mut Context<Self>) {
        self.toggle_comment(cx);
    }
    fn act_move_line_up(&mut self, _: &MoveLineUp, _w: &mut Window, cx: &mut Context<Self>) {
        self.move_line(-1, cx);
    }
    fn act_move_line_down(&mut self, _: &MoveLineDown, _w: &mut Window, cx: &mut Context<Self>) {
        self.move_line(1, cx);
    }
    fn act_comp_trigger(&mut self, _: &CompTrigger, _w: &mut Window, cx: &mut Context<Self>) {
        self.request_completion(cx);
    }
    fn act_goto_def(&mut self, _: &GotoDef, _w: &mut Window, cx: &mut Context<Self>) {
        let (row, col) = self.offset_to_pos(self.cursor_offset());
        self.go_to_definition(row, col, cx);
    }
    fn act_comp_dismiss(&mut self, _: &CompDismiss, w: &mut Window, cx: &mut Context<Self>) {
        self.on_key("escape", w, cx);
    }

    /// Replace the whole buffer (one undo step) and place the cursor.
    fn set_content(&mut self, new_content: String, cursor: usize, cx: &mut Context<Self>) {
        if self.read_only {
            self.show_ro_hint(cx);
            return;
        }
        self.undo_stack.push(Snapshot {
            content: self.content.clone(),
            cursor: self.cursor_offset(),
        });
        if self.undo_stack.len() > 1000 {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
        self.typing_run = false;
        self.content = new_content;
        self.reflow();
        let c = cursor.min(self.content.len());
        self.selected_range = c..c;
        self.selection_reversed = false;
        self.dirty = true;
        self.rehighlight();
        self.restart_blink(cx);
        cx.notify();
    }

    fn delete_line(&mut self, cx: &mut Context<Self>) {
        let mut v: Vec<String> = self.content.split('\n').map(|s| s.to_string()).collect();
        let (row, _) = self.offset_to_pos(self.cursor_offset());
        if v.len() <= 1 {
            self.set_content(String::new(), 0, cx);
            return;
        }
        v.remove(row);
        let new_content = v.join("\n");
        let nr = row.min(v.len() - 1);
        let cur: usize = v[..nr].iter().map(|s| s.len() + 1).sum();
        self.set_content(new_content, cur, cx);
    }

    /// Rows the caret or selection touches (a selection ending exactly at a line
    /// start doesn't drag the next line in — that's the row you'd expect from a
    /// shift+down selection).
    fn selected_rows(&self) -> Range<usize> {
        let (first, _) = self.offset_to_pos(self.selected_range.start);
        if self.selected_range.is_empty() {
            return first..first + 1;
        }
        let (mut last, last_col) = self.offset_to_pos(self.selected_range.end);
        if last_col == 0 && last > first {
            last -= 1;
        }
        first..last + 1
    }

    /// ⌘D: copy the caret's line (or every line the selection touches) below it.
    fn duplicate_lines(&mut self, cx: &mut Context<Self>) {
        let mut v: Vec<String> = self.content.split('\n').map(|s| s.to_string()).collect();
        let rows = self.selected_rows();
        let block: Vec<String> = v[rows.clone()].to_vec();
        let n = block.len();
        for (i, line) in block.into_iter().enumerate() {
            v.insert(rows.end + i, line);
        }
        let new_content = v.join("\n");
        // keep the caret's column, moved onto the copy, so ⌘D twice stacks copies
        let (row, col) = self.offset_to_pos(self.cursor_offset());
        let target = row + n;
        let line_start: usize = v[..target].iter().map(|s| s.len() + 1).sum();
        let cur = line_start + col.min(v[target].len());
        self.set_content(new_content, cur, cx);
    }

    /// ⌘/: comment or uncomment the caret's line / the selected lines. Every
    /// affected line already commented → uncomment; otherwise comment them all,
    /// with the marker at the block's shallowest indent so it stays aligned.
    fn toggle_comment(&mut self, cx: &mut Context<Self>) {
        let token = comment_token(self.path.as_deref());
        let mut v: Vec<String> = self.content.split('\n').map(|s| s.to_string()).collect();
        let rows = self.selected_rows();
        let nonblank: Vec<usize> = rows.clone().filter(|&r| !v[r].trim().is_empty()).collect();
        if nonblank.is_empty() {
            return;
        }
        let all_commented = nonblank
            .iter()
            .all(|&r| v[r].trim_start().starts_with(token));
        let (start_off, end_off) = (self.selected_range.start, self.selected_range.end);
        let mut shift_start: i64 = 0;
        let mut shift_end: i64 = 0;
        if all_commented {
            for &r in &nonblank {
                let indent = v[r].len() - v[r].trim_start().len();
                let rest = v[r][indent + token.len()..].to_string();
                // drop the single space we add when commenting, if it's there
                let rest = rest
                    .strip_prefix(' ')
                    .map(|s| s.to_string())
                    .unwrap_or(rest);
                let removed = (v[r].len() - (indent + rest.len())) as i64;
                v[r] = format!("{}{}", &" ".repeat(indent), rest);
                let line_start: usize = self.line_starts()[r];
                if line_start < start_off {
                    shift_start -= removed;
                }
                if line_start < end_off {
                    shift_end -= removed;
                }
            }
        } else {
            let indent = nonblank
                .iter()
                .map(|&r| v[r].len() - v[r].trim_start().len())
                .min()
                .unwrap_or(0);
            let added = token.len() as i64 + 1;
            for &r in &nonblank {
                let (head, tail) = v[r].split_at(indent.min(v[r].len()));
                v[r] = format!("{head}{token} {tail}");
                let line_start: usize = self.line_starts()[r];
                if line_start < start_off {
                    shift_start += added;
                }
                if line_start < end_off {
                    shift_end += added;
                }
            }
        }
        let new_content = v.join("\n");
        // keep the selection over the same lines so ⌘/ ⌘/ is a no-op
        let cursor = ((end_off as i64 + shift_end).max(0) as usize).min(new_content.len());
        self.set_content(new_content, cursor, cx);
        if start_off != end_off {
            let s = (start_off as i64 + shift_start).max(0) as usize;
            self.selected_range = s.min(self.content.len())..cursor.min(self.content.len());
            self.selection_reversed = false;
            cx.notify();
        }
    }

    fn move_line(&mut self, dir: i32, cx: &mut Context<Self>) {
        let mut v: Vec<String> = self.content.split('\n').map(|s| s.to_string()).collect();
        let (row, col) = self.offset_to_pos(self.cursor_offset());
        let target = row as i32 + dir;
        if target < 0 || target as usize >= v.len() {
            return;
        }
        let target = target as usize;
        v.swap(row, target);
        let new_content = v.join("\n");
        let line_start: usize = v[..target].iter().map(|s| s.len() + 1).sum();
        let cur = line_start + col.min(v[target].len());
        self.set_content(new_content, cur, cx);
    }

    /// Byte range of the cursor's line, including its trailing newline (so a
    /// no-selection copy/paste round-trips as a whole line).
    fn current_line_range(&self) -> Range<usize> {
        let starts = self.line_starts();
        let (row, _) = self.offset_to_pos(self.cursor_offset());
        let start = starts[row];
        let end = starts.get(row + 1).copied().unwrap_or(self.content.len());
        start..end
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        // with no selection, copy the whole current line (VS Code / JetBrains style)
        let range = if self.selected_range.is_empty() {
            self.current_line_range()
        } else {
            self.selected_range.clone()
        };
        let text = self.content[range].to_string();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
            self.replace(None, &text, cx);
        }
    }

    fn cut(&mut self, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            self.copy(cx);
            self.replace(None, "", cx);
        }
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
        self.restart_blink(cx);
        cx.notify();
    }

    // ── editing core ─────────────────────────────────────────────────────────

    fn on_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.hover = None;
        self.link = None;
        // completion popup intercepts navigation/accept/dismiss keys
        if self.comp_open {
            match key {
                "up" => {
                    self.comp_sel = self.comp_sel.saturating_sub(1);
                    cx.notify();
                    return;
                }
                "down" => {
                    self.comp_sel = (self.comp_sel + 1).min(self.comp.len().saturating_sub(1));
                    cx.notify();
                    return;
                }
                "enter" | "tab" => {
                    self.accept_completion(cx);
                    return;
                }
                "escape" => {
                    self.comp_open = false;
                    cx.notify();
                    return;
                }
                _ => {}
            }
        }
        match key {
            "left" => {
                let o = if self.selected_range.is_empty() {
                    self.prev_boundary(self.cursor_offset())
                } else {
                    self.selected_range.start
                };
                self.move_to(o, cx);
            }
            "right" => {
                let o = if self.selected_range.is_empty() {
                    self.next_boundary(self.cursor_offset())
                } else {
                    self.selected_range.end
                };
                self.move_to(o, cx);
            }
            "up" => self.move_vertical(-1, cx),
            "down" => self.move_vertical(1, cx),
            "home" => {
                let (row, _) = self.offset_to_pos(self.cursor_offset());
                let start = self.line_starts()[row];
                self.move_to(start, cx);
            }
            "end" => {
                let (row, _) = self.offset_to_pos(self.cursor_offset());
                let starts = self.line_starts();
                let end = if row + 1 < starts.len() {
                    starts[row + 1] - 1
                } else {
                    self.content.len()
                };
                self.move_to(end, cx);
            }
            "select-left" => {
                let p = self.prev_boundary(self.cursor_offset());
                self.select_to(p, cx);
            }
            "select-right" => {
                let n = self.next_boundary(self.cursor_offset());
                self.select_to(n, cx);
            }
            "select-up" => {
                if let Some(t) = self.vertical_target(-1) {
                    self.select_to(t, cx);
                }
            }
            "select-down" => {
                if let Some(t) = self.vertical_target(1) {
                    self.select_to(t, cx);
                }
            }
            "select-home" => {
                let (row, _) = self.offset_to_pos(self.cursor_offset());
                let start = self.line_starts()[row];
                self.select_to(start, cx);
            }
            "select-end" => {
                let (row, _) = self.offset_to_pos(self.cursor_offset());
                let starts = self.line_starts();
                let end = if row + 1 < starts.len() {
                    starts[row + 1] - 1
                } else {
                    self.content.len()
                };
                self.select_to(end, cx);
            }
            "word-left" => {
                let p = self.prev_word(self.cursor_offset());
                self.move_to(p, cx);
            }
            "word-right" => {
                let n = self.next_word(self.cursor_offset());
                self.move_to(n, cx);
            }
            "select-word-left" => {
                let p = self.prev_word(self.cursor_offset());
                self.select_to(p, cx);
            }
            "select-word-right" => {
                let n = self.next_word(self.cursor_offset());
                self.select_to(n, cx);
            }
            "backspace" => {
                if self.selected_range.is_empty() {
                    let prev = self.prev_boundary(self.cursor_offset());
                    if prev == self.cursor_offset() {
                        return;
                    }
                    self.selected_range = prev..self.cursor_offset();
                }
                self.replace(None, "", cx);
            }
            // opt+backspace / opt+delete: remove the whole word to the side (no-op
            // when a selection exists → falls through to a normal range delete)
            "delete-word-left" => {
                if self.selected_range.is_empty() {
                    let p = self.prev_word(self.cursor_offset());
                    if p == self.cursor_offset() {
                        return;
                    }
                    self.selected_range = p..self.cursor_offset();
                }
                self.replace(None, "", cx);
            }
            "delete-word-right" => {
                if self.selected_range.is_empty() {
                    let n = self.next_word(self.cursor_offset());
                    if n == self.cursor_offset() {
                        return;
                    }
                    self.selected_range = self.cursor_offset()..n;
                }
                self.replace(None, "", cx);
            }
            "delete" => {
                if self.selected_range.is_empty() {
                    let next = self.next_boundary(self.cursor_offset());
                    if next == self.cursor_offset() {
                        return;
                    }
                    self.selected_range = self.cursor_offset()..next;
                }
                self.replace(None, "", cx);
            }
            "enter" => {
                // auto-indent: carry the current line's leading whitespace to the new line
                let (row, _) = self.offset_to_pos(self.cursor_offset());
                let line_start = self.line_starts()[row];
                let indent: String = self.content[line_start..]
                    .chars()
                    .take_while(|c| *c == ' ' || *c == '\t')
                    .collect();
                self.replace(None, &format!("\n{}", indent), cx);
            }
            "tab" => self.replace(None, "  ", cx),
            _ => {}
        }
        self.scroll_cursor_into_view(window);
    }

    fn move_vertical(&mut self, dir: i32, cx: &mut Context<Self>) {
        if let Some(t) = self.vertical_target(dir) {
            self.move_to(t, cx);
        }
    }

    fn replace(&mut self, range: Option<Range<usize>>, text: &str, cx: &mut Context<Self>) {
        if self.read_only {
            self.show_ro_hint(cx);
            return;
        }
        let range = range.unwrap_or_else(|| self.selected_range.clone());

        // Coalesce a run of plain single-char typing into one undo step:
        // push a snapshot only when starting a new run (or for any non-typing edit).
        let is_typing = text.len() == 1 && text != "\n" && range.is_empty();
        if !is_typing || !self.typing_run {
            self.undo_stack.push(Snapshot {
                content: self.content.clone(),
                cursor: self.cursor_offset(),
            });
            if self.undo_stack.len() > 1000 {
                self.undo_stack.remove(0);
            }
        }
        self.typing_run = is_typing;
        self.redo_stack.clear();

        let new_content = format!(
            "{}{}{}",
            &self.content[..range.start],
            text,
            &self.content[range.end..]
        );
        self.content = new_content;
        self.reflow();
        let new_cursor = range.start + text.len();
        self.selected_range = new_cursor..new_cursor;
        self.selection_reversed = false;
        self.dirty = true;
        self.schedule_rehighlight(cx); // debounced — keep typing snappy
        self.restart_blink(cx);

        // sync to the language server + completion, both debounced (see below).
        // Only show completions while typing identifier characters / after '.'.
        let want_completion = is_typing
            && matches!(text.chars().next(), Some(c) if c.is_alphanumeric() || c == '_' || c == '.');
        if is_typing && !want_completion {
            self.comp_open = false; // close instantly on a non-identifier char
        }
        self.lsp_dirty = true;
        self.schedule_lsp(want_completion, cx);
        cx.notify();
    }

    /// Send a full-document didChange to the server if the buffer changed since
    /// the last one. Idempotent, so it's safe to call as a "flush".
    fn flush_lsp(&mut self) {
        if !self.lsp_dirty {
            return;
        }
        self.lsp_dirty = false;
        if let Some(lsp) = &self.lsp {
            if !self.uri.is_empty() {
                self.version += 1;
                lsp.did_change(&self.uri, self.version, &self.content);
            }
        }
    }

    /// Debounce the LSP sync (and optional completion) so a burst of keystrokes
    /// sends at most one didChange — serializing the whole document on every
    /// key was the editor's per-keystroke cost.
    fn schedule_lsp(&mut self, want_completion: bool, cx: &mut Context<Self>) {
        if self.lsp.is_none() || self.uri.is_empty() {
            return;
        }
        self.sync_gen += 1;
        let gen = self.sync_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            this.update(cx, |this, cx| {
                if this.sync_gen != gen {
                    return; // superseded by a newer keystroke
                }
                this.flush_lsp();
                if want_completion {
                    this.request_completion(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Ask the server for completions at the cursor.
    fn request_completion(&mut self, cx: &mut Context<Self>) {
        // make sure the server has the latest buffer before we ask
        self.flush_lsp();
        let Some(lsp) = self.lsp.clone() else { return };
        if self.uri.is_empty() {
            return;
        }
        let (row, col) = self.offset_to_pos(self.cursor_offset());
        let rx = lsp.completion(&self.uri, row, col);
        cx.spawn(async move |this, cx| {
            if let Ok(val) = rx.await {
                let items = parse_completions(&val);
                this.update(cx, |this, cx| {
                    if items.is_empty() {
                        this.comp_open = false;
                    } else {
                        this.comp = items;
                        this.comp_sel = 0;
                        this.comp_open = true;
                    }
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    /// Go to the definition of the symbol at (row, col); emits OpenLocation.
    fn go_to_definition(&mut self, row: usize, col: usize, cx: &mut Context<Self>) {
        let Some(lsp) = self.lsp.clone() else { return };
        if self.uri.is_empty() {
            return;
        }
        let rx = lsp.definition(&self.uri, row, col);
        cx.spawn(async move |this, cx| {
            if let Ok(val) = rx.await {
                if let Some((uri, line0, ch0)) = crate::lsp::parse_location(&val) {
                    let path = std::path::PathBuf::from(uri.trim_start_matches("file://"));
                    this.update(cx, |_this, cx| {
                        cx.emit(OpenLocation {
                            path,
                            line: line0 + 1,
                            col: ch0 + 1,
                        });
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    /// If `offset` sits inside a quoted relative import path, resolve it (with
    /// the ESM `.js`→`.ts` rewrite) and open it in a tab. Returns true on a hit.
    /// The file an imported name at `offset` comes from, and the name. Only
    /// relative imports: a package name needs node's resolution.
    fn import_symbol_at(&self, offset: usize) -> Option<(Range<usize>, PathBuf, String)> {
        let r = self.word_at(offset);
        if r.is_empty() {
            return None;
        }
        let name = self.content[r.clone()].to_string();
        if matches!(
            name.as_str(),
            "import" | "export" | "from" | "type" | "as" | "default" | "typeof"
        ) || !name
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
        {
            return None;
        }
        let (row, _) = self.offset_to_pos(offset);
        let lines: Vec<&str> = self.content.split('\n').collect();
        let spec = import_spec_for(&lines, row)?;
        if !is_local_spec(&spec) {
            return None;
        }
        let dir = self.path.as_deref().and_then(Path::parent)?;
        Some((r, resolve_import(dir, &spec)?, name))
    }

    /// Open the file an imported name comes from, at its declaration.
    fn open_import_symbol_at(&mut self, offset: usize, cx: &mut Context<Self>) -> bool {
        let Some((_, path, name)) = self.import_symbol_at(offset) else {
            return false;
        };
        let (line, col) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|src| decl_pos(&src, &name))
            .unwrap_or((1, 1));
        cx.emit(OpenLocation { path, line, col });
        true
    }

    /// What a ⌘-click at `offset` would follow, as the span to underline: a
    /// relative import path that resolves to a file, else the symbol under
    /// the pointer when a language server can look it up.
    fn link_at(&self, offset: usize) -> Option<Range<usize>> {
        if let Some(r) = self.string_range_at(offset) {
            let spec = &self.content[r.clone()];
            let dir = self.path.as_deref().and_then(Path::parent);
            if is_local_spec(spec) && dir.and_then(|d| resolve_import(d, spec)).is_some()
            {
                return Some(r);
            }
        }
        if let Some((r, _, _)) = self.import_symbol_at(offset) {
            return Some(r);
        }
        if self.lsp.is_none() || self.uri.is_empty() {
            return None;
        }
        let r = self.word_at(offset);
        (!r.is_empty()).then_some(r)
    }

    /// Show or clear the ⌘ link for the pointer at `pos`.
    fn update_link(&mut self, pos: Option<Point<Pixels>>, cmd: bool, cx: &mut Context<Self>) {
        let new_link = match (cmd, pos) {
            (true, Some(pos)) => self
                .last_bounds
                .filter(|b| f32::from(pos.x - b.left()) >= f32::from(self.last_gutter_width))
                .and_then(|_| self.offset_at(pos))
                .and_then(|off| self.link_at(off)),
            _ => None,
        };
        if new_link != self.link {
            self.link = new_link;
            cx.notify();
        }
    }

    fn on_modifiers_changed(
        &mut self,
        ev: &ModifiersChangedEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update_link(self.last_mouse, ev.modifiers.platform, cx);
    }

    fn open_path_at(&mut self, offset: usize, cx: &mut Context<Self>) -> bool {
        let Some(spec) = self.string_literal_at(offset) else {
            return false;
        };
        // relative specifiers and `~/`; bare package imports need node
        // resolution
        if !is_local_spec(&spec) {
            return false;
        }
        let Some(dir) = self.path.as_deref().and_then(Path::parent) else {
            return false;
        };
        let Some(target) = resolve_import(dir, &spec) else {
            return false;
        };
        cx.emit(OpenLocation {
            path: target,
            line: 1,
            col: 1,
        });
        true
    }

    /// The contents of the quote-delimited string spanning `offset` on its line,
    /// or None if the offset isn't inside one.
    fn string_literal_at(&self, offset: usize) -> Option<String> {
        let r = self.string_range_at(offset)?;
        Some(self.content[r].to_string())
    }

    /// Where the string spanning `offset` sits in the buffer, quotes left out.
    fn string_range_at(&self, offset: usize) -> Option<Range<usize>> {
        let starts = self.line_starts();
        let row = match starts.binary_search(&offset) {
            Ok(r) => r,
            Err(r) => r.saturating_sub(1),
        };
        let line_start = *starts.get(row)?;
        let line_end = if row + 1 < starts.len() {
            starts[row + 1] - 1
        } else {
            self.content.len()
        };
        let line = &self.content[line_start..line_end];
        let local = offset - line_start;
        let mut i = 0;
        while i < line.len() {
            let c = line.as_bytes()[i];
            if c == b'"' || c == b'\'' || c == b'`' {
                if let Some(rel_end) = line[i + 1..].find(c as char) {
                    let (cs, ce) = (i + 1, i + 1 + rel_end);
                    if local >= cs && local <= ce {
                        return Some(line_start + cs..line_start + ce);
                    }
                    i = ce + 1;
                    continue;
                }
            }
            i += 1;
        }
        None
    }

    // ── in-file search ──────────────────────────────────────────────────────

    fn act_search(&mut self, _: &SearchOpen, window: &mut Window, cx: &mut Context<Self>) {
        self.search_open = true;
        // prefill with the current single-line selection
        if !self.selected_range.is_empty() {
            let s = &self.content[self.selected_range.clone()];
            if !s.contains('\n') {
                self.search_query.set(s.to_string());
            }
        }
        self.recompute_search();
        if !self.search_matches.is_empty() {
            self.search_navigate(0, cx);
        }
        window.focus(&self.search_focus, cx);
        cx.notify();
    }

    fn recompute_search(&mut self) {
        self.search_matches.clear();
        self.search_idx = 0;
        if self.search_query.is_empty() {
            return;
        }
        let q = self.search_query.text.to_lowercase();
        let hay = self.content.to_lowercase();
        let mut start = 0;
        while let Some(pos) = hay[start..].find(&q) {
            let abs = start + pos;
            self.search_matches.push(abs..abs + q.len());
            start = abs + q.len().max(1);
        }
    }

    fn search_navigate(&mut self, delta: i32, cx: &mut Context<Self>) {
        if self.search_matches.is_empty() {
            return;
        }
        let n = self.search_matches.len() as i32;
        self.search_idx = (((self.search_idx as i32 + delta) % n + n) % n) as usize;
        let m = self.search_matches[self.search_idx].clone();
        self.selected_range = m.clone();
        self.selection_reversed = false;
        let vi = self.voffset(m.start);
        let vh = self
            .last_bounds
            .map(|b| f32::from(b.size.height))
            .unwrap_or(600.);
        self.scroll_y = px(((vi as f32) * LINE_HEIGHT - vh / 2.0).max(0.));
        cx.notify();
    }

    fn search_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        match ks.key.as_str() {
            "escape" => {
                self.search_open = false;
                self.search_matches.clear();
                window.focus(&self.focus_handle, cx);
            }
            "enter" => {
                if ks.modifiers.shift {
                    self.search_navigate(-1, cx);
                } else {
                    self.search_navigate(1, cx);
                }
            }
            "down" => self.search_navigate(1, cx),
            "up" => self.search_navigate(-1, cx),
            _ => {
                // full text editing via the shared Field (caret, word/line motion,
                // selection, cmd+a, cmd+c/x/v, undo/redo)
                let clip = cx.read_from_clipboard().and_then(|i| i.text());
                let edit = self.search_query.key(ks, clip, |_| true);
                if let Some(text) = self.search_query.take_copy() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                if edit == Edit::Changed {
                    self.recompute_search();
                    if !self.search_matches.is_empty() {
                        self.search_navigate(0, cx);
                    }
                }
            }
        }
        cx.notify();
    }

    /// Accept the selected completion, replacing the identifier prefix.
    fn accept_completion(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.comp.get(self.comp_sel).cloned() else {
            return;
        };
        let cursor = self.cursor_offset();
        // walk back over identifier chars to find the prefix start
        let mut start = cursor;
        while let Some((i, c)) = self.content[..start].char_indices().next_back() {
            if c.is_alphanumeric() || c == '_' {
                start = i;
            } else {
                break;
            }
        }
        self.comp_open = false;
        self.selected_range = start..cursor;
        self.replace(None, &item.insert, cx);
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        if let Some(snap) = self.undo_stack.pop() {
            self.redo_stack.push(Snapshot {
                content: self.content.clone(),
                cursor: self.cursor_offset(),
            });
            self.content = snap.content;
            self.reflow();
            self.selected_range = snap.cursor..snap.cursor;
            self.selection_reversed = false;
            self.dirty = true;
            self.typing_run = false;
            self.rehighlight();
            self.restart_blink(cx);
            self.lsp_dirty = true;
            self.schedule_lsp(false, cx);
            cx.notify();
        }
    }

    fn redo(&mut self, cx: &mut Context<Self>) {
        if let Some(snap) = self.redo_stack.pop() {
            self.undo_stack.push(Snapshot {
                content: self.content.clone(),
                cursor: self.cursor_offset(),
            });
            self.content = snap.content;
            self.reflow();
            self.selected_range = snap.cursor..snap.cursor;
            self.selection_reversed = false;
            self.dirty = true;
            self.typing_run = false;
            self.rehighlight();
            self.restart_blink(cx);
            self.lsp_dirty = true;
            self.schedule_lsp(false, cx);
            cx.notify();
        }
    }

    fn scroll_cursor_into_view(&mut self, _window: &mut Window) {
        let vi = self.voffset(self.cursor_offset());
        let cursor_top = px(LINE_HEIGHT * vi as f32);
        if cursor_top < self.scroll_y {
            self.scroll_y = cursor_top;
        }
        // bottom clamp handled loosely; refined once we know viewport height
    }
}

impl Focusable for Editor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

// ── EntityInputHandler: routes typed text (and IME) into the buffer ────────

impl EntityInputHandler for Editor {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range =
            range_utf16.start.min(self.content.len())..range_utf16.end.min(self.content.len());
        *actual = Some(range.clone());
        Some(self.content.get(range)?.to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.selected_range.clone(),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {}

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace(range, new_text, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        _new_selected: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace(range, new_text, cx);
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        None
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

// ── the custom multi-line element ──────────────────────────────────────────

pub struct EditorElement {
    pub editor: Entity<Editor>,
}

pub struct EditorPrepaint {
    current_line: Option<PaintQuad>,
    /// Full-width wash over the current tour stop's lines.
    tour: Vec<PaintQuad>,
    /// `(x offset from the gutter's left edge, y, shaped line)` — the marker and
    /// the number are separate entries so the digits keep one column across
    /// rows, commented or not.
    gutter: Vec<(Pixels, Pixels, ShapedLine)>,
    /// vertical bars marking commented spans in the gutter
    gutter_bars: Vec<gpui::PaintQuad>,
    code: Vec<(Pixels, ShapedLine)>,
    cursor: Option<PaintQuad>,
    selections: Vec<PaintQuad>,
    link: Option<PaintQuad>,
    search: Vec<PaintQuad>,
    word: Vec<PaintQuad>, // same-text occurrence highlights
}

impl IntoElement for EditorElement {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for EditorElement {
    type RequestLayoutState = ();
    type PrepaintState = EditorPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> EditorPrepaint {
        let editor = self.editor.read(cx);
        let content = editor.content.clone();
        let styles = editor.styles.clone();
        let scroll_y = editor.scroll_y;
        let scroll_x = editor.scroll_x;
        let selected = editor.selected_range.clone();
        let cursor_offset = editor.cursor_offset();
        let blink_on = editor.blink_on;
        let link_range = editor.link.clone();
        let search_matches = editor.search_matches.clone();
        let search_idx = editor.search_idx;
        // same-word highlight: when a whole identifier is selected, faintly mark
        // every occurrence of it in the file (clears when the selection empties).
        // Skipped on huge files to stay off the freeze path.
        let word_hi: Vec<Range<usize>> = match content.get(selected.clone()) {
            Some(t) if content.len() < 512 * 1024 && is_word_token(t) => {
                word_occurrences(&content, t)
            }
            _ => Vec::new(),
        };

        let line_height = px(LINE_HEIGHT);
        let font_size = px(FONT_SIZE);
        let text_sys = window.text_system();

        // monospace advance width
        let probe = text_sys.shape_line(
            "0".into(),
            font_size,
            &[TextRun {
                len: 1,
                font: font(FONT),
                color: rgb(TEXT).into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            }],
            None,
        );
        let char_width = probe.width;

        let _ = scroll_x; // soft-wrap → no horizontal scroll
        let total = content.split('\n').count();
        let digits = total.to_string().len().max(2);
        // one extra column when any line carries a comment, so the ✎ marker has
        // room and neither the numbers nor the code shift around
        // the marker column is always reserved: it holds the "+" on hover too, so
        // rows mustn't shift when the pointer moves
        let marker_col = 2.2;
        let gutter_width = char_width * (digits as f32 + marker_col) + px(GUTTER_PAD);
        let code_x = bounds.left() + gutter_width;

        let mut line_starts = vec![0usize];
        for (i, b) in content.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i + 1);
            }
        }

        // soft-wrap layout: how many monospace columns fit in the code area
        let code_w = f32::from(bounds.size.width) - f32::from(gutter_width) - 6.0;
        let cols = (code_w / f32::from(char_width)).floor().max(1.0) as usize;
        let vlines = wrap_lines(&content, &line_starts, cols);
        let vtotal = vlines.len();

        // inserted gaps (review-comment UI, the tour card), as (visual row the
        // gap sits above, height): that row and every one below it is pushed
        // down by its height
        let mut gaps: Vec<(usize, f32)> = editor
            .inline_gaps
            .iter()
            .map(|(line, h)| {
                let vi = match line_starts.get(*line) {
                    Some(off) => vlines.iter().position(|v| *off <= v.end).unwrap_or(vtotal),
                    None => vtotal,
                };
                (vi, *h)
            })
            .collect();
        gaps.sort_by_key(|(vi, _)| *vi);
        let gap_above =
            |vi: usize| -> f32 { gaps.iter().filter(|(g, _)| *g <= vi).map(|(_, h)| *h).sum() };

        // visible visual-row range
        let first = (f32::from(scroll_y) / LINE_HEIGHT).floor().max(0.) as usize;
        let visible = (f32::from(bounds.size.height) / LINE_HEIGHT).ceil() as usize + 2;
        let last = (first + visible).min(vtotal);

        // the visual row holding the cursor (for the current-line highlight + caret)
        let cursor_vi = vlines
            .iter()
            .position(|v| cursor_offset <= v.end)
            .unwrap_or(vtotal.saturating_sub(1));
        let current_line = if cursor_vi >= first && cursor_vi < last {
            let y = bounds.top() + line_height * (cursor_vi as f32) + px(gap_above(cursor_vi))
                - scroll_y;
            Some(fill(
                Bounds::new(
                    point(bounds.left(), y),
                    size(bounds.size.width, line_height),
                ),
                rgb(CURRENT_LINE),
            ))
        } else {
            None
        };

        let mut gutter = Vec::new();
        let mut gutter_bars = Vec::new();
        let mut tour = Vec::new();
        let mut code = Vec::new();
        let mut selections = Vec::new();
        let mut cursor = None;
        let mut link = None;
        let mut search = Vec::new();
        let mut word = Vec::new();

        // x within a shaped visual-row slice for an absolute offset (clamped)
        let seg_x = |shaped: &ShapedLine, seg_start: usize, seg_end: usize, off: usize| -> Pixels {
            let i = off.clamp(seg_start, seg_end) - seg_start;
            code_x + shaped.x_for_index(i)
        };

        for vi in first..last {
            let v = &vlines[vi];
            let y = bounds.top() + line_height * (vi as f32) + px(gap_above(vi)) - scroll_y;

            // the tour stop you're standing on, washed across its whole width
            // (wrapped rows included — the wash follows the logical line)
            let in_tour = editor
                .tour_span
                .is_some_and(|(a, b)| v.row + 1 >= a && v.row + 1 <= b);
            if in_tour {
                tour.push(fill(
                    Bounds::new(
                        point(bounds.left(), y),
                        size(bounds.size.width, line_height),
                    ),
                    rgba(TOUR_TINT),
                ));
            }

            // gutter number only on a logical line's first visual row
            if v.first {
                let line1 = v.row + 1;
                // the icon marks a span's first line only
                let commented = editor.comment_spans.iter().any(|(a, _)| *a == line1);
                let in_span = editor
                    .comment_spans
                    .iter()
                    .chain(editor.pending_span.iter())
                    .any(|(a, b)| line1 >= *a && line1 <= *b);
                let digits = format!("{}", line1);
                let color = if in_span {
                    rgb(COMMENT_MARK)
                } else if in_tour {
                    rgb(TOUR_MARK)
                } else {
                    rgb(LINE_NUMBER)
                };
                // the number always starts past the marker column, so a commented
                // line's digits stay aligned with every other row's
                let num_run = TextRun {
                    len: digits.len(),
                    font: font(FONT),
                    color: color.into(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                gutter.push((
                    px(marker_col * f32::from(char_width)),
                    y,
                    text_sys.shape_line(digits.clone().into(), font_size, &[num_run], None),
                ));
                let drag_range = editor.gutter_drag.map(|(a, b)| (a.min(b), a.max(b)));
                let dragging_here = drag_range.is_some_and(|(a, b)| line1 >= a && line1 <= b);
                let glyph = if commented {
                    Some((IC_COMMENT.to_string(), color))
                } else if editor.gutter_drag.is_none()
                    && editor.gutter_hover == Some(line1)
                    && !in_span
                {
                    // click it to comment on this line; drag it to cover a range.
                    // Lines already inside a span don't get one — clicking those
                    // opens the note that's there instead of stacking another.
                    Some(("+".to_string(), rgb(COMMENT_MARK)))
                } else {
                    None
                };
                if let Some((text, c)) = glyph {
                    let is_icon = text != "+";
                    let run = TextRun {
                        len: text.len(),
                        font: if is_icon { font(ICON_FONT) } else { font(FONT) },
                        color: c.into(),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    gutter.push((
                        px(0.),
                        y,
                        text_sys.shape_line(text.into(), font_size, &[run], None),
                    ));
                }
                // a bar down the side of every commented span (and of the range
                // being dragged), instead of an icon repeated on each line
                if in_span || dragging_here || in_tour {
                    // hard against the editor's left edge, clear of the icon
                    // column — drawn over the icon it looked like a clipped glyph
                    let x = bounds.left() + px(2.);
                    // a comment on the stop you're standing on keeps its own
                    // colour: the bar says which thread it belongs to
                    let c = if in_span || dragging_here {
                        COMMENT_MARK
                    } else {
                        TOUR_MARK
                    };
                    gutter_bars.push(fill(
                        Bounds::new(point(x, y), size(px(2.), line_height)),
                        rgb(c),
                    ));
                }
            }

            // shape this visual row's slice; syntect runs are sliced to it
            let seg = &content[v.start..v.end];
            let line_col_start = v.start - line_starts[v.row]; // byte col within the logical line
            let runs = build_runs_slice(seg, styles.get(v.row), line_col_start);
            let shaped =
                text_sys.shape_line(SharedString::from(seg.to_string()), font_size, &runs, None);
            let seg_w = shaped.width;

            // selection overlaps this visual row
            if !selected.is_empty() && selected.start <= v.end && selected.end > v.start {
                let x0 = seg_x(&shaped, v.start, v.end, selected.start);
                let x1 = seg_x(&shaped, v.start, v.end, selected.end);
                // continues onto the next visual row → extend to the right edge
                let x1 = if selected.end > v.end {
                    code_x + seg_w + char_width
                } else {
                    x1
                };
                selections.push(fill(
                    Bounds::from_corners(point(x0, y), point(x1, y + line_height)),
                    rgb(SELECTION),
                ));
            }

            // caret (only on its visual row, in the "on" blink phase)
            if blink_on && vi == cursor_vi {
                let cx_pos = seg_x(&shaped, v.start, v.end, cursor_offset);
                cursor = Some(fill(
                    Bounds::new(point(cx_pos, y), size(px(2.), line_height)),
                    rgb(CURSOR),
                ));
            }

            // search matches
            for (mi, m) in search_matches.iter().enumerate() {
                if m.start < v.end && m.end > v.start {
                    let x0 = seg_x(&shaped, v.start, v.end, m.start);
                    let x1 = seg_x(&shaped, v.start, v.end, m.end);
                    let bg = if mi == search_idx {
                        SEARCH_CURRENT_BG
                    } else {
                        SEARCH_MATCH_BG
                    };
                    search.push(fill(
                        Bounds::from_corners(point(x0, y), point(x1, y + line_height)),
                        rgb(bg),
                    ));
                }
            }

            // same-word occurrence highlights (skip the active selection)
            for m in &word_hi {
                if *m != selected && m.start < v.end && m.end > v.start {
                    let x0 = seg_x(&shaped, v.start, v.end, m.start);
                    let x1 = seg_x(&shaped, v.start, v.end, m.end);
                    word.push(fill(
                        Bounds::from_corners(point(x0, y), point(x1, y + line_height)),
                        rgb(WORD_MATCH_BG),
                    ));
                }
            }

            // cmd-hover link underline
            if let Some(r) = &link_range {
                if r.start < v.end && r.end > v.start {
                    let x0 = seg_x(&shaped, v.start, v.end, r.start);
                    let x1 = seg_x(&shaped, v.start, v.end, r.end);
                    let uy = y + line_height - px(2.);
                    link = Some(fill(
                        Bounds::from_corners(point(x0, uy), point(x1, uy + px(1.5))),
                        rgb(ACCENT),
                    ));
                }
            }

            code.push((y, shaped));
        }

        // stash layout info for mouse mapping + scroll bounds
        self.editor.update(cx, |e, cx| {
            e.last_bounds = Some(bounds);
            e.last_char_width = char_width;
            e.last_gutter_width = gutter_width;
            e.vlines = vlines;
            let rewrapped = e.wrap_cols != cols;
            e.wrap_cols = cols;
            // a jump that was computed before this layout existed: redo it now
            // that the wrap is the real one. Only on the frame the layout
            // changed under it, so an ordinary scroll is never yanked back.
            if let Some((a, b, room)) = e.pending_scroll.take() {
                if rewrapped {
                    e.scroll_y = px(e.scroll_for(a, b, room));
                    cx.notify();
                }
            }
        });

        EditorPrepaint {
            current_line,
            tour,
            gutter,
            gutter_bars,
            code,
            cursor,
            selections,
            link,
            search,
            word,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _layout: &mut (),
        prepaint: &mut EditorPrepaint,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.editor.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.editor.clone()),
            cx,
        );

        // current-line highlight (behind everything, full width)
        if let Some(cl) = prepaint.current_line.take() {
            window.paint_quad(cl);
        }
        // over the current-line stripe: standing on a tour stop, the stop is
        // what you're meant to see
        for t in prepaint.tour.drain(..) {
            window.paint_quad(t);
        }

        let editor = self.editor.read(cx);
        // a comment bar sits at the very edge, so shift the gutter text a touch
        let has_comment_bar = !editor.comment_spans.is_empty() || editor.pending_span.is_some();
        let gutter_width = editor.last_gutter_width;
        let scroll_x = editor.scroll_x;
        let code_x = bounds.left() + gutter_width;

        // Everything in the code region is clipped so horizontally-scrolled
        // content can't bleed over the gutter.
        let code_mask = gpui::ContentMask {
            bounds: Bounds::from_corners(
                point(code_x, bounds.top()),
                point(bounds.right(), bounds.bottom()),
            ),
        };
        let focused = focus_handle.is_focused(window);
        window.with_content_mask(Some(code_mask), |window| {
            for w in prepaint.word.drain(..) {
                window.paint_quad(w);
            }
            for s in prepaint.search.drain(..) {
                window.paint_quad(s);
            }
            for sel in prepaint.selections.drain(..) {
                window.paint_quad(sel);
            }
            for (y, line) in prepaint.code.drain(..) {
                line.paint(
                    point(code_x - scroll_x, y),
                    px(LINE_HEIGHT),
                    gpui::TextAlign::Left,
                    None,
                    window,
                    cx,
                )
                .ok();
            }
            if let Some(link) = prepaint.link.take() {
                window.paint_quad(link);
            }
            if focused {
                if let Some(cursor) = prepaint.cursor.take() {
                    window.paint_quad(cursor);
                }
            }
        });

        // gutter numbers (fixed column, clipped to the editor's own bounds so a
        // partially-scrolled top line can't bleed up over the tab bar)
        let gutter_left = bounds.left() + px(if has_comment_bar { 10. } else { 8. });
        let gutter_mask = gpui::ContentMask {
            bounds: Bounds::from_corners(
                point(bounds.left(), bounds.top()),
                point(code_x, bounds.bottom()),
            ),
        };
        window.with_content_mask(Some(gutter_mask), |window| {
            for bar in prepaint.gutter_bars.drain(..) {
                window.paint_quad(bar);
            }
            for (dx, y, line) in prepaint.gutter.drain(..) {
                line.paint(
                    point(gutter_left + dx, y),
                    px(LINE_HEIGHT),
                    gpui::TextAlign::Left,
                    None,
                    window,
                    cx,
                )
                .ok();
            }
        });

        // Window-level drag handlers: element `on_mouse_move` is hover-phase only
        // and stops once a button is held, so a press + drag never extends the
        // selection. Registering on the window (re-registered each paint) keeps
        // move/up events flowing for the duration of the drag.
        let ed = self.editor.clone();
        window.on_mouse_event(
            move |ev: &MouseMoveEvent, phase: DispatchPhase, window: &mut Window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let changed = ed.update(cx, |e, cx| {
                    // dragging the gutter grows the line range the comment will cover
                    if e.gutter_drag.is_some() && ev.pressed_button == Some(MouseButton::Left) {
                        if let Some(line) = e
                            .gutter_line_at(ev.position)
                            .or_else(|| e.offset_at(ev.position).map(|o| e.offset_to_pos(o).0 + 1))
                        {
                            if let Some((_, cur)) = &mut e.gutter_drag {
                                if *cur != line {
                                    *cur = line;
                                    cx.notify();
                                    return true;
                                }
                            }
                        }
                        return false;
                    }
                    if !e.selecting || ev.pressed_button != Some(MouseButton::Left) {
                        return false;
                    }
                    match e.offset_at(ev.position) {
                        Some(off) => {
                            e.select_to(off, cx);
                            true
                        }
                        None => false,
                    }
                });
                // force the frame so the selection tracks the cursor live during drag
                if changed {
                    window.refresh();
                }
            },
        );
        let ed_up = self.editor.clone();
        window.on_mouse_event(
            move |ev: &MouseUpEvent, phase: DispatchPhase, _window, cx| {
                if phase != DispatchPhase::Bubble || ev.button != MouseButton::Left {
                    return;
                }
                ed_up.update(cx, |e, cx| {
                    e.selecting = false;
                    // releasing in the gutter asks the workspace for a comment form
                    if let Some((a, b)) = e.gutter_drag.take() {
                        let (lo, hi) = (a.min(b), a.max(b));
                        // overlapping an existing note would leave two comments on the
                        // same lines; edit the one that's there instead
                        let overlap = e
                            .comment_spans
                            .iter()
                            .copied()
                            .find(|(s, t)| lo <= *t && hi >= *s);
                        match overlap {
                            Some((s0, t0)) => cx.emit(CommentRequest { line: s0, end: t0 }),
                            None => cx.emit(CommentRequest { line: lo, end: hi }),
                        }
                        cx.notify();
                    }
                });
            },
        );
    }
}

/// The file's last-modified time, or None if it can't be stat'd.
fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// Resolve a relative ESM import specifier to an on-disk file. TypeScript ESM
/// writes `.js` in import paths that actually point at `.ts` sources, so we try
/// the TS siblings first, then the literal path, then extensionless + index
/// resolution. Returns the first candidate that exists.
/// The `from "…"` of the import or re-export statement that line `row` is
/// part of, for statements that run over several lines too. `None` when the
/// line is not inside one.
fn import_spec_for(lines: &[&str], row: usize) -> Option<String> {
    let opens = |l: &str| {
        let t = l.trim_start();
        t.starts_with("import ") || t.starts_with("import{") || t.starts_with("export ")
    };
    let mut start = None;
    for k in (row.saturating_sub(40)..=row).rev() {
        let l = lines.get(k)?;
        if k < row && l.trim_end().ends_with(';') {
            break;
        }
        if opens(l) {
            start = Some(k);
            break;
        }
    }
    let start = start?;
    for l in lines.iter().skip(start).take(40) {
        if let Some(i) = l.find("from ") {
            let rest = l[i + 5..].trim_start();
            let q = rest.chars().next()?;
            if q == '"' || q == '\'' {
                let end = rest[1..].find(q)?;
                return Some(rest[1..1 + end].to_string());
            }
        }
        if l.trim_end().ends_with(';') {
            break;
        }
    }
    None
}

/// Where `name` is declared in `src`, as a 1-based line and column. An
/// exported declaration wins over a local one of the same name.
fn decl_pos(src: &str, name: &str) -> Option<(usize, usize)> {
    const KW: [&str; 11] = [
        "function",
        "function*",
        "async function",
        "const",
        "let",
        "var",
        "class",
        "interface",
        "type",
        "enum",
        "namespace",
    ];
    let ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let find = |line: &str| -> Option<usize> {
        for kw in KW {
            let pat = format!("{kw} {name}");
            let mut from = 0;
            while let Some(i) = line[from..].find(&pat) {
                let at = from + i;
                let before_ok = line[..at].chars().next_back().is_none_or(|c| !ident(c));
                let after = line[at + pat.len()..].chars().next();
                if before_ok && after.is_none_or(|c| !ident(c)) {
                    return Some(at + kw.len() + 1);
                }
                from = at + pat.len();
            }
        }
        None
    };
    let lines: Vec<&str> = src.lines().collect();
    let pos = |i: usize, byte: usize| (i + 1, lines[i][..byte].chars().count() + 1);
    for exported in [true, false] {
        for (i, l) in lines.iter().enumerate() {
            if exported != l.trim_start().starts_with("export") {
                continue;
            }
            if let Some(b) = find(l) {
                return Some(pos(i, b));
            }
        }
    }
    None
}

/// An import that names a file in this repo rather than a package: a
/// relative path, or `~/`, which Webiny packages map to their own `src/`.
fn is_local_spec(spec: &str) -> bool {
    spec.starts_with("./") || spec.starts_with("../") || spec.starts_with("~/")
}

/// `~/a/b` is `<package>/src/a/b`, where the package is the nearest folder
/// above `dir` with a `package.json`. That is the `"~/*": ["./src/*"]` path
/// every Webiny package's tsconfig sets.
fn tilde_base(dir: &Path, rest: &str) -> Option<PathBuf> {
    let pkg = dir.ancestors().find(|d| d.join("package.json").is_file())?;
    Some(pkg.join("src").join(rest))
}

fn resolve_import(dir: &Path, spec: &str) -> Option<PathBuf> {
    let base = match spec.strip_prefix("~/") {
        Some(rest) => tilde_base(dir, rest)?,
        None => dir.join(spec),
    };
    let mut cands: Vec<PathBuf> = Vec::new();
    let mut push = |v: PathBuf| {
        if !cands.contains(&v) {
            cands.push(v);
        }
    };
    match base.extension().and_then(|e| e.to_str()) {
        Some("js") | Some("jsx") => {
            let stem = base.with_extension("");
            for e in ["ts", "tsx", "d.ts", "js", "jsx"] {
                push(stem.with_extension(e));
            }
        }
        Some("mjs") => {
            let stem = base.with_extension("");
            for e in ["mts", "ts", "mjs"] {
                push(stem.with_extension(e));
            }
        }
        Some("cjs") => {
            let stem = base.with_extension("");
            for e in ["cts", "ts", "cjs"] {
                push(stem.with_extension(e));
            }
        }
        // .ts/.tsx/.json/etc — already concrete
        Some(_) => push(base.clone()),
        // extensionless: try appending an ext, then a directory index
        None => {
            for e in ["ts", "tsx", "js", "jsx", "mts", "cts"] {
                push(base.with_extension(e));
            }
            for e in ["ts", "tsx", "js", "jsx"] {
                push(base.join(format!("index.{e}")));
            }
        }
    }
    cands.into_iter().find(|p| p.is_file())
}

/// Syntax-highlight `content`, but skip the work for large/minified files
/// (multi-MB, or any line over ~2000 chars) — running syntect over a bundle in
/// the load path would freeze the UI. Such files render unhighlighted.
fn highlight_guarded(hl: &Highlighter, content: &str, path: &Path) -> Vec<Vec<(usize, u32)>> {
    hl.highlight_guarded(content, path)
}

/// Is `t` a single identifier token (non-empty, only word chars)? Gates the
/// same-word highlight so selecting arbitrary spans doesn't paint noise.
fn is_word_token(t: &str) -> bool {
    !t.is_empty() && t.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The first whole-word occurrence of `word` at or after `from`.
fn first_word(content: &str, word: &str, from: usize) -> Option<Range<usize>> {
    let bytes = content.as_bytes();
    let mut start = from;
    while let Some(rel) = content.get(start..)?.find(word) {
        let i = start + rel;
        let end = i + word.len();
        let before_ok = i == 0 || !is_word_byte(bytes[i - 1]);
        let after_ok = end >= content.len() || !is_word_byte(bytes[end]);
        if before_ok && after_ok {
            return Some(i..end);
        }
        start = end.max(i + 1);
    }
    None
}

/// Whole-word occurrences of `word` in `content` (byte ranges), capped.
fn word_occurrences(content: &str, word: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start = 0;
    while let Some(hit) = first_word(content, word, start) {
        start = hit.end.max(hit.start + 1);
        out.push(hit);
        if out.len() >= 1000 {
            break;
        }
    }
    out
}

/// Like `build_runs`, but for a wrapped slice `seg` starting `start` bytes into
/// its logical line — clips the line's syntect runs to `[start, start+seg.len())`.
fn build_runs_slice(seg: &str, styles: Option<&Vec<(usize, u32)>>, start: usize) -> Vec<TextRun> {
    let end = start + seg.len();
    if let Some(styles) = styles {
        let total: usize = styles.iter().map(|(l, _)| *l).sum();
        if !styles.is_empty() && total >= end {
            let mut out = Vec::new();
            let mut pos = 0usize;
            for (len, color) in styles {
                let (rs, re) = (pos, pos + len);
                pos = re;
                let a = rs.max(start);
                let b = re.min(end);
                if b > a {
                    out.push(TextRun {
                        len: b - a,
                        font: font(FONT),
                        color: rgb(*color).into(),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    });
                }
                if pos >= end {
                    break;
                }
            }
            let covered: usize = out.iter().map(|r| r.len).sum();
            if covered == seg.len() && !out.is_empty() {
                return out;
            }
        }
    }
    vec![TextRun {
        len: seg.len(),
        font: font(FONT),
        color: rgb(TEXT).into(),
        background_color: None,
        underline: None,
        strikethrough: None,
    }]
}

// ── mouse + scroll handling, rendered via Render ───────────────────────────

impl Editor {
    /// Hover: after the pointer rests ~350ms, ask the server for hover info.
    /// The comment span covering `line1`, if there is one.
    fn span_at(&self, line1: usize) -> Option<(usize, usize)> {
        self.comment_spans
            .iter()
            .copied()
            .find(|(a, b)| line1 >= *a && line1 <= *b)
    }

    /// 1-based logical line under `pos`, if the pointer is over the gutter.
    fn gutter_line_at(&self, pos: Point<Pixels>) -> Option<usize> {
        let b = self.last_bounds?;
        if pos.x < b.left() || pos.x > b.left() + self.last_gutter_width {
            return None;
        }
        if pos.y < b.top() || pos.y > b.bottom() {
            return None;
        }
        let off = self.offset_at(pos)?;
        Some(self.offset_to_pos(off).0 + 1)
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _window: &mut Window, cx: &mut Context<Self>) {
        // moving hides any shown hover
        if self.hover.is_some() {
            self.hover = None;
            cx.notify();
        }
        // the gutter's "+" follows the pointer (and clears when it leaves)
        let over = if self.gutter_drag.is_some() {
            self.gutter_hover
        } else {
            self.gutter_line_at(ev.position)
        };
        if over != self.gutter_hover {
            self.gutter_hover = over;
            cx.notify();
        }
        // before the language-server checks below: an import path is a link
        // whether or not a server is running
        self.last_mouse = Some(ev.position);
        self.update_link(Some(ev.position), ev.modifiers.platform, cx);
        let Some(b) = self.last_bounds else { return };
        let Some(lsp) = self.lsp.clone() else { return };
        if self.uri.is_empty() {
            return;
        }
        let pos = ev.position;
        let gw = f32::from(self.last_gutter_width);
        let relx = f32::from(pos.x - b.left()) - gw;
        if relx < 0.0 {
            return; // over the gutter
        }
        // wrap-aware: map the pointer to a byte offset, then to a logical (row,col)
        let Some(offset) = self.offset_at(pos) else {
            return;
        };
        let (row, col) = self.offset_to_pos(offset);

        // popup coords are relative to the editor div (anchored at the pointer's row)
        let vi = self.voffset(offset);
        let px_x = relx;
        let px_y = ((vi + 1) as f32) * LINE_HEIGHT - f32::from(self.scroll_y);

        self.hover_gen += 1;
        let gen = self.hover_gen;
        let uri = self.uri.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(350))
                .await;
            // bail if the pointer moved again since
            if this
                .update(cx, |this, _| this.hover_gen != gen)
                .unwrap_or(true)
            {
                return;
            }
            if let Ok(val) = lsp.hover(&uri, row, col).await {
                if let Some(text) = crate::lsp::parse_hover(&val) {
                    this.update(cx, |this, cx| {
                        if this.hover_gen == gen {
                            this.hover = Some((text, px_x, px_y));
                            cx.notify();
                        }
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    /// Map a window-space position to a byte offset into `content`, clamped to
    /// the clicked *visual* row. Used by click placement and drag-selection.
    fn offset_at(&self, pos: Point<Pixels>) -> Option<usize> {
        let bounds = self.last_bounds?;
        if self.vlines.is_empty() {
            return Some(self.content.len());
        }
        let mut rel_y = f32::from(pos.y - bounds.top()) + f32::from(self.scroll_y);
        // walk the gaps above this point and take their height back out, so a
        // click below an inline form still lands on the line it looks like
        let mut gaps: Vec<(usize, f32)> = self
            .inline_gaps
            .iter()
            .map(|(l, h)| (self.gap_vi(*l), *h))
            .collect();
        gaps.sort_by_key(|(vi, _)| *vi);
        for (gvi, h) in gaps {
            let gap_top = gvi as f32 * LINE_HEIGHT;
            if rel_y >= gap_top + h {
                rel_y -= h; // fully below this gap
            } else if rel_y >= gap_top {
                rel_y = gap_top - 1.0; // inside the gap → the line it belongs to
            }
        }
        let vi = ((rel_y / LINE_HEIGHT).floor().max(0.) as usize).min(self.vlines.len() - 1);
        let v = &self.vlines[vi];
        // the cache can lag a content shrink (undo) by a frame — clamp to be safe
        let (start, end) = clamp_span(&self.content, v.start, v.end);
        if start >= end {
            return Some(start);
        }
        let rel_x = f32::from(pos.x - bounds.left() - self.last_gutter_width);
        let col = (rel_x / f32::from(self.last_char_width)).round().max(0.) as usize;
        // char column → byte offset within the visual row's slice
        let seg = &self.content[start..end];
        let byte = seg
            .char_indices()
            .nth(col)
            .map(|(b, _)| b)
            .unwrap_or(end - start);
        Some(start + byte)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hover = None;
        // the gutter belongs to review comments: press starts a line-range drag,
        // release (below, in the window handler) opens the form
        if !event.modifiers.platform && event.click_count < 2 {
            if let Some(line) = self.gutter_line_at(event.position) {
                match self.span_at(line) {
                    // already commented: open that one rather than adding another
                    Some((a, b)) => cx.emit(CommentRequest { line: a, end: b }),
                    None => self.gutter_drag = Some((line, line)),
                }
                cx.notify();
                return;
            }
        }
        let Some(offset) = self.offset_at(event.position) else {
            return;
        };

        // cmd+click → follow an import path, else go to definition at the symbol
        if event.modifiers.platform {
            if self.open_path_at(offset, cx) || self.open_import_symbol_at(offset, cx) {
                return;
            }
            let (r, c) = self.offset_to_pos(offset);
            self.go_to_definition(r, c, cx);
            return;
        }

        if event.click_count >= 2 {
            let range = self.word_at(offset);
            self.selected_range = range;
            self.selection_reversed = false;
            self.typing_run = false;
            self.restart_blink(cx);
            cx.notify();
        } else {
            // single click places the caret and begins a drag-selection; the
            // window-level listener (in the element's paint) extends it
            self.move_to(offset, cx);
            self.selecting = true;
        }
    }

    /// Range of the word (or run of same-class chars) containing `offset`.
    fn word_at(&self, offset: usize) -> Range<usize> {
        let len = self.content.len();
        if len == 0 {
            return 0..0;
        }
        let mut off = offset.min(len);
        while off > 0 && !self.content.is_char_boundary(off) {
            off -= 1; // snap to a char boundary so slicing never panics
        }
        let class = |c: char| {
            if c.is_whitespace() {
                0
            } else if Self::is_word(c) {
                1
            } else {
                2
            }
        };
        let here = self.content[off..]
            .chars()
            .next()
            .or_else(|| self.content[..off].chars().next_back());
        let Some(hc) = here else { return off..off };
        let target = class(hc);
        if target == 0 {
            return off..off; // whitespace → no word
        }
        let mut start = off;
        while let Some((i, c)) = self.content[..start].char_indices().next_back() {
            if class(c) == target {
                start = i;
            } else {
                break;
            }
        }
        let mut end = off;
        while let Some(c) = self.content[end..].chars().next() {
            if class(c) == target {
                end += c.len_utf8();
            } else {
                break;
            }
        }
        start..end
    }

    fn on_scroll(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hover = None;
        self.link = None;
        let delta = event.delta.pixel_delta(px(LINE_HEIGHT));

        // vertical (visual rows — soft-wrap means no horizontal scroll)
        let new_y = f32::from(self.scroll_y) - f32::from(delta.y);
        let max_y = (self.visual_count() as f32 * LINE_HEIGHT + self.gap_total() - 100.).max(0.);
        self.scroll_y = px(new_y.clamp(0., max_y));
        self.scroll_x = px(0.);

        cx.notify();
    }
}

impl Render for Editor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let base = div()
            .key_context("Editor")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(rgb(BG))
            .text_size(px(FONT_SIZE))
            .when(self.link.is_some(), |d| d.cursor(CursorStyle::PointingHand))
            .on_action(cx.listener(Self::act_backspace))
            .on_action(cx.listener(Self::act_delete))
            .on_action(cx.listener(Self::act_left))
            .on_action(cx.listener(Self::act_right))
            .on_action(cx.listener(Self::act_up))
            .on_action(cx.listener(Self::act_down))
            .on_action(cx.listener(Self::act_home))
            .on_action(cx.listener(Self::act_end))
            .on_action(cx.listener(Self::act_newline))
            .on_action(cx.listener(Self::act_indent))
            .on_action(cx.listener(Self::act_save))
            .on_action(cx.listener(Self::act_sel_left))
            .on_action(cx.listener(Self::act_sel_right))
            .on_action(cx.listener(Self::act_sel_up))
            .on_action(cx.listener(Self::act_sel_down))
            .on_action(cx.listener(Self::act_sel_home))
            .on_action(cx.listener(Self::act_sel_end))
            .on_action(cx.listener(Self::act_select_all))
            .on_action(cx.listener(Self::act_copy))
            .on_action(cx.listener(Self::act_paste))
            .on_action(cx.listener(Self::act_cut))
            .on_action(cx.listener(Self::act_word_left))
            .on_action(cx.listener(Self::act_word_right))
            .on_action(cx.listener(Self::act_sel_word_left))
            .on_action(cx.listener(Self::act_sel_word_right))
            .on_action(cx.listener(Self::act_delete_word_left))
            .on_action(cx.listener(Self::act_delete_word_right))
            .on_action(cx.listener(Self::act_comp_trigger))
            .on_action(cx.listener(Self::act_comp_dismiss))
            .on_action(cx.listener(Self::act_goto_def))
            .on_action(cx.listener(Self::act_enable_edit))
            .on_action(cx.listener(Self::act_search))
            .on_action(cx.listener(Self::act_undo))
            .on_action(cx.listener(Self::act_redo))
            .on_action(cx.listener(Self::act_delete_line))
            .on_action(cx.listener(Self::act_dup_line))
            .on_action(cx.listener(Self::act_toggle_comment))
            .on_action(cx.listener(Self::act_move_line_up))
            .on_action(cx.listener(Self::act_move_line_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_modifiers_changed(cx.listener(Self::on_modifiers_changed))
            .on_scroll_wheel(cx.listener(Self::on_scroll))
            .child(EditorElement {
                editor: cx.entity(),
            });

        // overlays live OUTSIDE the "Editor" key context so a focused search
        // input gets its own keys (escape, arrows, cmd+arrows) instead of the
        // editor's bindings intercepting them.
        let mut el = div().size_full().relative().child(base);
        if self.conflict {
            el = el.child(self.render_conflict_banner(cx));
        }
        if self.search_open {
            el = el.child(self.render_search_bar(cx));
        }
        if self.comp_open && !self.comp.is_empty() {
            el = el.child(self.render_completion());
        }
        if let Some((text, x, y)) = &self.hover {
            el = el.child(self.render_hover(text, *x, *y));
        }
        if self.ro_hint {
            el = el.child(self.render_ro_hint(cx));
        }
        el
    }
}

impl Editor {
    /// Banner shown when the file changed on disk while we had unsaved edits.
    /// Lets the user reload (discard local) or keep their edits.
    fn render_conflict_banner(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let btn = |id: &'static str, label: &'static str, accent: bool| {
            div()
                .id(id)
                .px_2()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(rgb(BORDER))
                .when(accent, |d| d.bg(rgb(ACCENT)).text_color(rgb(SEL_TEXT)))
                .when(!accent, |d| {
                    d.text_color(rgb(TEXT)).hover(|s| s.bg(rgb(HOVER)))
                })
                .cursor_pointer()
                .child(label)
        };
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .h(px(34.))
            .px_3()
            .bg(rgb(PANEL_BG))
            .border_b_1()
            .border_color(rgb(ACCENT))
            .text_size(px(12.))
            .child(
                div()
                    .flex_grow(1.0)
                    .text_color(rgb(0xe2b340))
                    .child("⚠ This file changed on disk — you have unsaved edits."),
            )
            .child(
                btn("conflict-reload", "Reload (discard mine)", false)
                    .on_click(cx.listener(|this, _e, _w, cx| this.force_reload(cx))),
            )
            .child(
                btn("conflict-keep", "Keep mine", true)
                    .on_click(cx.listener(|this, _e, _w, cx| this.keep_local(cx))),
            )
    }

    fn render_search_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let count = if self.search_matches.is_empty() {
            "No results".to_string()
        } else {
            format!("{} of {}", self.search_idx + 1, self.search_matches.len())
        };
        div()
            .absolute()
            .top(px(6.))
            .right(px(16.))
            .w(px(420.))
            .h(px(32.))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_2()
            .bg(rgb(POPUP_BG))
            .border_1()
            .border_color(rgb(ACCENT))
            .rounded_md()
            .shadow_lg()
            .track_focus(&self.search_focus)
            .on_key_down(cx.listener(Self::search_key))
            .child(
                div()
                    .flex_grow(1.0)
                    .text_size(px(12.))
                    .text_color(rgb(TEXT))
                    .child(self.search_query.render("▏", SELECTION)),
            )
            .child(div().text_size(px(11.)).text_color(rgb(MUTED)).child(count))
            .child(
                div()
                    .id("search-prev")
                    .px_1()
                    .cursor_pointer()
                    .text_color(rgb(MUTED))
                    .hover(|s| s.text_color(rgb(TEXT)))
                    .child("↑")
                    .on_click(cx.listener(|this, _e, _w, cx| this.search_navigate(-1, cx))),
            )
            .child(
                div()
                    .id("search-next")
                    .px_1()
                    .cursor_pointer()
                    .text_color(rgb(MUTED))
                    .hover(|s| s.text_color(rgb(TEXT)))
                    .child("↓")
                    .on_click(cx.listener(|this, _e, _w, cx| this.search_navigate(1, cx))),
            )
            .child(
                div()
                    .id("search-close")
                    .px_1()
                    .cursor_pointer()
                    .text_color(rgb(MUTED))
                    .hover(|s| s.text_color(rgb(GIT_DELETED)))
                    .child("✕")
                    .on_click(cx.listener(|this, _e, window, cx| {
                        this.search_open = false;
                        this.search_matches.clear();
                        window.focus(&this.focus_handle, cx);
                        cx.notify();
                    })),
            )
    }
}

impl Editor {
    /// Small "read-only" badge floated just below the cursor (mirrors the
    /// completion-popup placement) when a hand edit is attempted while locked.
    fn render_ro_hint(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // anchor at the cursor's *visual* row/col (soft-wrap aware)
        let off = self.cursor_offset();
        let vi = self.voffset(off);
        let col = self
            .vlines
            .get(vi)
            .map(|v| off.saturating_sub(v.start))
            .unwrap_or(0);
        let cw = f32::from(self.last_char_width);
        let gw = f32::from(self.last_gutter_width);
        let x = gw + (col as f32) * cw;
        let y = ((vi + 1) as f32) * LINE_HEIGHT - f32::from(self.scroll_y);
        div()
            .id("ro-hint")
            .absolute()
            .left(px(x))
            .top(px(y + 2.0))
            .px_2()
            .py_1()
            .rounded_md()
            .bg(rgb(POPUP_BG))
            .border_1()
            .border_color(rgb(GIT_MODIFIED))
            .shadow_lg()
            .text_size(px(11.))
            .text_color(rgb(GIT_MODIFIED))
            .flex()
            .flex_row()
            .gap_1()
            // capture the click so the editor underneath doesn't move the cursor
            // (which was re-anchoring the hint and eating the link click)
            .on_mouse_down(MouseButton::Left, |_e, _w, cx| cx.stop_propagation())
            .child("🔒 Read-only — press ⏎ or")
            // clickable link → workspace flips to edit mode
            .child(
                div()
                    .id("ro-hint-edit")
                    .cursor_pointer()
                    .underline()
                    .text_color(rgb(ACCENT))
                    .child("enable EDIT")
                    .on_click(cx.listener(|_this, _e, _w, cx| cx.emit(ToggleReadOnly))),
            )
    }

    fn render_completion(&self) -> impl IntoElement {
        let (row, col) = self.offset_to_pos(self.cursor_offset());
        let cw = f32::from(self.last_char_width);
        let gw = f32::from(self.last_gutter_width);
        // coords relative to the editor div (popup is its child)
        let x = gw + (col as f32) * cw - f32::from(self.scroll_x);
        let y = ((row + 1) as f32) * LINE_HEIGHT - f32::from(self.scroll_y);

        // window the list so the selected item is visible
        let start = if self.comp_sel >= 12 {
            self.comp_sel - 11
        } else {
            0
        };
        let end = (start + 12).min(self.comp.len());

        let mut panel = div()
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(380.))
            .bg(rgb(POPUP_BG))
            .border_1()
            .border_color(rgb(ACCENT))
            .rounded_md()
            .shadow_lg()
            .flex()
            .flex_col()
            .overflow_hidden();

        for i in start..end {
            let item = &self.comp[i];
            let sel = i == self.comp_sel;
            let detail: String = item.detail.chars().take(32).collect();
            panel = panel.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .h(px(20.))
                    .px_2()
                    .when(sel, |d| d.bg(rgb(SELECTED_BG)))
                    .child(
                        div()
                            .w(px(16.))
                            .text_color(rgb(MUTED))
                            .child(kind_icon(item.kind)),
                    )
                    .child(
                        div()
                            .flex_grow(1.0)
                            .text_color(rgb(if sel { SEL_TEXT } else { TEXT }))
                            .child(item.label.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(rgb(MUTED))
                            .child(detail),
                    ),
            );
        }
        panel
    }
}

impl Editor {
    fn render_hover(&self, text: &str, x: f32, y: f32) -> impl IntoElement {
        let mut panel = div()
            .absolute()
            .left(px(x))
            .top(px(y))
            .max_w(px(560.))
            .bg(rgb(POPUP_BG))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_md()
            .shadow_lg()
            .p_2()
            .flex()
            .flex_col();
        for line in text.lines().take(20) {
            panel = panel.child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(POPUP_FG))
                    .child(line.to_string()),
            );
        }
        panel
    }
}

/// LSP languageId for a path.
/// Line-comment marker for a file, by extension (then by file name for the
/// dotfiles that have no extension, like `.env` / `Makefile`). Defaults to `#`,
/// which is what most config formats use.
fn comment_token(path: Option<&Path>) -> &'static str {
    let Some(path) = path else { return "//" };
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    match ext {
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "rs" | "go" | "java" | "kt" | "swift"
        | "c" | "h" | "cpp" | "hpp" | "cc" | "cs" | "scss" | "less" | "php" | "dart" | "zig"
        | "proto" | "graphql" | "gql" | "json5" | "jsonc" => "//",
        "sql" | "lua" | "hs" | "elm" => "--",
        "vim" => "\"",
        "lisp" | "clj" | "el" => ";",
        "sh" | "bash" | "zsh" | "fish" | "py" | "rb" | "pl" | "yml" | "yaml" | "toml" | "ini"
        | "cfg" | "conf" | "env" | "gitignore" | "dockerignore" | "tf" | "tfvars" | "r"
        | "just" | "mk" | "properties" => "#",
        _ => {
            // no (or unknown) extension: fall back to the file name
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with(".env")
                || matches!(
                    name,
                    "Makefile" | "Dockerfile" | "Justfile" | ".gitignore" | ".dockerignore"
                )
            {
                "#"
            } else if name.ends_with(".ts") || name.ends_with(".js") {
                "//"
            } else {
                "#"
            }
        }
    }
}

fn lang_id(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "ts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        _ => "plaintext",
    }
}

/// A short tag for an LSP CompletionItemKind.
fn kind_icon(kind: u8) -> &'static str {
    match kind {
        2 | 3 => "ƒ", // method / function
        5 => "›",     // field
        6 => "x",     // variable
        7 => "C",     // class
        8 => "I",     // interface
        9 => "M",     // module
        10 => "p",    // property
        13 => "e",    // enum
        14 => "K",    // keyword
        21 => "k",    // constant
        _ => "·",
    }
}

#[cfg(test)]
mod import_link_tests {
    use super::*;

    #[test]
    fn a_tilde_import_is_the_package_src() {
        let root = std::env::temp_dir().join(format!("tide-tilde-{}", std::process::id()));
        let deep = root.join("src/features/wcp");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir_all(root.join("src/utils")).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("src/utils/getDb.ts"), "").unwrap();
        assert_eq!(
            resolve_import(&deep, "~/utils/getDb.js"),
            Some(root.join("src/utils/getDb.ts"))
        );
        assert!(is_local_spec("~/utils"));
        assert!(!is_local_spec("@webiny/api"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_import_says_where_it_comes_from() {
        let src = "import { a } from \"./a.js\";\nimport {\n    B,\n    type C\n} from '../b.js';\nconst x = 1;";
        let lines: Vec<&str> = src.split('\n').collect();
        assert_eq!(import_spec_for(&lines, 0).as_deref(), Some("./a.js"));
        assert_eq!(import_spec_for(&lines, 2).as_deref(), Some("../b.js"));
        assert_eq!(import_spec_for(&lines, 3).as_deref(), Some("../b.js"));
        assert_eq!(import_spec_for(&lines, 5), None);
    }

    #[test]
    fn a_name_is_found_where_it_is_declared() {
        let src = "const getDb = 1;\n\nexport async function getDb(x) {}\nexport class Other {}";
        assert_eq!(decl_pos(src, "getDb"), Some((3, 23)));
        assert_eq!(decl_pos(src, "Other"), Some((4, 14)));
        assert_eq!(decl_pos("export const getDbX = 1;", "getDb"), None);
    }
}

#[cfg(test)]
mod comment_token_tests {
    use super::*;

    #[test]
    fn env_and_config_files_use_hash() {
        for name in [
            ".env",
            ".env.local",
            "docker-compose.yml",
            "Cargo.toml",
            "Makefile",
            "deploy.sh",
        ] {
            assert_eq!(comment_token(Some(Path::new(name))), "#", "{name}");
        }
    }

    #[test]
    fn code_files_use_slashes() {
        for name in ["main.rs", "index.ts", "app.tsx", "util.js", "Feature.java"] {
            assert_eq!(comment_token(Some(Path::new(name))), "//", "{name}");
        }
    }

    #[test]
    fn a_few_odd_ones_and_the_no_path_default() {
        assert_eq!(comment_token(Some(Path::new("q.sql"))), "--");
        assert_eq!(comment_token(Some(Path::new("init.lua"))), "--");
        assert_eq!(comment_token(None), "//"); // scratch buffer: assume code
    }
}
