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
//! of both modes is in `doc/spec/eat-viewer.fizz`. `W` switches between them.
//!
//! Long lines wrap by default (`--wrap`); `w` toggles, and Left/Right
//! (or `h`/`l`) scroll horizontally while wrap is off.

use std::cell::Cell;
use std::io;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use lsh::runtime::Language;

use crate::buffer::{RcTextBuffer, TextBuffer, TopRow};
use crate::eat::detect::{resolve_language, resolve_language_with};
use crate::eat::listing;
use crate::eat::route::SourceSpec;
use crate::eat::source::{Content, Load, Probe, Source};
use crate::eat::viewer::{self, ViewerKey};
use crate::helpers::{CoordType, Point, Size};
use crate::mount;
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
/// shows the `R` status: a `cat` lands inside this and never flashes.
const RUN_GRACE: Duration = Duration::from_millis(40);

/// The same for a directory about to be shown for the first time: there is
/// nothing to look at meanwhile, and its git column takes longer than a
/// [`RUN_GRACE`] in any repository of some size.
const LISTING_GRACE: Duration = Duration::from_millis(400);

/// How often a static view asks its source whether it changed.
const STATIC_POLL: Duration = Duration::from_secs(2);

/// What the command line had to say about how sources are shown.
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
/// Live (`-w`, or `W` since), every interval the source is probed and, unless the probe says
/// nothing changed, loaded again as if `r` had been pressed. Static, the
/// probe only raises the `M` (modified) status, and a source without a
/// probe is not touched until `r`.
///
/// A load may take time (commands and listings run in the background): the view
/// paints at once with the `R` status in the header, keeps answering keys,
/// and shows the result when it lands. One load at a time; a poll or `r`
/// that finds one in flight does nothing.
struct View {
    source: Source,
    label: String,
    /// What `e` hands to the editor; only a file has something to open.
    file: Option<PathBuf>,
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
    header: String,
    /// The textarea's top visual row as last painted: what the reader sees
    /// when they press a key.
    top_row: CoordType,
}

/// What a key asks of the loop around the view.
enum Step {
    Stay,
    Leave(Outcome),
}

