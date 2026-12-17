use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

static ALLOW_CREATE: AtomicBool = AtomicBool::new(false);

/// Set by [`crate::parse_args`] from `--quirks=create`. When false (the
/// default), edit refuses to open a path that doesn't exist and refuses to
/// save into a file that doesn't exist on disk. Directory creation is never
/// permitted -- not even with the quirk on.
pub fn set_allow_create(enabled: bool) {
    ALLOW_CREATE.store(enabled, Ordering::Relaxed);
}

pub fn allow_create() -> bool {
    ALLOW_CREATE.load(Ordering::Relaxed)
}

use edit::buffer::{RcTextBuffer, TextBuffer};
use edit::framebuffer::IndexedColor;
use edit::helpers::Point;
use edit::lsh::{Language, PLAIN, resolve};
use edit::{sys, watch};

use gutter::gutter_diff::{self, BaselineState};

use crate::apperr;
use crate::minimap::MinimapState;
use crate::settings::Settings;

pub struct Document {
    pub buffer: RcTextBuffer,
    pub path: PathBuf,
    pub filename: String,
    pub file_id: Option<sys::FileId>,
    /// `None` while auto-detecting; `Some` once the user picked one.
    pub language_override: Option<&'static Language>,
    pub read_only: bool,

    /// Fingerprint captured at open (or last save). Compared every 2s
    /// against a fresh stat to detect external modifications.
    pub disk_fingerprint: Option<watch::FileStat>,
    /// True when the file on disk differs from the fingerprint we hold.
    pub file_changed_on_disk: bool,
    last_disk_check: Option<std::time::Instant>,

    /// `None` until first refresh attempt; `Some` carries the cached
    /// baseline blob (or a `disabled` flag if the file isn't in a git repo
    /// or otherwise can't be diffed).
    baseline: Option<BaselineState>,
    /// Debounce for the git-baseline gutter marks.
    gutter: Debounced,

    /// Lazily-built minimap data. Rebuilt under the same rhythm as the
    /// gutter.
    minimap: MinimapState,
    minimap_debounce: Debounced,
    minimap_target_width: u8,

    /// Debounce for the content-based language probe, so a plain-text doc
    /// can switch language as the user types enough to recognise it.
    language: Debounced,
}

/// Tracks "the buffer moved on, rebuild once it settles" for the three
/// derived artefacts that hang off a [`Document`]: gutter marks, the
/// minimap, and language auto-detection.
///
/// All three want the same thing -- don't recompute on every keystroke,
/// but do recompute shortly after typing stops -- so they share one
/// implementation rather than three copies that drift.
///
/// `since` doubles as the dirty flag: `Some` means a rebuild is pending,
/// and the instant it holds is when the buffer last changed.
#[derive(Default)]
struct Debounced {
    last_generation: u32,
    since: Option<std::time::Instant>,
}

impl Debounced {
    /// Mark dirty if the buffer's generation has advanced since the last
    /// rebuild. Cheap enough to call every frame.
    fn check(&mut self, generation: u32) {
        if generation != self.last_generation {
            self.last_generation = generation;
            self.touch();
        }
    }

    /// Mark dirty unconditionally, for changes that aren't buffer edits
    /// (a save, or a resize that changes the minimap width).
    fn touch(&mut self) {
        self.since = Some(std::time::Instant::now());
    }

    /// True once a pending rebuild has waited out `debounce`.
    fn is_due(&self, debounce: std::time::Duration) -> bool {
        self.since.is_some_and(|t| t.elapsed() >= debounce)
    }

    /// Called by the rebuild itself, with the generation it was built from.
    fn clear(&mut self, generation: u32) {
        self.last_generation = generation;
        self.since = None;
    }
}

