//! Eat's alt-screen view, mounted through `edit::mount`.
//!
//! The keymap and the terminal session live in [`super::viewer`]; what
//! stays here is the view itself: one [`Source`] in a read-only
//! `TextBuffer` in edit's textarea (cursor / scroll / selection /
//! mouse-wheel native). `r` loads the source again, `q` exits. A tick
//! drives the poll: static, it only raises the `M` (modified) status
//! when the source's probe says so; live (`-w`), it loads whenever the
//! source may have changed. The view never asks what kind of source it
//! has: a load is started and polled, and lands when it lands. The model
//! of both modes is in `doc/spec/eat-viewer.fizz`. `R` switches between them.
//!
//! In a listing the keys move a selected row instead, and Enter opens it
//! as a view of its own on top ([`Stack`]); Esc goes back. Right and Left
//! open and close its directory in place ([`View::expand`]). On a file Right
//! opens a preview in a pane next to the listing, and Left closes it.
//!
//! Long lines wrap by default (`--wrap`); `w` toggles, and outside a
//! listing Left/Right (or `h`/`l`) scroll horizontally while wrap is off.

use std::cell::Cell;
use std::io;
use std::ops::{ControlFlow, Range};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use lsh::runtime::Language;

use crate::buffer::{RcTextBuffer, TextBuffer, TopRow};
use crate::eat::detect::{resolve_language, resolve_language_with};
use crate::eat::listing::{self, Node};
use crate::eat::route::SourceSpec;
use crate::eat::source::{Content, Load, Probe, Snapshot, Source};
use crate::eat::viewer::{self, ViewerKey};
use crate::framebuffer::IndexedColor;
use crate::helpers::{CoordType, Point, Size};
use crate::mount;
use crate::oklab::StraightRgba;
use crate::tui::Context;

/// The header's one marker slot. `Modified` is the probe noticing a
/// change behind the viewer; `Note` is what the last load had to say --
/// a command that did not exit 0, or a source that could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Marker {
    None,
    Modified,
    Note(String),
}

/// How a piece of the header is coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Plain,
    Dim,
    Modified,
    Failed,
}

/// How the view ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Quit,
    /// `e`: open the file in the editor, at the logical line on the top
    /// row of the view.
    Edit {
        path: PathBuf,
        line: CoordType,
    },
}

/// How often the loop wakes while a load is in flight, so its result
/// lands promptly. Idle, the poll interval rules.
const RUN_POLL: Duration = Duration::from_millis(100);

/// How long a freshly started load is given to land before the view
/// shows the `*` status: a `cat` lands inside this and never flashes.
const RUN_GRACE: Duration = Duration::from_millis(40);

/// The same for a directory about to be shown for the first time: there is
/// nothing to look at meanwhile, and its git column takes longer than a
/// [`RUN_GRACE`] in any repository of some size. Opening one in place gets
/// as long, so that the next key finds its entries there.
const LISTING_GRACE: Duration = Duration::from_millis(400);

/// How often a static view asks its source whether it changed.
const STATIC_POLL: Duration = Duration::from_secs(2);

/// The narrowest window that is split in two for a preview.
const SPLIT_MIN: CoordType = 80;

/// What the command line had to say about how sources are shown.
#[derive(Clone)]
pub(crate) struct Options {
    /// `-l`, already known to name a language.
    pub(crate) language: Option<String>,
    pub(crate) numbers: bool,
    pub(crate) use_color: bool,
    pub(crate) wrap: bool,
    /// `-w`: views start out live.
    pub(crate) live: bool,
    /// How often a live view polls, `-w`'s value or its default.
    pub(crate) interval: Duration,
    pub(crate) listing: listing::Opts,
}

/// One source on screen, and everything the reader did to it.
///
/// Live (`-w`, or `R` since), every interval the source is probed and,
/// unless the probe says nothing changed, loaded again as if `r` had been
/// pressed. Static, the
/// probe only raises the `M` (modified) status, and a source without a
/// probe is not touched until `r`.
///
/// A load may take time (commands and listings run in the background): the view
/// paints at once with the `*` status in the header, keeps answering keys,
/// and shows the result when it lands. One load at a time; a poll or `r`
/// that finds one in flight does nothing.
struct View {
    source: Source,
    label: String,
    /// What `e` hands to the editor when the source is a file.
    file: Option<PathBuf>,
    /// What the rows stand for when the source is a directory.
    rows: Option<Rows>,
    opened: Opened,
    /// Why the selected row could not be opened, until another key.
    refused: Option<String>,
    buf: RcTextBuffer,
    /// `None` when nothing but the content can settle the language (a
    /// command's output with no `-l`); it is then sniffed off the first
    /// load.
    lang: Option<&'static Language>,
    numbers: bool,
    wrap: bool,
    live: bool,
    interval: Duration,
    marker: Marker,
    /// The first load has yet to land; failing, it leaves nothing to show.
    first_pending: bool,
    next_poll: Instant,
    header: Vec<(Tone, String)>,
    /// The textarea's visual scroll offset: as last painted, plus the
    /// vertical scroll asked for since.
    offset: Point,
    /// The height of the text on screen.
    body_h: CoordType,
    /// The selection was moved, and has to be on screen in the next frame.
    revealing: bool,
    /// What the rows were laid out for in the last frame, and whether the
    /// selected one was on screen.
    laid_out: (CoordType, CoordType, bool),
    selection_shown: bool,
}

/// How the reader got to a view, which settles how they leave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opened {
    /// From the command line. There is nothing to go back to.
    First,
    /// With Enter, over the listing.
    Entered,
    /// With Right, in a window too narrow to split: over the listing too.
    Stepped,
    /// With Right, in a pane next to the listing.
    Beside,
}

impl Opened {
    /// Left goes back from what Right opened.
    fn by_right(self) -> bool {
        matches!(self, Opened::Stepped | Opened::Beside)
    }
}

/// A listing's entries, in row order, and which one is selected.
#[derive(Default)]
struct Rows {
    nodes: Vec<Node>,
    at: usize,
}

impl Rows {
    fn selected(&self) -> Option<&Node> {
        self.nodes.get(self.at)
    }