impl View {
    /// Open `spec` and start its first load. A source that cannot be
    /// started or read at all is an error, as there is nothing to show. One
    /// that is slow lands later, under the `R` status, and is still the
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
            buf,
            lang,
            numbers: opts.numbers,
            wrap: opts.wrap,
            live: opts.live,
            interval: opts.interval.max(floor),
            marker: Marker::None,
            first_pending: true,
            next_poll: Instant::now(),
            header: String::new(),
            top_row: 0,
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
        let landed = load_into(&self.buf, load, &mut self.lang, self.numbers, self.wrap);
        self.marker = if std::mem::take(&mut self.first_pending) {
            landed?
        } else {
            landed.unwrap_or_else(Marker::Note)
        };
        Ok(())
    }

    /// Start a load and give it `grace` to land. A source that cannot be
    /// started is a load that failed.
    fn reload(&mut self, grace: Duration) -> Result<(), String> {
        let load = match self.source.start() {
            Ok(()) => self.source.wait_up_to(grace),
            Err(note) => Some(Err(note)),
        };
        load.map_or(Ok(()), |load| self.land(load))
    }

    /// `body_h` is the height of the text on screen.
    fn on_key(&mut self, key: ViewerKey, ctx: &mut Context, body_h: CoordType) -> Step {
        let mut b = self.buf.borrow_mut();
        match key {
            ViewerKey::Quit => return Step::Leave(Outcome::Quit),
            ViewerKey::Edit => {
                if let Some(path) = &self.file {
                    let (top, _) = b.resolve_visual_pos(Point { x: 0, y: self.top_row });
                    return Step::Leave(Outcome::Edit { path: path.clone(), line: top.y });
                }
            }
            ViewerKey::Copy => b.copy(ctx.clipboard_mut()),
            ViewerKey::SelectAll => b.select_all(),
            ViewerKey::ToggleWrap => {
                self.wrap = !self.wrap;
                // The toggle asks to show the cursor, which here is not
                // the reader's place: keep the top line on top instead.
                let (top, _) = b.resolve_visual_pos(Point { x: 0, y: self.top_row });
                b.set_word_wrap(self.wrap);
                b.request_top_row(TopRow::At(top));
                ctx.needs_rerender();
            }
            ViewerKey::ToggleWatch => {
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
            ViewerKey::ScrollPages(p) => b.request_scroll_delta_y(p * (body_h - 1).max(1)),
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

    fn refresh_header(&mut self) {
        self.header = snapshot_header(
            &self.label,
            &self.marker,
            self.live.then_some(self.interval),
            self.source.is_running(),
            self.file.is_some(),
        );
    }

    fn draw(&mut self, ctx: &mut Context, body_h: CoordType) {
        ctx.label("snapshot-header", &self.header);

        // NB: no `inherit_focus()` -- unfocused textarea suppresses the
        // terminal cursor. mouse-wheel scroll still works (handled
        // pre-focus-check in textarea_handle_input).
        ctx.textarea("snapshot-body", self.buf.clone());
        self.top_row = ctx.textarea_scroll_offset().y;
        ctx.attr_intrinsic_size(Size { width: 0, height: body_h });
    }
}

/// Show `spec` in the alt screen, mounted via [`crate::mount::mount`],
/// until the reader leaves it. Textarea handles cursor, scroll, selection
/// natively.
pub(crate) fn run(spec: SourceSpec, opts: &Options) -> io::Result<Outcome> {
    let label = Source::new(spec.clone(), opts.listing).label();
    let fail = |e: String| io::Error::other(format!("{label}: {e}"));
    let mut view = View::open(spec, opts).map_err(fail)?;

    let _session = viewer::ViewerSession::begin(opts.use_color)?;
    let wake_at = Rc::new(Cell::new(Some(view.next_wake())));
    let mount_opts = mount::MountOpts {
        wake_at: Some(wake_at.clone()),
        on_probe: Some(reflow_on_ambiguous_width(view.buf.clone())),
        ..Default::default()
    };
    let mut outcome = Ok(Outcome::Quit);
    mount::mount(mount_opts, |ctx| -> ControlFlow<()> {
        let body_h = (ctx.size().height - 1).max(1);

        // Keys are the viewer's, translated to scroll requests here. None
        // reach the textarea: a click focuses it, and a key or text it got
        // would scroll back to the cursor even though the write is refused.
        if let Some(k) = ctx.keyboard_input()
            && let Some(key) = viewer::classify(k)
        {
            ctx.set_input_consumed();
            match view.on_key(key, ctx, body_h) {
                Step::Stay => {}
                Step::Leave(how) => {
                    outcome = Ok(how);
                    return ControlFlow::Break(());
                }
            }
        }
        if ctx.has_typed_input() {
            ctx.set_input_consumed();
        }

        match view.tick() {
            Ok(false) => {}
            Ok(true) => ctx.needs_rerender(),
            Err(e) => {
                outcome = Err(e);
                return ControlFlow::Break(());
            }
        }
        wake_at.set(Some(view.next_wake()));

        view.draw(ctx, body_h);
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

/// The status is one letter whatever it says (`R` running, `E` the last
/// load failed, `M` modified on disk, `-` none): it flips with every live
/// load, and a change of width would shift the rest of the line. A note's
/// text leads so a long path cannot push it off a narrow screen; it only
/// changes when a load's outcome does.
fn snapshot_header(
    path_label: &str,
    marker: &Marker,
    live: Option<Duration>,
    running: bool,
    editable: bool,
) -> String {
    let lead = match marker {
        Marker::Note(note) => format!("[{note}] "),
        Marker::None | Marker::Modified => String::new(),
    };
    let status = match marker {
        _ if running => 'R',
        Marker::Note(_) => 'E',
        Marker::Modified => 'M',
        Marker::None => '-',
    };
    let live = match live {
        Some(every) => format!("live {}ms, ", every.as_millis()),
        None => String::new(),
    };
    let edit = if editable { "e edit, " } else { "" };
    format!(
        "{lead}{path_label} @ {}  ({live}{status}; q exit, {edit}r reload, w wrap, W watch, arrows/g/G/PgUp/PgDn scroll)",
        format_clock(),
    )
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
    use crate::eat::source::{Content, Snapshot};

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
        assert!(view.header.contains("live 3600000ms"), "{}", view.header);

        // off again, a change is only marked.
        view.toggle_live();
        assert!(!view.header.contains("live"), "{}", view.header);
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
}