impl Document {
    /// Opens the file at `path` into a new document, with the cursor at
    /// `goto` on the top row of the viewport.
    pub fn open(path: &Path, goto: Option<Point>) -> apperr::Result<Self> {
        // Absolute so a later cwd can't move it, but `..` is left for the
        // kernel: resolving it by hand is wrong past a symlink.
        let path = std::path::absolute(path)?;

        // The cli refuses a missing path without the quirk; a file deleted
        // since then must not quietly become a new one.
        let mut file = match File::open(&path) {
            Ok(file) => Some(file),
            Err(err) if err.kind() == io::ErrorKind::NotFound && allow_create() => None,
            Err(err) => return Err(err.into()),
        };

        let file_id = if file.is_some() { Some(sys::file_id(file.as_ref(), &path)?) } else { None };
        let disk_fingerprint = watch::FileStat::from_path(&path).ok();
        let read_only = file.is_some() && !sys::is_path_writable(&path);

        let buffer = create_buffer()?;
        if let Some(file) = &mut file {
            let mut tb = buffer.borrow_mut();
            tb.read_file(file)?;
            if let Some(goto) = goto {
                tb.cursor_move_to_logical(goto);
                tb.request_top_row(edit::buffer::TopRow::Caret);
            }
            tb.set_read_only(read_only);
        }

        let filename = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let mut doc = Document {
            buffer,
            path,
            filename,
            file_id,
            language_override: None,
            read_only,
            disk_fingerprint,
            file_changed_on_disk: false,
            last_disk_check: None,
            baseline: None,
            gutter: Debounced::default(),
            minimap: MinimapState::new(),
            minimap_debounce: Debounced::default(),
            minimap_target_width: 2,
            language: Debounced::default(),
        };
        doc.apply_path_metadata();
        Ok(doc)
    }

    pub fn save(&mut self) -> apperr::Result<()> {
        if self.read_only {
            return Err(apperr::Error::from(io::Error::from(io::ErrorKind::PermissionDenied)));
        }

        let mut file = open_for_writing(&self.path)?;

        {
            let mut tb = self.buffer.borrow_mut();
            tb.write_file(&mut file)?;
        }

        if let Ok(id) = sys::file_id(None, &self.path) {
            self.file_id = Some(id);
        }
        self.disk_fingerprint = watch::FileStat::from_path(&self.path).ok();
        self.file_changed_on_disk = false;

        // Saving doesn't change HEAD, so the cached baseline is still
        // valid. Mark gutter dirty so the next tick recomputes immediately.
        self.gutter.touch();
        Ok(())
    }

    /// Mark gutter for recompute if the buffer generation has advanced.
    pub fn gutter_check_dirty(&mut self) {
        self.gutter.check(self.buffer.borrow().generation());
    }

    /// Returns true iff debounce has elapsed and we should recompute now.
    pub fn gutter_should_rebuild(&self, debounce: std::time::Duration) -> bool {
        self.gutter.is_due(debounce)
    }

    /// Recompute marks. Cheap when the baseline is disabled.
    pub fn gutter_refresh(&mut self) {
        if self.baseline.is_none() {
            self.baseline = Some(BaselineState::load(&self.path));
        }
        let baseline = self.baseline.as_ref().unwrap();
        self.gutter.clear(self.buffer.borrow().generation());
        let Some(bytes) = baseline.bytes.as_deref() else {
            self.buffer.borrow_mut().clear_gutter_marks();
            return;
        };
        let mut tb = self.buffer.borrow_mut();
        let lines = tb.logical_line_count() as u32;
        let len = tb.text_length();
        if len > gutter_diff::MAX_DIFF_BYTES {
            tb.clear_gutter_marks();
            return;
        }
        let mut current = Vec::with_capacity(len);
        tb.copy_all_bytes(&mut current);
        let marks = gutter_diff::compute_marks(bytes, &current, lines);
        tb.set_gutter_marks(marks);
    }

    pub fn minimap_check_dirty(&mut self) {
        self.minimap_debounce.check(self.buffer.borrow().generation());
    }

    /// Set the desired minimap cell width (0 disables, 1 narrow, 2 wide).
    /// Marks the minimap dirty if the value changes.
    pub fn set_minimap_target_width(&mut self, width: u8) {
        if self.minimap_target_width != width {
            self.minimap_target_width = width;
            self.minimap_debounce.touch();
        }
    }

    pub fn minimap_should_rebuild(&self, debounce: std::time::Duration) -> bool {
        self.minimap_debounce.is_due(debounce)
    }