    /// Whether the selected row has its entries listed under it.
    fn has_children(&self) -> bool {
        let depth = |at| self.nodes.get(at).map(|n: &Node| n.depth);
        depth(self.at + 1) > depth(self.at)
    }

    /// How far up the row is that the selected one is listed under.
    fn to_parent(&self) -> Option<CoordType> {
        let depth = self.selected()?.depth;
        let up = self.nodes[..self.at].iter().rev().position(|n| n.depth < depth)?;
        Some(-(up as CoordType) - 1)
    }

    /// Move the selection, stopping at either end.
    fn step(&mut self, by: CoordType) {
        self.at = self.at.saturating_add_signed(by).min(self.nodes.len().saturating_sub(1));
    }

    /// The same directory listed again: the selection stays on its entry
    /// wherever that is now, a chain it became part of or what is left of its
    /// own included. If it is gone, on whatever took its row.
    fn replace(&mut self, nodes: Vec<Node>) {
        let kept = self.selected().and_then(|was| {
            let on_row = |a: &Node, b: &Node| a.dirs().any(|dir| dir == b.path);
            nodes
                .iter()
                .position(|n| n.path == was.path)
                .or_else(|| nodes.iter().position(|n| on_row(n, was)))
                .or_else(|| nodes.iter().position(|n| on_row(was, n)))
        });
        self.nodes = nodes;
        self.at = kept.unwrap_or(self.at);
        self.step(0);
    }
}

/// What a key asks of the loop around the view.
enum Step {
    Stay,
    Leave(Outcome),
    Open(PathBuf),
    /// Right on something that is not a directory.
    Preview(PathBuf),
    /// Enter in a preview: have it take the whole window.
    Zoom,
    Back,
}

/// A row's path as something to open. Anything but a file or a directory
/// is refused, since reading a pipe or a device may never end.
fn spec_of(path: &Path) -> io::Result<SourceSpec> {
    // Listing `.` gives `./name`.
    let path = path.strip_prefix(".").unwrap_or(path).to_path_buf();
    let meta = std::fs::metadata(&path)?;
    if meta.is_dir() {
        Ok(SourceSpec::Dir(path))
    } else if meta.is_file() {
        // Refused here if it can't be read, before `e` leaves for the editor.
        std::fs::File::open(&path)?;
        Ok(SourceSpec::File(path))
    } else {
        Err(io::Error::other("not a regular file"))
    }
}

impl View {
    /// Open `spec` and start its first load. A source that cannot be
    /// started or read at all is an error, as there is nothing to show. One
    /// that is slow lands later, under the `*` status, and is still the
    /// first.
    fn open(spec: SourceSpec, opts: &Options) -> Result<View, String> {
        let unknown = |name: String| format!("unknown language '{name}'");
        let lang = match (&spec, opts.language.as_deref()) {
            // A listing paints its own colours; no language gets a say.
            (SourceSpec::Dir(_), _) => Some(lsh_defs::PLAIN),
            (SourceSpec::File(path), name) => Some(resolve_language(path, name).map_err(unknown)?),
            (_, None) => None,
            (_, name) => Some(resolve_language_with(None, name, Vec::new).map_err(unknown)?),
        };
        // A command is a spawn per poll, not a stat, and so is a listing
        // (its git column): fifty of these at 50ms would be a core. The
        // floor is a quarter second, said in the header.
        let floor = match &spec {
            SourceSpec::Command(_) | SourceSpec::Dir(_) => Duration::from_millis(250),
            SourceSpec::File(_) | SourceSpec::Stdin => Duration::ZERO,
        };
        let grace = match &spec {
            SourceSpec::Dir(_) => LISTING_GRACE,
            _ => RUN_GRACE,
        };
        let file = match &spec {
            SourceSpec::File(path) => Some(path.clone()),
            SourceSpec::Command(_) | SourceSpec::Dir(_) | SourceSpec::Stdin => None,
        };
        let rows = matches!(spec, SourceSpec::Dir(_)).then(Rows::default);
        let buf = TextBuffer::new_rc(false).map_err(|e| format!("text buffer: {e:?}"))?;
        {
            let mut b = buf.borrow_mut();
            if let Some(lang) = lang {
                b.set_language(lang);
            }
            b.set_margin_enabled(opts.numbers);
            b.set_word_wrap(opts.wrap);
            b.set_read_only(true);
            b.set_viewport_is_place(true);
        }
        let source = Source::new(spec, opts.listing);
        let label = source.label();
        let mut view = View {
            source,
            label,
            file,
            rows,
            opened: Opened::First,
            refused: None,
            buf,
            lang,
            numbers: opts.numbers,
            wrap: opts.wrap,
            live: opts.live,
            interval: opts.interval.max(floor),
            marker: Marker::None,
            first_pending: true,
            next_poll: Instant::now(),
            header: Vec::new(),
            offset: Point::default(),
            body_h: 0,
            revealing: false,
            laid_out: Default::default(),
            selection_shown: false,
        };
        view.source.start()?;
        if let Some(load) = view.source.wait_up_to(grace) {
            view.land(load)?;
        }
        view.polled();
        view.refresh_header();
        Ok(view)
    }

    /// A landed load into the buffer, and what it had to say into the
    /// marker. Only the first one is an error when it fails.
    fn land(&mut self, load: Result<Load, String>) -> Result<(), String> {
        let nodes = match &load {
            Ok(Load::New(Snapshot { content: Content::Rows(rows), .. })) => {
                Some(rows.iter().map(|row| row.node.clone()).collect())
            }
            _ => None,
        };
        let before = self.buf.borrow().marked_rows();
        let landed = load_into(&self.buf, load, &mut self.lang, self.numbers, self.wrap);
        if landed.is_err() {
            self.source.forget();
        }
        self.marker = if std::mem::take(&mut self.first_pending) {
            landed?
        } else {
            landed.unwrap_or_else(Marker::Note)
        };
        if let (Some(rows), Some(nodes)) = (&mut self.rows, nodes) {
            rows.replace(nodes);
            self.mark_selected();
            // In a listing the selected row is the reader's place, if it
            // was on screen: rows coming and going above it scroll by.
            let mut b = self.buf.borrow_mut();
            if let (Some(before), Some(now)) = (before, b.marked_rows())
                && before.start < self.offset.y + self.body_h
                && before.end > self.offset.y
            {
                // It can be shorter than what was scrolled off it.
                let top = (self.offset.y + now.start - before.start).min(now.end - 1);
                b.request_scroll_delta_y(top - self.offset.y);
                self.offset.y = top;
            }
        }
        Ok(())
    }

