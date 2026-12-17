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
//! of both modes is in `doc/spec/eat-viewer.fizz`.
//!
//! Long lines wrap by default (`--wrap`); `w` toggles, and Left/Right
//! (or `h`/`l`) scroll horizontally while wrap is off.

use std::io;
use std::time::{Duration, Instant};

use lsh::runtime::Language;

use crate::buffer::{RcTextBuffer, TextBuffer, TopRow};
use crate::eat::source::{Content, Load, Probe, Source};
use crate::eat::viewer::{self, ViewerKey};
use crate::helpers::CoordType;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Quit,
    /// `e`: open the source in the editor, at the logical line on the top
    /// row of the view.
    Edit {
        line: CoordType,
    },
}

/// How often the loop wakes while a load is in flight, so its result
/// lands promptly. Idle, the poll interval rules.
const RUN_POLL: Duration = Duration::from_millis(100);

/// How long a freshly started load is given to land before the view
/// shows the `R` status: a `cat` lands inside this and never flashes.
const RUN_GRACE: Duration = Duration::from_millis(40);

/// Run the snapshot tui pager over `source`, mounted via
/// [`crate::mount::mount`]. Textarea handles cursor, scroll, selection
/// natively. `q` exits, `r` reloads, `w` toggles wrap, Left/Right scroll
/// horizontally while wrap is off.
///
/// `lang` is `None` when nothing but the content can settle the language
/// (a command's output with no `-l`); it is then sniffed off the first
/// load.
///
/// `watch` makes the view live: every interval the source is probed and,
/// unless the probe says nothing changed, loaded again as if `r` had been
/// pressed. Static, the probe only raises the `M` (modified)
/// status, and a source without a probe is not touched until `r`.
///
/// A load may take time (a command runs in the background): the view
/// paints at once with the `R` status in the header, keeps answering keys,
/// and shows the result when it lands. One load at a time; a poll or `r`
/// that finds one in flight does nothing.
///
/// `editable` is whether `e` may hand the source to the editor.
pub(crate) fn run_snapshot(
    mut source: Source,
    lang: Option<&'static Language>,
    show_numbers: bool,
    use_color: bool,
    wrap: bool,
    watch: Option<Duration>,
    editable: bool,
) -> io::Result<Outcome> {
    use std::ops::ControlFlow;

    use crate::helpers::{Point, Size};
    use crate::mount;

    let buf =
        TextBuffer::new_rc(false).map_err(|e| io::Error::other(format!("text buffer: {e:?}")))?;
    let path_label = source.label();
    let mut lang = lang;
    {
        let mut b = buf.borrow_mut();
        if let Some(lang) = lang {
            b.set_language(lang);
        }
        b.set_margin_enabled(show_numbers);
        b.set_word_wrap(wrap);
        b.set_read_only(true);
        b.set_viewport_is_place(true);
    }

    // The first load. A source that cannot be started or read at all is
    // an error to exit with, as there is nothing to show. One that is slow
    // lands later, under the `R` status, and is still the first.
    let fail = |e: String| io::Error::other(format!("{path_label}: {e}"));
    source.start().map_err(fail)?;
    let first = source.wait_up_to(RUN_GRACE);
    let mut first_pending = first.is_none();
    let mut first_failed = None;
    let mut marker = match first {
        Some(load) => load_into(&buf, load, &mut lang, show_numbers, wrap).map_err(fail)?,
        None => Marker::None,
    };

    let mut wrap = wrap;
    let mut last_poll = Instant::now();
    let mut header = snapshot_header(&path_label, &marker, watch, source.is_running(), editable);
    let poll_interval = watch.unwrap_or(Duration::from_secs(2));
    let next_wake = |running: bool, last_poll: Instant| {
        if running { Instant::now() + RUN_POLL } else { last_poll + poll_interval }
    };
    let wake_at =
        std::rc::Rc::new(std::cell::Cell::new(Some(next_wake(source.is_running(), last_poll))));

    let _session = viewer::ViewerSession::begin(use_color)?;
    let mut outcome = Outcome::Quit;
    // The textarea's top visual row as last painted: what the reader sees
    // when they press a key.
    let mut top_row: CoordType = 0;

    let opts = mount::MountOpts {
        wake_at: Some(wake_at.clone()),
        on_probe: Some(reflow_on_ambiguous_width(buf.clone())),
        ..Default::default()
    };
    mount::mount(opts, |ctx| -> ControlFlow<()> {
        // What this frame changed, so the header is rebuilt once at the end.
        let mut touched = false;

        // Keys are the viewer's, translated to scroll requests here. None
        // reach the textarea: a click focuses it, and a key or text it got
        // would scroll back to the cursor even though the write is refused.
        if let Some(k) = ctx.keyboard_input()
            && let Some(action) = viewer::classify(k)
        {
            let body_h = (ctx.size().height - 1).max(1) as CoordType;
            ctx.set_input_consumed();
            match action {
                ViewerKey::Quit => return ControlFlow::Break(()),
                ViewerKey::Edit if !editable => {}
                ViewerKey::Edit => {
                    let (logical, _) = buf.borrow().resolve_visual_pos(Point { x: 0, y: top_row });
                    outcome = Outcome::Edit { line: logical.y };
                    return ControlFlow::Break(());
                }
                ViewerKey::Copy => buf.borrow_mut().copy(ctx.clipboard_mut()),
                ViewerKey::SelectAll => buf.borrow_mut().select_all(),
                ViewerKey::ToggleWrap => {
                    wrap = !wrap;
                    // The toggle asks to show the cursor, which here is not
                    // the reader's place: keep the top line on top instead.
                    let mut b = buf.borrow_mut();
                    let (top, _) = b.resolve_visual_pos(Point { x: 0, y: top_row });
                    b.set_word_wrap(wrap);
                    b.request_top_row(TopRow::Line(top.y));
                    ctx.needs_rerender();
                }
                // A load already in flight is the reload; nothing more.
                ViewerKey::Reload if source.is_running() => {}
                ViewerKey::Reload => {
                    if let Some(load) = begin_load(&mut source, RUN_GRACE) {
                        marker = apply(&buf, load, &mut lang, show_numbers, wrap);
                    }
                    last_poll = Instant::now();
                    touched = true;
                }
                ViewerKey::ScrollLines(d) => buf.borrow_mut().request_scroll_delta_y(d),
                ViewerKey::ScrollPages(p) => {
                    buf.borrow_mut().request_scroll_delta_y(p * (body_h - 1).max(1));
                }
                ViewerKey::ScrollColumns(d) => buf.borrow_mut().request_scroll_delta_x(d),
                ViewerKey::ToTop => {
                    let n = buf.borrow().visual_line_count();
                    buf.borrow_mut().request_scroll_delta_y(-n);
                }
                ViewerKey::ToBottom => {
                    let mut b = buf.borrow_mut();
                    b.cursor_move_to_logical(Point::MAX);
                    b.request_scroll_to_tail();
                }
            }
        }
        if ctx.has_typed_input() {
            ctx.set_input_consumed();
        }

        // A load in flight: has it landed? Checked every frame, and frames
        // come every RUN_POLL while one is out.
        if let Some(load) = source.poll() {
            marker = if std::mem::take(&mut first_pending) {
                match load_into(&buf, load, &mut lang, show_numbers, wrap) {
                    Ok(marker) => marker,
                    Err(e) => {
                        first_failed = Some(e);
                        return ControlFlow::Break(());
                    }
                }
            } else {
                apply(&buf, load, &mut lang, show_numbers, wrap)
            };
            last_poll = Instant::now();
            touched = true;
        }

        // The poll, `poll_interval` after the last one finished. `wake_at`
        // keeps the loop awake to hit this branch even with no user input.
        // Live, anything but a clean "unchanged" is loaded again. Static,
        // the probe only moves the marker, and a source without one is left
        // alone (there is nothing cheap to ask it).
        if !source.is_running() && last_poll.elapsed() >= poll_interval {
            let next = match (watch.is_some(), source.probe()) {
                (true, Probe::Changed | Probe::Unknown) => {
                    touched = true;
                    match begin_load(&mut source, Duration::ZERO) {
                        Some(load) => apply(&buf, load, &mut lang, show_numbers, wrap),
                        None => marker.clone(),
                    }
                }
                (true, Probe::Unchanged) | (false, Probe::Unknown) => marker.clone(),
                (false, probe) => match (&marker, probe) {
                    (Marker::Note(_), _) => marker.clone(),
                    (_, Probe::Changed) => Marker::Modified,
                    (_, Probe::Unchanged) => Marker::None,
                    (_, Probe::Unknown) => unreachable!("matched above"),
                },
            };
            if next != marker {
                marker = next;
                touched = true;
            }
            // Counted from here, or a listing slower than the interval
            // would find the next poll due in the frame that follows.
            last_poll = Instant::now();
        }

        wake_at.set(Some(next_wake(source.is_running(), last_poll)));
        if touched {
            header = snapshot_header(&path_label, &marker, watch, source.is_running(), editable);
            ctx.needs_rerender();
        }

        let size = ctx.size();
        ctx.label("snapshot-header", &header);

        // NB: no `inherit_focus()` -- unfocused textarea suppresses the
        // terminal cursor. mouse-wheel scroll still works (handled
        // pre-focus-check in textarea_handle_input).
        ctx.textarea("snapshot-body", buf.clone());
        top_row = ctx.textarea_scroll_offset().y;
        let body_h = (size.height - 1).max(1) as CoordType;
        ctx.attr_intrinsic_size(Size { width: 0, height: body_h });

        ControlFlow::Continue(())
    })?;
    match first_failed {
        Some(e) => Err(fail(e)),
        None => Ok(outcome),
    }
}