    pub fn minimap_refresh(&mut self) {
        let mut tb = self.buffer.borrow_mut();
        self.minimap_debounce.clear(tb.generation());
        if self.minimap_target_width == 0 {
            tb.clear_minimap_cells();
            self.minimap.cells.clear();
            return;
        }
        let len = tb.text_length();
        // Before the copy: the document can be far larger than the limit.
        if len > crate::minimap::MAX_MINIMAP_BYTES {
            self.minimap.suppress();
            tb.clear_minimap_cells();
            return;
        }
        let tab_size = tb.tab_size() as u32;
        let mut bytes = Vec::with_capacity(len);
        tb.copy_all_bytes(&mut bytes);
        self.minimap.rebuild(&bytes, tab_size, self.minimap_target_width);
        if self.minimap.is_suppressed() || self.minimap.cells.is_empty() {
            tb.clear_minimap_cells();
            return;
        }
        // Per-line dominant lsh colour, aggregated over each chunk of source
        // lines that maps to one minimap cell. Skipped only when colour
        // output is suppressed entirely (`no_color`) or no language is set
        // (`dominant_color_per_line` returns empty).
        if !edit::glyphs::no_color() {
            let per_line = tb.dominant_color_per_line();
            if !per_line.is_empty() {
                let chunk = edit::buffer::MINIMAP_SOURCE_ROWS_PER_CELL as usize;
                for (i, cell) in self.minimap.cells.iter_mut().enumerate() {
                    let start = i * chunk;
                    let end = (start + chunk).min(per_line.len());
                    cell.fg = dominant_in_range(&per_line[start..end]);
                }
            }
        }
        tb.set_minimap_cells(self.minimap.cells.clone(), self.minimap.content_rows);
    }

    fn apply_path_metadata(&mut self) {
        self.buffer.borrow_mut().set_ruler(if self.filename == "COMMIT_EDITMSG" { 72 } else { 0 });
        self.update_language();
    }

    pub fn auto_detect_language(&mut self) {
        self.language_override = None;
        self.update_language();
    }

    pub fn override_language(&mut self, lang: &'static Language) {
        self.language_override = Some(lang);
        self.update_language();
    }

    fn update_language(&mut self) {
        // Resolve before grabbing the buffer mutably -- shebang detection
        // borrows the buffer immutably.
        let lang = self.get_language();
        self.buffer.borrow_mut().set_language(lang);
    }

    fn get_language(&self) -> &'static Language {
        if let Some(lang) = self.language_override {
            return lang;
        }
        let settings = Settings::borrow();
        resolve(Some(&self.path), &settings.file_associations, || {
            let mut head = Vec::new();
            self.buffer.borrow().copy_first_bytes(4096, &mut head);
            head
        })
    }

    /// Bump the language-redetect dirty marker if the buffer has changed
    /// since the last probe. Only relevant while the doc is in auto-detect
    /// mode AND still plain text -- once a language is locked in or the user
    /// has explicitly picked one (incl. Plain Text), the loop stops.
    /// Switching back to Auto Detect re-arms it.
    pub fn language_check_dirty(&mut self) {
        if self.language_override.is_some() {
            return;
        }
        if !std::ptr::eq(self.buffer.borrow().language(), PLAIN) {
            return;
        }
        self.language.check(self.buffer.borrow().generation());
    }

    pub fn language_should_redetect(&self, debounce: std::time::Duration) -> bool {
        self.language.is_due(debounce)
    }

    pub fn language_redetect(&mut self) {
        self.language.clear(self.buffer.borrow().generation());
        self.update_language();
    }

    /// Poll the file on disk and set `file_changed_on_disk` if the
    /// fingerprint differs from the one captured at open / last save.
    pub fn check_disk_fingerprint(&mut self, interval: std::time::Duration) {
        let now = std::time::Instant::now();
        if self.last_disk_check.is_some_and(|t| now.duration_since(t) < interval) {
            return;
        }
        self.last_disk_check = Some(now);
        let Some(ref saved) = self.disk_fingerprint else {
            return;
        };
        if let Ok(current) = watch::FileStat::from_path(&self.path) {
            self.file_changed_on_disk = current != *saved;
        }
    }
}