    fn mark_selected(&mut self) {
        let line = self.rows.as_ref().filter(|r| r.selected().is_some()).map(|r| r.at);
        self.buf.borrow_mut().set_marked_line(line.map(|at| at as CoordType));
    }

    /// The scroll offset nearest to the current one that has all of `rows`
    /// on screen, or the top of them if they are taller than that.
    fn offset_showing(&self, rows: &Range<CoordType>) -> CoordType {
        self.offset.y.clamp((rows.end - self.body_h).min(rows.start), rows.start)
    }

    /// Move a listing's selection and scroll just far enough to show it.
    /// False if there is none to move.
    fn select(&mut self, by: CoordType) -> bool {
        let Some(rows) = &mut self.rows else { return false };
        rows.step(by);
        self.mark_selected();
        let mut b = self.buf.borrow_mut();
        if let Some(marked) = b.marked_rows() {
            let top = self.offset_showing(&marked);
            b.request_scroll_delta_y(top - self.offset.y);
            self.offset.y = top;
            self.revealing = true;
        }
        true
    }

    /// Put the view on screen in place of one scrolled to column `x`: the
    /// textarea is the same one, and brings its offset along.
    fn show(&mut self, x: CoordType) {
        let mut b = self.buf.borrow_mut();
        let (top, _) = b.resolve_visual_pos(Point { x: 0, y: self.offset.y });
        b.request_top_row(TopRow::At(top));
        b.request_scroll_delta_x(self.offset.x - x);
    }

    fn refuse(&mut self, why: String) {
        self.refused = Some(why);
        self.refresh_header();
    }

    /// Start a load and give it `grace` to land. A source that cannot be
    /// started is a load that failed.
    fn reload(&mut self, grace: Duration) -> Result<(), String> {
        let started = self.source.start();
        self.settle(started, grace)
    }

    fn settle(&mut self, started: Result<(), String>, grace: Duration) -> Result<(), String> {
        let load = match started {
            Ok(()) => self.source.wait_up_to(grace),
            Err(note) => Some(Err(note)),
        };
        load.map_or(Ok(()), |load| self.land(load))
    }

    /// Right: list the selected directory's entries under it, or step to
    /// the first of them if they are. Anything else is previewed.
    fn expand(&mut self) -> Step {
        let Some(rows) = &self.rows else { return Step::Stay };
        if rows.has_children() && !self.folding() {
            self.select(1);
            return Step::Stay;
        }
        let Some(node) = rows.selected().cloned() else { return Step::Stay };
        if node.open.is_none() {
            return Step::Preview(node.path);
        }
        match std::fs::read_dir(&node.path) {
            Ok(_) if node.open == Some(true) && !self.folding() => {}
            Ok(_) => self.fold(&node, true),
            Err(e) => self.refuse(refusal(&node.path, &e.to_string())),
        }
        Step::Stay
    }

    /// Left: close the selected directory, or step to the row this one is
    /// listed under if there is nothing to close.
    fn collapse(&mut self) {
        let Some(rows) = &self.rows else { return };
        if (rows.has_children() || self.folding())
            && let Some(node) = rows.selected().cloned()
        {
            self.fold(&node, false);
        } else if let Some(up) = rows.to_parent() {
            self.select(up);
        }
    }

    /// The selected directory was opened or closed, and the rows don't show
    /// it yet.
    fn folding(&self) -> bool {
        self.rows.as_ref().and_then(Rows::selected).is_some_and(|node| {
            node.open.is_some_and(|open| self.source.folded(node) == Some(!open))
        })
    }

    fn fold(&mut self, node: &Node, open: bool) {
        let started = self.source.fold(node, open);
        // Waited for once, not by every press of a held key.
        let grace = if started == Ok(false) { Duration::ZERO } else { LISTING_GRACE };
        // There are rows, so the first load has landed and a failure is a
        // note.
        let _ = self.settle(started.map(|_| ()), grace);
        self.select(0);
        self.refresh_header();
    }

    fn on_key(&mut self, key: ViewerKey, ctx: &mut Context) -> Step {
        if self.refused.take().is_some() {
            self.refresh_header();
        }
        let page = (self.body_h - 1).max(1);
        // In a listing the keys that scroll move the selection, or open and
        // close it.
        let selects = match key {
            ViewerKey::ScrollLines(d) => self.select(d),
            ViewerKey::ScrollPages(p) => self.select(p * page),
            ViewerKey::ToTop => self.select(CoordType::MIN),
            ViewerKey::ToBottom => self.select(CoordType::MAX),
            _ => false,
        };
        if selects {
            return Step::Stay;
        }
        if let ViewerKey::ScrollColumns(d) = key {
            if self.rows.is_some() {
                ctx.needs_rerender();
                if d > 0 {
                    return self.expand();
                }
                self.collapse();
                return Step::Stay;
            }
            if d < 0 && self.offset.x == 0 && self.opened.by_right() {
                return Step::Back;
            }
        }
        let selected = self.rows.as_ref().and_then(Rows::selected).map(|n| &n.path);
        let mut b = self.buf.borrow_mut();
        match key {
            ViewerKey::Quit => return Step::Leave(Outcome::Quit),
            ViewerKey::Escape if self.opened == Opened::First => return Step::Leave(Outcome::Quit),
            ViewerKey::Back if self.opened == Opened::First => {}
            ViewerKey::Escape | ViewerKey::Back => return Step::Back,
            ViewerKey::Open => {
                if let Some(path) = selected {
                    return Step::Open(path.clone());
                }
                if self.opened == Opened::Beside {
                    return Step::Zoom;
                }
            }
            ViewerKey::Edit => {
                if let Some(path) = selected {
                    match spec_of(path) {
                        Ok(SourceSpec::File(path)) => {
                            return Step::Leave(Outcome::Edit { path, line: 0 });
                        }
                        Ok(_) => {}
                        Err(e) => {
                            let why = refusal(path, &e.to_string());
                            drop(b);
                            self.refuse(why);
                        }
                    }
                } else if let Some(path) = &self.file {
                    let (top, _) = b.resolve_visual_pos(Point { x: 0, y: self.offset.y });
                    return Step::Leave(Outcome::Edit { path: path.clone(), line: top.y });
                }
            }
            ViewerKey::Copy => b.copy(ctx.clipboard_mut()),
            ViewerKey::SelectAll => b.select_all(),
            ViewerKey::ToggleWrap => {
                self.wrap = !self.wrap;
                // The toggle asks to show the cursor, which here is not
                // the reader's place: keep the top line on top instead.
                let (top, _) = b.resolve_visual_pos(Point { x: 0, y: self.offset.y });
                b.set_word_wrap(self.wrap);
                b.request_top_row(TopRow::At(top));
                drop(b);
                self.refresh_header();
                ctx.needs_rerender();
            }
            ViewerKey::ToggleLive => {
                drop(b);
                self.toggle_live();
                ctx.needs_rerender();
            }
            // A load already in flight is the reload; nothing more.
            ViewerKey::Reload if self.source.is_running() => {}
            ViewerKey::Reload => {
                drop(b);
                // Past the first load, which was in flight until it landed,
                // a failure is a note.
                let _ = self.reload(RUN_GRACE);
                self.polled();
                self.refresh_header();
                ctx.needs_rerender();
            }
            ViewerKey::ScrollLines(d) => b.request_scroll_delta_y(d),
            ViewerKey::ScrollPages(p) => b.request_scroll_delta_y(p * page),
            ViewerKey::ScrollColumns(d) => b.request_scroll_delta_x(d),
            ViewerKey::ToTop => {
                let n = b.visual_line_count();
                b.request_scroll_delta_y(-n);
            }
            ViewerKey::ToBottom => {
                b.cursor_move_to_logical(Point::MAX);
                b.request_scroll_to_tail();
            }
        }
        Step::Stay
    }