/// Start a load and give it `grace` to land. `Some` is a result to apply
/// now; `None` means it is still running. A source that cannot be started
/// is a result too: the note to show.
fn begin_load(source: &mut Source, grace: Duration) -> Option<Result<Load, String>> {
    if let Err(note) = source.start() {
        return Some(Err(note));
    }
    source.wait_up_to(grace)
}

/// A landed reload into the buffer. A read that fails leaves the buffer
/// empty and says why in the header.
fn apply(
    buf: &RcTextBuffer,
    load: Result<Load, String>,
    lang: &mut Option<&'static Language>,
    show_numbers: bool,
    wrap: bool,
) -> Marker {
    load_into(buf, load, lang, show_numbers, wrap).unwrap_or_else(Marker::Note)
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
    watch: Option<Duration>,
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
    let live = match watch {
        Some(every) => format!("live {}ms, ", every.as_millis()),
        None => String::new(),
    };
    let edit = if editable { "e edit, " } else { "" };
    format!(
        "{lead}{path_label} @ {}  ({live}{status}; q exit, {edit}r reload, w wrap, arrows/g/G/PgUp/PgDn scroll)",
        format_clock(),
    )
}

/// `MountOpts::on_probe` callback: reflow the buffer iff the probed
/// ambiguous width differs from the one it was measured at.
///
/// The view reads the source into a `TextBuffer` before mounting. `mount`
/// applies the probed width globally, but already-measured content keeps
/// its stale wrap points until something recomputes them.
fn reflow_on_ambiguous_width(buf: RcTextBuffer) -> crate::mount::ProbeCallback {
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

    #[test]
    fn a_failed_read_is_an_error_on_the_first_load_and_a_note_after() {
        let buf = TextBuffer::new_rc(false).unwrap();
        let mut lang = None;
        assert!(load_into(&buf, broken(), &mut lang, false, false).is_err());
        assert!(load_into(&buf, Err("gone".into()), &mut lang, false, false).is_err());
        assert!(matches!(apply(&buf, broken(), &mut lang, false, false), Marker::Note(_)));
        assert!(buf.borrow().is_read_only());
    }
}