fn dominant_in_range(slice: &[Option<IndexedColor>]) -> Option<IndexedColor> {
    let mut tally: Vec<(IndexedColor, usize)> = Vec::new();
    for c in slice.iter().flatten().copied() {
        if let Some(s) = tally.iter_mut().find(|(k, _)| *k as u8 == c as u8) {
            s.1 += 1;
        } else {
            tally.push((c, 1));
        }
    }
    tally.into_iter().max_by_key(|(_, n)| *n).map(|(c, _)| c)
}

fn create_buffer() -> apperr::Result<RcTextBuffer> {
    let buffer = TextBuffer::new_rc(false)?;
    {
        let mut tb = buffer.borrow_mut();
        tb.set_insert_final_newline(true); // POSIX.
        tb.set_margin_enabled(true);
        tb.set_line_highlight_enabled(true);
        tb.set_word_wrap(true);
        tb.set_column_guides_enabled(true);
    }
    Ok(buffer)
}

fn open_for_writing(path: &Path) -> apperr::Result<File> {
    // edit never creates parent directories. Saving into a path with a
    // missing parent always fails -- regardless of the `create` quirk.
    let mut opts = OpenOptions::new();
    opts.write(true).truncate(true);
    if allow_create() {
        opts.create(true);
    } else {
        opts.create(false);
    }
    opts.open(path).map_err(apperr::Error::from)
}

/// Hardcoded line-comment token for files lsh doesn't recognise. lsh stays
/// the canonical source -- this only covers extensions we don't yet have
/// syntax definitions for.
pub fn fallback_line_comment(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?;
    Some(match ext {
        "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "hxx" | "java" | "kt" | "swift" | "ts"
        | "tsx" | "scala" | "dart" | "zig" => "//",
        "bash" | "zsh" | "fish" | "conf" | "cfg" | "service" | "dockerfile" => "#",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- debounce ---

    const NONE: std::time::Duration = std::time::Duration::ZERO;
    const LONG: std::time::Duration = std::time::Duration::from_secs(3600);

    #[test]
    fn debounce_starts_clean() {
        let d = Debounced::default();
        assert!(!d.is_due(NONE), "nothing pending, nothing to rebuild");
    }

    #[test]
    fn debounce_fires_once_the_generation_moves() {
        let mut d = Debounced::default();
        d.check(7);
        assert!(d.is_due(NONE));
        // ...but not before the window elapses.
        assert!(!d.is_due(LONG));
    }

    #[test]
    fn debounce_ignores_a_repeated_generation() {
        let mut d = Debounced::default();
        d.check(7);
        d.clear(7);
        d.check(7);
        assert!(!d.is_due(NONE), "same generation is not a new edit");
    }

    #[test]
    fn debounce_rearms_after_a_rebuild() {
        let mut d = Debounced::default();
        d.check(1);
        d.clear(1);
        assert!(!d.is_due(NONE));
        d.check(2);
        assert!(d.is_due(NONE), "a later edit must schedule another rebuild");
    }

    #[test]
    fn debounce_a_rebuild_unprompted_consumes_its_generation() {
        // The first minimap build runs before any check has seen the buffer.
        let mut d = Debounced::default();
        d.clear(5);
        d.check(5);
        assert!(!d.is_due(NONE), "rebuilt from generation 5 already");
    }

    #[test]
    fn debounce_touch_fires_without_a_generation_change() {
        // The save and minimap-resize paths, which aren't buffer edits.
        let mut d = Debounced::default();
        d.touch();
        assert!(d.is_due(NONE));
    }

    #[test]
    fn debounce_generation_zero_is_not_special() {
        // A buffer whose generation wraps or starts at 0 must still be
        // able to schedule work once it moves off it.
        let mut d = Debounced::default();
        d.check(0);
        assert!(!d.is_due(NONE), "generation 0 matches the initial state");
        d.check(1);
        assert!(d.is_due(NONE));
    }
}