    /// Turned on, the source is polled at once: what the static view had
    /// only marked as modified is loaded.
    fn toggle_live(&mut self) {
        self.live = !self.live;
        self.polled();
        if self.live {
            self.next_poll = Instant::now();
        }
        self.refresh_header();
    }

    /// Take in a load that has landed, and poll the source when that is
    /// due. True if there is something new to paint; an error if the first
    /// load failed.
    fn tick(&mut self) -> Result<bool, String> {
        let mut touched = false;

        // Checked every frame, and frames come every RUN_POLL while a load
        // is in flight.
        if let Some(load) = self.source.poll() {
            self.land(load)?;
            self.polled();
            touched = true;
        }

        // The poll, an interval after the last one finished. Live, anything
        // but a clean "unchanged" is loaded again. Static, the probe only
        // moves the marker, and a source without one is left alone (there
        // is nothing cheap to ask it).
        if !self.source.is_running() && Instant::now() >= self.next_poll {
            let before = self.marker.clone();
            match (self.live, self.source.probe()) {
                (true, Probe::Changed | Probe::Unknown) => {
                    self.reload(Duration::ZERO)?;
                    touched = true;
                }
                (false, Probe::Unknown) => {}
                (_, _) if matches!(self.marker, Marker::Note(_)) => {}
                (false, Probe::Changed) => self.marker = Marker::Modified,
                (_, Probe::Unchanged) => self.marker = Marker::None,
            }
            touched |= self.marker != before;
            // Counted from here, or a listing slower than the interval
            // would find the next poll due in the frame that follows.
            self.polled();
        }

        if touched {
            self.refresh_header();
        }
        Ok(touched)
    }

    /// The next poll is an interval from now.
    fn polled(&mut self) {
        let interval = if self.live { self.interval } else { STATIC_POLL };
        self.next_poll = Instant::now() + interval;
    }

    /// When the loop has to wake for [`View::tick`], input or not.
    fn next_wake(&self) -> Instant {
        if self.source.is_running() { Instant::now() + RUN_POLL } else { self.next_poll }
    }

    /// Nothing moves with the state of the view: live or not only ticks a
    /// box, and the status is one letter (`*` a load is running, `E` the last one failed, `M` modified
    /// on disk), since with a live view it flips all the time. A note's text
    /// leads so a long path cannot push it off a narrow screen; it only
    /// changes when a load's outcome does.
    fn refresh_header(&mut self) {
        let mut header = Vec::new();
        if let (Some(note), _) | (None, Marker::Note(note)) = (&self.refused, &self.marker) {
            header.push((Tone::Failed, format!("[{note}] ")));
        }
        header.push((Tone::Plain, self.label.clone()));
        header.push((Tone::Dim, format!(" @ {} ", format_clock())));
        header.push(match self.marker {
            _ if self.source.is_running() => (Tone::Dim, "*".into()),
            Marker::Note(_) => (Tone::Failed, "E".into()),
            Marker::Modified => (Tone::Modified, "M".into()),
            Marker::None => (Tone::Dim, " ".into()),
        });

        let ticked = |on| if on { "[x]" } else { "[ ]" };
        let live = format!("live {} {}", format_interval(self.interval), ticked(self.live));
        let wrap = format!("wrap {}", ticked(self.wrap));
        let listing = self.rows.is_some();
        for (there, key, what) in [
            (true, "q", "quit"),
            (true, "R", &*live),
            (self.opened == Opened::Entered, "esc", "back"),
            (self.opened.by_right(), "left", "back"),
            (self.opened == Opened::Beside, "enter", "full"),
            (listing, "enter", "open"),
            (listing, "left/right", "fold"),
            (listing || self.file.is_some(), "e", "edit"),
            (true, "r", "reload"),
            (true, "w", &*wrap),
        ] {
            if there {
                header.push((Tone::Plain, format!("  {key}")));
                header.push((Tone::Dim, format!(" {what}")));
            }
        }
        // Names and a command's stderr can hold anything.
        for (_, text) in &mut header {
            *text = listing::escape_controls(text).into_owned();
        }
        self.header = header;
    }

    fn draw_header(&self, ctx: &mut Context) {
        ctx.styled_label_begin("snapshot-header");
        for (tone, text) in &self.header {
            let color = match tone {
                Tone::Plain => StraightRgba::zero(),
                // Some palettes have bright black as good as the background.
                Tone::Dim => ctx.indexed_alpha(IndexedColor::Background, 1, 3),
                Tone::Modified => ctx.indexed(IndexedColor::Yellow),
                Tone::Failed => ctx.indexed(IndexedColor::Red),
            };
            ctx.styled_label_set_foreground(color);
            ctx.styled_label_add_text(text);
        }
        ctx.styled_label_end();
    }

    /// `node` names the textarea, which keeps its scroll offset from frame to
    /// frame under that name.
    fn draw_body(&mut self, ctx: &mut Context, node: &'static str) {
        // NB: no `inherit_focus()` -- unfocused textarea suppresses the
        // terminal cursor. mouse-wheel scroll still works (handled
        // pre-focus-check in textarea_handle_input).
        ctx.textarea(node, self.buf.clone());
        self.offset = ctx.textarea_scroll_offset();
        ctx.attr_intrinsic_size(Size { width: 0, height: self.body_h });

        let (rows, laid_out) = {
            let b = self.buf.borrow();
            (b.marked_rows(), (b.width(), self.body_h, self.wrap))
        };
        let Some(rows) = rows else {
            self.revealing = false;
            return;
        };
        let shown = self.offset_showing(&rows) == self.offset.y;
        // Rewrapped, or in a lower window, the rows above the selected one
        // can push it off.
        let relaid = std::mem::replace(&mut self.laid_out, laid_out) != laid_out;
        if relaid && (self.selection_shown || self.revealing) && !shown {
            self.select(0);
            ctx.needs_rerender();
            return;
        }
        if std::mem::take(&mut self.revealing) {
            crate::sanity_check!(
                a_moved_selection_is_on_screen,
                shown,
                "rows={rows:?} offset={} body_h={}",
                self.offset.y,
                self.body_h
            );
        }
        self.selection_shown = shown;
    }
}

/// The views the reader has opened from one another; the last is on
/// screen. The others hold still, neither polled nor drawn, until the
/// reader is back.
struct Stack {
    under: Vec<View>,
    top: View,
    /// A preview of the selected file of `top`, a listing, which is drawn
    /// and polled next to it. The keys are the pane's while there is one.
    pane: Option<View>,
    /// The view just gone back from. The previous frame's textarea still
    /// refers to its buffer, so it is kept until the next one.
    left: Option<View>,
}

impl Stack {
    fn new(top: View) -> Stack {
        Stack { under: Vec::new(), top, pane: None, left: None }
    }

    /// The view the keys go to, and the header is about.
    fn focused(&mut self) -> &mut View {
        self.pane.as_mut().unwrap_or(&mut self.top)
    }

    /// Open a listing's row, wrapped and live as the listing is.
    fn open(&mut self, path: &Path, how: Opened, opts: &Options) {
        let opts = Options { live: self.top.live, wrap: self.top.wrap, ..opts.clone() };
        let opened = match spec_of(path) {
            // A symlink to one, as any other row of a directory unfolds.
            Ok(SourceSpec::Dir(_)) if how.by_right() => return,
            Ok(spec) => View::open(spec, &opts),
            Err(e) => Err(e.to_string()),
        };
        match opened {
            Ok(mut view) => {
                view.opened = how;
                view.refresh_header();
                if how == Opened::Beside {
                    self.pane = Some(view);
                } else {
                    self.cover(view);
                }
            }
            Err(e) => self.top.refuse(refusal(path, &e)),
        }
    }

    /// Put `view` over the one on screen.
    fn cover(&mut self, mut view: View) {
        view.show(self.top.offset.x);
        self.under.push(std::mem::replace(&mut self.top, view));
    }

    /// The preview takes the whole window, as if opened with Enter.
    fn zoom(&mut self) {
        if let Some(mut view) = self.pane.take() {
            view.opened = Opened::Entered;
            view.refresh_header();
            self.cover(view);
        }
    }

    /// Out of the preview, or back to the view below. False if there is
    /// neither.
    fn back(&mut self) -> bool {
        if let Some(pane) = self.pane.take() {
            self.top.refresh_header();
            self.left = Some(pane);
            return true;
        }
        let Some(mut view) = self.under.pop() else { return false };
        view.show(self.top.offset.x);
        // From before it was covered, so what it brings may be old. A static
        // view has no poll to ask again.
        let loading = view.source.is_running();
        view.source.forget();
        if loading && let Err(note) = view.source.start() {
            view.marker = Marker::Note(note);
        }
        view.next_poll = Instant::now();
        view.refresh_header();
        self.left = Some(std::mem::replace(&mut self.top, view));
        true
    }

    fn on_key(&mut self, key: ViewerKey, ctx: &mut Context) -> Step {
        // The mouse can select in the listing next to a preview too.
        let selected = |view: &View| view.buf.borrow().has_selection();
        if key == ViewerKey::Copy
            && self.pane.as_ref().is_some_and(|pane| !selected(pane))
            && selected(&self.top)
        {
            return self.top.on_key(key, ctx);
        }
        self.focused().on_key(key, ctx)
    }

    fn set_body_height(&mut self, height: CoordType) {
        self.top.body_h = height;
        if let Some(pane) = &mut self.pane {
            pane.body_h = height;
        }
    }

    fn draw(&mut self, ctx: &mut Context) {
        self.focused().draw_header(ctx);
        let width = ctx.size().width;
        let right = if self.pane.is_some() { width / 2 } else { 0 };
        ctx.table_begin("snapshot-panes");
        ctx.table_set_columns(&[width - right, right]);
        ctx.table_next_row();
        self.top.draw_body(ctx, "snapshot-body");
        if let Some(pane) = &mut self.pane {
            pane.draw_body(ctx, "snapshot-preview");
        }
        ctx.table_end();
    }

    /// When the loop has to wake for [`Stack::tick`], input or not.
    fn next_wake(&self) -> Instant {
        let top = self.top.next_wake();
        self.pane.as_ref().map_or(top, |pane| top.min(pane.next_wake()))
    }

    /// [`View::tick`] for what is on screen. A view whose first load fails
    /// has nothing to show and closes; an error if it was the only one.
    fn tick(&mut self) -> Result<bool, String> {
        // A listing with a preview had a row to open, so its first load is
        // long over.
        let beside = self.pane.is_some() && self.top.tick()?;
        let e = match self.focused().tick() {
            Ok(touched) => return Ok(touched || beside),
            Err(e) => e,
        };
        let why = refusal(Path::new(&self.focused().label), &e);
        if !self.back() {
            return Err(e);
        }
        self.top.refuse(why);
        Ok(true)
    }
}

fn refusal(path: &Path, why: &str) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    format!("{}: {why}", name.to_string_lossy())
}

/// Show `spec` in the alt screen, mounted via [`crate::mount::mount`],
/// until the reader leaves it. Textarea handles cursor, scroll, selection
/// natively.
pub(crate) fn run(spec: SourceSpec, opts: &Options) -> io::Result<Outcome> {
    let label = Source::new(spec.clone(), opts.listing).label();
    let fail = |e: String| io::Error::other(format!("{label}: {e}"));
    let view = View::open(spec, opts).map_err(fail)?;

    let _session = viewer::ViewerSession::begin(opts.use_color)?;
    let wake_at = Rc::new(Cell::new(Some(view.next_wake())));
    let mount_opts = mount::MountOpts {
        wake_at: Some(wake_at.clone()),
        on_probe: Some(reflow_on_ambiguous_width(view.buf.clone())),
        ..Default::default()
    };
    let mut views = Stack::new(view);
    let mut outcome = Ok(Outcome::Quit);
    mount::mount(mount_opts, |ctx| -> ControlFlow<()> {
        views.left = None;
        let body_h = (ctx.size().height - 1).max(1);
        views.set_body_height(body_h);
        let mut keyed = false;

        // Keys are the viewer's, translated to scroll requests here. None
        // reach the textarea: a click focuses it, and a key or text it got
        // would scroll back to the cursor even though the write is refused.
        if let Some(k) = ctx.keyboard_input()
            && let Some(key) = viewer::classify(k)
        {
            ctx.set_input_consumed();
            let step = views.on_key(key, ctx);
            keyed = true;
            match step {
                Step::Stay => {}
                Step::Leave(how) => {
                    outcome = Ok(how);
                    return ControlFlow::Break(());
                }
                Step::Open(path) => views.open(&path, Opened::Entered, opts),
                Step::Preview(path) => {
                    let splits = ctx.size().width >= SPLIT_MIN;
                    let how = if splits { Opened::Beside } else { Opened::Stepped };
                    views.open(&path, how, opts);
                }
                Step::Zoom => views.zoom(),
                Step::Back => _ = views.back(),
            }
            views.set_body_height(body_h);
        }
        if ctx.has_typed_input() {
            ctx.set_input_consumed();
        }

        // Not in the frame of a key: a load landing in it would scroll from
        // an offset the textarea has yet to take on.
        let ticked = if keyed { Ok(true) } else { views.tick() };
        match ticked {
            Ok(false) => {}
            Ok(true) => ctx.needs_rerender(),
            Err(e) => {
                outcome = Err(e);
                return ControlFlow::Break(());
            }
        }
        wake_at.set(Some(views.next_wake()));

        views.draw(ctx);
        ControlFlow::Continue(())
    })?;
    outcome.map_err(fail)
}

/// A landed load into the buffer, keeping the viewport. Returns the
/// marker to show: what the load had to say, or none. An unchanged load
/// leaves the buffer alone, it already shows the content. A load that
/// failed, or a read that does, is the error.
fn load_into(
    buf: &RcTextBuffer,
    load: Result<Load, String>,
    lang: &mut Option<&'static Language>,
    show_numbers: bool,
    wrap: bool,
) -> Result<Marker, String> {
    let snapshot = match load {
        Err(note) => return Err(note),
        Ok(Load::Unchanged(failure)) => return Ok(note_of(failure)),
        Ok(Load::New(snapshot)) => snapshot,
    };
    let mut b = buf.borrow_mut();
    b.set_read_only(false);
    let read = match snapshot.content {
        Content::Reader { mut reader, size_hint } => b.read_from(&mut *reader, size_hint),
        Content::Bytes(bytes) => b.read_from(&mut &bytes[..], Some(bytes.len())),
        // The rows bring their own colours; the load clears the previous
        // set, so they go on after it.
        Content::Rows(rows) => {
            let mut text = String::new();
            for row in &rows {
                text.push_str(&row.text);
                text.push('\n');
            }
            let read = b.read_from(&mut text.as_bytes(), Some(text.len()));
            b.set_pinned_highlights(Some(rows.iter().map(|r| r.pinned()).collect()));
            read
        }
    };
    let marker = read.map(|()| {
        b.set_margin_enabled(show_numbers);
        b.set_word_wrap(wrap);
        b.request_scroll_bound_to_tail();
        if lang.is_none() {
            *lang = Some(settle_language(&mut b));
        }
        note_of(snapshot.failure)
    });
    b.set_read_only(true);
    marker.map_err(|e| e.to_string())
}

fn note_of(failure: Option<crate::eat::source::Failure>) -> Marker {
    match failure {
        Some(f) => Marker::Note(f.note()),
        None => Marker::None,
    }
}

/// Sniff the language off the buffer's head: a command's output has no
/// path to go by.
fn settle_language(b: &mut TextBuffer) -> &'static Language {
    let head = b.read_forward(0);
    let head = head[..head.len().min(4096)].to_vec();
    let lang = lsh_defs::detect::resolve(None, lsh_defs::detect::NO_USER_ASSOCIATIONS, || head);
    b.set_language(lang);
    lang
}

/// `MountOpts::on_probe` callback: reflow the buffer iff the probed
/// ambiguous width differs from the one it was measured at.
///
/// The view reads the source into a `TextBuffer` before mounting. `mount`
/// applies the probed width globally, but already-measured content keeps
/// its stale wrap points until something recomputes them.
fn reflow_on_ambiguous_width(buf: RcTextBuffer) -> mount::ProbeCallback {
    let measured_at = crate::unicode::ambiguous_width();
    Box::new(move |probe| {
        if probe.ambiguous_width as usize != measured_at {
            buf.borrow_mut().reflow();
        }
    })
}

/// `1s`, or `1500ms` when it isn't whole seconds.
fn format_interval(interval: Duration) -> String {
    match interval.as_millis() {
        ms if ms % 1000 == 0 => format!("{}s", ms / 1000),
        ms => format!("{ms}ms"),
    }
}

/// approximate hh:mm:ss using system time. avoids a chrono dep.
fn format_clock() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    format!("{h:02}:{m:02}:{s:02}")
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    struct Broken;

    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("gone"))
        }
    }

    fn broken() -> Result<Load, String> {
        let content = Content::Reader { reader: Box::new(Broken), size_hint: None };
        Ok(Load::New(Snapshot { content, failure: None }))
    }

    fn opts() -> Options {
        Options {
            language: None,
            numbers: false,
            use_color: false,
            wrap: false,
            live: false,
            interval: Duration::from_secs(3600),
            listing: listing::Opts::default(),
        }
    }

    fn text(view: &View) -> String {
        String::from_utf8_lossy(view.buf.borrow().read_forward(0)).into_owned()
    }

    fn header(view: &View) -> String {
        view.header.iter().map(|(_, text)| text.as_str()).collect()
    }

    /// The status letter, right after the clock.
    fn status(view: &View) -> String {
        view.header
            .iter()
            .skip_while(|(_, text)| !text.starts_with(" @ "))
            .nth(1)
            .unwrap()
            .1
            .clone()
    }

    fn scratch_file(tag: &str) -> PathBuf {
        let name = format!("eat-view-{tag}-{}", std::process::id());
        std::env::temp_dir().join(name)
    }

    #[test]
    fn a_failed_read_is_an_error_on_the_first_load_and_a_note_after() {
        let spec = SourceSpec::File(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml").into());
        let mut view = View::open(spec, &opts()).unwrap();
        assert!(view.land(broken()).is_ok());
        assert!(matches!(view.marker, Marker::Note(_)));
        assert!(view.buf.borrow().is_read_only());
        for load in [broken(), Err("gone".into())] {
            view.first_pending = true;
            assert!(view.land(load).is_err());
        }
        assert!(View::open(SourceSpec::File("/nonexistent/x".into()), &opts()).is_err());
    }

    #[test]
    fn turning_live_on_loads_what_the_static_view_had_marked() {
        let path = scratch_file("toggle");
        std::fs::write(&path, "one\n").unwrap();
        let mut view = View::open(SourceSpec::File(path.clone()), &opts()).unwrap();
        let due = |view: &mut View| {
            view.next_poll = Instant::now();
            view.tick().unwrap()
        };
        std::fs::write(&path, "one\ntwo\n").unwrap();
        assert!(due(&mut view));
        assert_eq!((&view.marker, text(&view).as_str()), (&Marker::Modified, "one\n"));

        view.toggle_live();
        assert!(view.tick().unwrap(), "no poll until the interval was up");
        assert_eq!((&view.marker, text(&view).as_str()), (&Marker::None, "one\ntwo\n"));
        assert!(header(&view).contains("R live 3600s [x]"), "{}", header(&view));

        // off again, a change is only marked.
        view.toggle_live();
        assert!(header(&view).contains("R live 3600s [ ]"), "{}", header(&view));
        std::fs::write(&path, "three\n").unwrap();
        assert!(!view.tick().unwrap(), "turning live off polled");
        assert!(due(&mut view));
        assert_eq!((&view.marker, text(&view).as_str()), (&Marker::Modified, "one\ntwo\n"));

        // a file put back as it was leaves nothing to load, or to mark.
        view.source.start().unwrap();
        let _ = view.source.poll();
        view.toggle_live();
        assert!(view.tick().unwrap());
        assert_eq!(view.marker, Marker::None);
        std::fs::remove_file(&path).unwrap();
    }

    fn nodes(names: &[&str]) -> Vec<Node> {
        names.iter().map(|n| Node { path: n.into(), ..Node::default() }).collect()
    }

    fn selected(rows: &Rows) -> Option<&Path> {
        rows.selected().map(|n| &*n.path)
    }

    #[test]
    fn a_selection_stays_on_its_entry_when_the_rows_change() {
        let mut rows = Rows { nodes: nodes(&["a", "b", "c", "d"]), at: 2 };
        rows.replace(nodes(&["a", "aa", "b", "c", "d"]));
        assert_eq!(selected(&rows), Some(Path::new("c")));
        rows.replace(nodes(&["c", "d"]));
        assert_eq!(rows.at, 0);
        // gone, the row that took its place.
        rows.replace(nodes(&["d", "e"]));
        assert_eq!(rows.at, 0);
        rows.at = 1;
        rows.replace(nodes(&["d"]));
        assert_eq!(selected(&rows), Some(Path::new("d")));
        rows.replace(Vec::new());
        assert_eq!(selected(&rows), None);
        rows.step(1);
        rows.replace(nodes(&["x", "y"]));
        assert_eq!(selected(&rows), Some(Path::new("x")));
    }

    #[test]
    fn a_selection_stays_on_a_directory_that_joins_or_leaves_a_chain() {
        let node = |path: &str, chain| Node { path: path.into(), chain, ..Node::default() };
        let mut rows = Rows { nodes: vec![node("a", 0), node("z", 0)], at: 0 };
        rows.replace(vec![node("0", 0), node("a/b", 1), node("z", 0)]);
        assert_eq!(selected(&rows), Some(Path::new("a/b")));
        rows.replace(vec![node("a", 0), node("z", 0)]);
        assert_eq!(selected(&rows), Some(Path::new("a")));
        rows.replace(vec![node("a/b", 1), node("z", 0)]);
        rows.replace(vec![node("a", 0), node("a/b/c", 1), node("z", 0)]);
        assert_eq!(selected(&rows), Some(Path::new("a/b/c")));
        // the entry itself, where both are listed.
        rows.replace(vec![node("a/b", 1)]);
        rows.replace(vec![node("a", 0), node("a/b", 0)]);
        assert_eq!(rows.at, 1);
    }

    #[test]
    fn a_selection_stops_at_either_end() {
        let mut rows = Rows { nodes: nodes(&["a", "b", "c"]), at: 0 };
        for (by, at) in [(-1, 0), (1, 1), (CoordType::MAX, 2), (1, 2), (-5, 0), (CoordType::MIN, 0)]
        {
            rows.step(by);
            assert_eq!(rows.at, at, "after {by}");
        }
    }

    #[test]
    fn directories_open_and_close_in_place() {
        let dir = scratch_file("fold");
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["a/b/c", "a/b/d", "empty"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::write(dir.join("a/b/c/f"), "").unwrap();
        std::fs::write(dir.join("z"), "").unwrap();
        let mut view = View::open(SourceSpec::Dir(dir.clone()), &opts()).unwrap();
        view.body_h = 10;
        if view.first_pending {
            view.reload(Duration::from_secs(5)).unwrap();
        }
        let at = |view: &View| {
            let rows = view.rows.as_ref().unwrap();
            let rel = selected(rows).unwrap().strip_prefix(&dir).unwrap().to_path_buf();
            (rel.display().to_string(), rows.nodes.len())
        };
        type Press = fn(&mut View);
        let (right, left): (Press, Press) = (|view| _ = view.expand(), View::collapse);
        let down: Press = |view| _ = view.select(1);
        for (i, (press, path, rows)) in [
            (left, "a/b", 3),
            (right, "a/b", 5),
            (right, "a/b/c", 5),
            (right, "a/b/c", 6),
            (right, "a/b/c/f", 6),
            (right, "a/b/c/f", 6),
            (left, "a/b/c", 6),
            (left, "a/b/c", 5),
            (left, "a/b", 5),
            (left, "a/b", 3),
            (down, "empty", 3),
            // nothing to show, so nothing to close or to step to.
            (right, "empty", 3),
            (right, "empty", 3),
            (left, "empty", 3),
            (down, "z", 3),
            (right, "z", 3),
            (left, "z", 3),
        ]
        .into_iter()
        .enumerate()
        {
            press(&mut view);
            assert_eq!(at(&view), (path.to_string(), rows), "press {i}");
        }

        // the other way before the rows are there to go by.
        let node = view.rows.as_ref().unwrap().nodes[0].clone();
        view.select(CoordType::MIN);
        view.source.fold(&node, true).unwrap();
        view.collapse();
        assert_eq!(at(&view), ("a/b".to_string(), 3));
        view.expand();
        view.source.fold(&node, false).unwrap();
        view.expand();
        assert_eq!(at(&view), ("a/b".to_string(), 5));
        view.collapse();

        // the chain comes apart, and stays open.
        view.select(CoordType::MIN);
        view.expand();
        std::fs::write(dir.join("a/new"), "").unwrap();
        view.reload(Duration::from_secs(5)).unwrap();
        assert_eq!(at(&view), ("a/b".to_string(), 7));

        // and closed as a whole when it is whole again, with nothing in flight.
        let a = Node { path: dir.join("a"), ..Node::default() };
        view.source.fold(&a, false).unwrap();
        std::fs::remove_file(dir.join("a/new")).unwrap();
        view.reload(Duration::from_secs(5)).unwrap();
        view.reload(Duration::from_secs(5)).unwrap();
        assert_eq!((at(&view), view.folding()), (("a/b".to_string(), 3), false));

        // a file in place of a directory that was open has nothing to close.
        view.expand();
        view.expand();
        view.expand();
        assert_eq!(at(&view), ("a/b/c".to_string(), 6));
        std::fs::remove_dir_all(dir.join("a/b/c")).unwrap();
        std::fs::write(dir.join("a/b/c"), "").unwrap();
        view.reload(Duration::from_secs(5)).unwrap();
        view.collapse();
        assert_eq!(at(&view), ("a/b".to_string(), 5));

        std::fs::remove_dir_all(dir.join("empty")).unwrap();
        view.select(CoordType::MAX);
        view.select(-1);
        view.expand();
        assert!(header(&view).starts_with("[empty: "), "{}", header(&view));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn views_open_over_one_another_and_a_refusal_leaves_the_listing_up() {
        let dir = scratch_file("stack");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/f.txt"), "hello\n").unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();

        let opts = opts();
        let mut top = View::open(SourceSpec::Dir(dir.clone()), &opts).unwrap();
        if top.first_pending {
            top.reload(Duration::from_secs(5)).unwrap();
        }
        top.toggle_live();
        let mut views = Stack::new(top);
        assert_eq!(views.top.buf.borrow().marked_rows(), Some(0..1));
        assert!(!views.back(), "nothing under the first view");

        // a row above the selected one takes the scroll along.
        views.top.body_h = 5;
        views.top.select(1);
        std::fs::create_dir(dir.join("above")).unwrap();
        views.top.reload(Duration::from_secs(5)).unwrap();
        assert_eq!(selected(views.top.rows.as_ref().unwrap()), Some(&*dir.join("sock")));
        assert_eq!((views.top.buf.borrow().marked_rows(), views.top.offset.y), (Some(2..3), 1));

        // covered with a listing in flight, which is dropped on the way back.
        views.top.source.start().unwrap();
        views.top.refresh_header();
        assert_eq!(status(&views.top), "*");
        views.open(&dir.join("sub"), Opened::Entered, &opts);
        views.open(&dir.join("sub/f.txt"), Opened::Entered, &opts);
        assert_eq!((views.under.len(), text(&views.top).as_str()), (2, "hello\n"));
        assert!(
            views.top.live && views.top.opened == Opened::Entered,
            "live as the listing it came from"
        );
        // static, and the first listing over before there is more to list.
        views.under[0].live = false;
        std::thread::sleep(Duration::from_millis(200));
        std::fs::create_dir(dir.join("late")).unwrap();
        assert!(views.back() && views.back());
        assert_eq!(views.top.label, dir.display().to_string());
        assert_eq!(status(&views.top), "*");
        let load = views.top.source.wait_up_to(Duration::from_secs(5)).unwrap();
        views.top.land(load).unwrap();
        assert!(text(&views.top).contains("late/"), "{}", text(&views.top));

        // reading a socket or a pipe may never end, and "gone" has no end at all.
        for name in ["sock", "gone"] {
            views.open(&dir.join(name), Opened::Entered, &opts);
            assert!(views.under.is_empty(), "{name} opened");
            assert!(
                header(&views.top).starts_with(&format!("[{name}: ")),
                "{}",
                header(&views.top)
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
