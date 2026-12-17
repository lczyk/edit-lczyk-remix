//! Thin external-mount surface for edit's [`Tui`]. Bundles the boilerplate
//! that every embedder of edit's tui repeats: [`Tui::new`], the
//! [`term::setup`] probe, the input/render loop, the alt-screen restore.
//!
//! The editor's own `bin/edit/main.rs` does **not** use this. Its loop
//! interleaves work no embedder wants: debounced gutter / minimap /
//! language rebuilds, a disk-fingerprint poll, the terminal title, and a
//! debug input log that needs the raw [`input::Input`] before the context
//! consumes it. What the two loops genuinely shared -- the clipboard
//! flush -- is [`flush_clipboard_to_host`], which both call; the rest is
//! about a dozen lines of read/parse/settle skeleton that is cheaper to
//! read twice than to invert behind callbacks.
//!
//! [`mount`] is therefore purely additive, for callers that want a
//! textarea and nothing else (eat's snapshot + follow views).
//!
//! ## Caller responsibilities
//!
//! Before calling [`mount`]:
//!
//! - `stdext::arena::init(...)` -- scratch arenas are single-init; the
//!   caller picks the capacity.
//! - `edit::sys::init()` -- raw mode + signal wiring. Hold the returned
//!   `Deinit` for the lifetime of the mount.
//! - `edit::sys::switch_modes()` -- enable raw-mode keypress reads.
//!
//! [`mount`] installs its own panic hook for the duration of the mount
//! (debug builds only; release uses `panic=abort`, which skips drops
//! anyway) so an unwinding panic restores the terminal *before* the
//! message prints -- otherwise the alt-screen leave scrolls it away. The
//! previous hook is restored on return.
//!
//! [`mount`] returns as soon as the draw callback returns
//! [`ControlFlow::Break`] -- input read after it is dropped -- or stdin
//! closes.

use std::io;
use std::ops::ControlFlow;
use std::time::Instant;

use stdext::arena::{Arena, scratch_arena};
use stdext::collections::BString;

use crate::framebuffer::{DEFAULT_THEME, INDEXED_COLORS_COUNT};
use crate::oklab::StraightRgba;
use crate::tui::{Context, Tui};
use crate::{base64, input, sys, term, vt};

/// One-shot callback handed the terminal probe before the first draw.
/// See [`MountOpts::on_probe`].
pub type ProbeCallback = Box<dyn FnOnce(&term::TerminalProbe)>;

/// Knobs for [`mount`]. Defaults match the editor's own setup.
pub struct MountOpts {
    /// Seeds the probe's palette. OSC 4/10/11 responses overwrite slots
    /// the terminal reports; unreported slots stay at the fallback.
    pub fallback_palette: [StraightRgba; INDEXED_COLORS_COUNT],
    /// Forwarded to [`Tui::setup_emit_indexed_codes`] after the probe.
    /// On (default) lets terminals which drop OSC 4 (e.g. tmux) still
    /// render via their own palette; off forces exact RGB everywhere.
    pub emit_indexed_codes: bool,
    /// When the draw callback next wants a frame with no input to prompt
    /// one, for work that can't be input-driven (a disk-change poll).
    /// Read before every wait, so the callback moves it as it goes, and
    /// must move it past a frame it was due for or the loop spins. `None`
    /// inside, or no cell (default), waits on input alone.
    pub wake_at: Option<std::rc::Rc<std::cell::Cell<Option<Instant>>>>,
    /// Invoked once, after [`term::setup`] has probed the terminal and
    /// [`mount`] has applied the process-global ambiguous width, but
    /// before the first draw.
    ///
    /// Callers that built a [`crate::buffer::TextBuffer`] *before*
    /// mounting need this: an ambiguous width of 2 changes how already-
    /// buffered text measures, so the buffer has to be reflowed. Callers
    /// with nothing to reflow can leave it `None` (the default).
    pub on_probe: Option<ProbeCallback>,
}

impl Default for MountOpts {
    fn default() -> Self {
        Self {
            fallback_palette: DEFAULT_THEME,
            emit_indexed_codes: true,
            wake_at: None,
            on_probe: None,
        }
    }
}

#[cfg(debug_assertions)]
type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// Restores the previous panic hook when the mount returns. Debug-only:
/// release builds are `panic=abort`, so no unwinding drop runs anyway.
#[cfg(debug_assertions)]
struct PanicHookGuard(Option<std::sync::Arc<PanicHook>>);

#[cfg(debug_assertions)]
impl Drop for PanicHookGuard {
    fn drop(&mut self) {
        // `take_hook` panics on a panicking thread, and a second panic in a
        // destructor aborts. Unwinding, our hook has already run; leave it.
        if std::thread::panicking() {
            return;
        }
        // Drop our hook first so the Arc clone it captured is released;
        // that leaves us as sole owner and lets the original move back out.
        let _ = std::panic::take_hook();
        if let Some(arc) = self.0.take()
            && let Ok(prev) = std::sync::Arc::try_unwrap(arc)
        {
            std::panic::set_hook(prev);
        }
    }
}

/// Install a panic hook that restores the terminal before delegating to
/// the previous hook. Without this the message prints while the alt-screen
/// is still up, and the alt-screen leave during unwind scrolls it away.
#[cfg(debug_assertions)]
fn install_panic_hook() -> PanicHookGuard {
    install_panic_hook_with(|| {
        term::restore_modes();
        drop(sys::Deinit);
    })
}

#[cfg(debug_assertions)]
fn install_panic_hook_with(cleanup: fn()) -> PanicHookGuard {
    let prev = std::sync::Arc::new(std::panic::take_hook());
    let prev_for_hook = std::sync::Arc::clone(&prev);
    std::panic::set_hook(Box::new(move |info| {
        cleanup();
        prev_for_hook(info);
    }));
    PanicHookGuard(Some(prev))
}

/// The largest copy sent on to the host terminal.
pub const HOST_COPY_MAX: usize = 64 * 1024 * 1024;

/// Append any pending clipboard copy to `out` as an OSC 52 sequence, so
/// the copy reaches the host terminal rather than staying inside this
/// process.
///
/// Call once per frame, after [`Tui::render`] and before the write. Both
/// the editor's loop and [`mount`]'s use this; it lives here because
/// getting the reserve-then-encode wrong on a large copy is the kind of
/// thing that should only be written once.
///
/// A copy past [`HOST_COPY_MAX`] stays inside: encoded, it would run the
/// scratch arena out, and terminals cap OSC 52 far lower anyway.
pub fn flush_clipboard_to_host<'a>(arena: &'a Arena, out: &mut BString<'a>, tui: &mut Tui) {
    let clipboard = tui.clipboard_mut();
    if !clipboard.wants_host_sync() {
        return;
    }

    let data = clipboard.read();
    if !data.is_empty() && data.len() <= HOST_COPY_MAX {
        // Reserve up front: BString doubles on growth, so a really large
        // copy would otherwise double `out` from e.g. 100MB to 200MB.
        out.reserve_exact(arena, base64::encode_len(data.len()) + 16);
        out.push_str(arena, "\x1b]52;c;");
        base64::encode(arena, out, data);
        out.push_str(arena, "\x1b\\");
    }

    clipboard.mark_as_synchronized();
}

/// Mount edit's [`Tui`] and run the input/render loop until `draw` returns
/// [`ControlFlow::Break`] -- input read after it is dropped -- or stdin
/// closes.
///
/// `draw` is invoked once per input event and once per settle pass. It
/// composes the node tree (typically a single [`Context::textarea`] +
/// chrome) and signals exit via the [`ControlFlow`] return.
pub fn mount<F>(opts: MountOpts, mut draw: F) -> io::Result<()>
where
    F: FnMut(&mut Context) -> ControlFlow<()>,
{
    let mut tui = Tui::new()?;
    let mut vt_parser = vt::Parser::new();
    let mut input_parser = input::Parser::new();

    #[cfg(debug_assertions)]
    let _panic_hook = install_panic_hook();

    let (probe, _restore) = term::setup(opts.fallback_palette);
    tui.setup_indexed_colors(probe.indexed_colors);
    if opts.emit_indexed_codes {
        tui.setup_emit_indexed_codes(true);
    }

    // Ambiguous-width is process-global and read at measure time, so it
    // has to land before the first draw. Buffers built before the mount
    // still carry measurements taken at the old width -- that's what
    // `on_probe` is for.
    crate::unicode::setup_ambiguous_width(probe.ambiguous_width);
    if let Some(on_probe) = opts.on_probe {
        on_probe(&probe);
    }

    sys::inject_window_size_into_stdin();

    loop {
        let wake_at = opts.wake_at.as_ref().and_then(|w| w.get());
        let mut timeout = vt_parser.read_timeout().min(tui.read_timeout());
        if let Some(at) = wake_at {
            timeout = timeout.min(at.saturating_duration_since(Instant::now()));
        }
        // Owned, not in the scratch arena: a frame can be presented while
        // the chunk is still being parsed, and presenting uses scratch.
        let inp = {
            let scratch = scratch_arena(None);
            let Some(inp) = sys::read_stdin(&scratch, timeout) else {
                break;
            };
            inp.to_string()
        };

        let resize = sys::take_resize().map(input::Input::Resize);
        let events = resize
            .into_iter()
            .chain(PerChar { inner: input_parser.parse(vt_parser.parse(&inp)), rest: "" });
        let due = wake_at.is_some_and(|at| Instant::now() >= at);
        if run_chunk(&mut tui, &mut draw, events, due, &mut |out| sys::write_stdout(out)).is_break()
        {
            return Ok(());
        }
    }

    Ok(())
}

/// Draw a frame per event in one read, presenting them to `out` as they go.
/// `due` is a tick that wants a frame
/// even when the read was nothing but idle motion. On a break no frame is
/// drawn, but a copy made in the last frames still goes out to the host
/// clipboard.
fn run_chunk<'i, F>(
    tui: &mut Tui,
    draw: &mut F,
    events: impl Iterator<Item = input::Input<'i>>,
    due: bool,
    out: &mut dyn FnMut(&str),
) -> ControlFlow<()>
where
    F: FnMut(&mut Context) -> ControlFlow<()>,
{
    let flow = present_events(tui, draw, events, due, out);
    if flow.is_break() {
        let scratch = scratch_arena(None);
        let mut copy = BString::empty();
        flush_clipboard_to_host(&scratch, &mut copy, tui);
        if !copy.is_empty() {
            out(&copy);
        }
    }
    flow
}

fn present_events<'i, F>(
    tui: &mut Tui,
    draw: &mut F,
    events: impl Iterator<Item = input::Input<'i>>,
    due: bool,
    out: &mut dyn FnMut(&str),
) -> ControlFlow<()>
where
    F: FnMut(&mut Context) -> ControlFlow<()>,
{
    let mut drew = false;
    let mut absorbed = false;
    // The axis of the mouse run drawn but not yet presented: horizontal or not.
    let mut run: Option<bool> = None;
    for event in events {
        if tui.absorb_idle_motion(&event) {
            absorbed = true;
            continue;
        }
        // Anything but the mouse is presented on its own, as if read alone:
        // some of what a press consults, like the horizontal scroll bound,
        // only settles in a render. A run of mouse events shares a frame,
        // since a flick is dozens of wheel steps and each would repaint, but
        // one that turns to the other axis is presented at the turn, for the
        // same bound.
        let axis = match &event {
            input::Input::Mouse(m) => Some(m.scroll.x != 0),
            _ => None,
        };
        if run.is_some() && run != axis {
            present(tui, draw, out)?;
        }
        draw_one(tui, draw, Some(event))?;
        drew = true;
        run = axis;
        if axis.is_none() {
            present(tui, draw, out)?;
        }
    }
    let mut unpresented = run.is_some();
    // A read with no events (a tick) still gets a frame. One of nothing but
    // idle mouse motion needs none, unless a tick is due.
    if !drew && (!absorbed || due) {
        draw_one(tui, draw, None)?;
        unpresented = true;
    }
    if unpresented {
        present(tui, draw, out)?;
    }
    ControlFlow::Continue(())
}

fn draw_one<F>(tui: &mut Tui, draw: &mut F, event: Option<input::Input>) -> ControlFlow<()>
where
    F: FnMut(&mut Context) -> ControlFlow<()>,
{
    let mut ctx = tui.create_context(event);
    draw(&mut ctx)
}

/// Settle the layout, then render the frame to `out`.
fn present<F>(tui: &mut Tui, draw: &mut F, out: &mut dyn FnMut(&str)) -> ControlFlow<()>
where
    F: FnMut(&mut Context) -> ControlFlow<()>,
{
    while tui.needs_settling() {
        draw_one(tui, draw, None)?;
    }
    let scratch = scratch_arena(None);
    let mut frame = tui.render(&scratch);
    flush_clipboard_to_host(&scratch, &mut frame, tui);
    out(&frame);
    ControlFlow::Continue(())
}

/// Splits each text chunk into one event per character. A mount has keys
/// but no text field, and presses that land in one read arrive as one
/// chunk, which the tui only reads as a key when it is a single character.
/// A frame per character also keeps them in order: each press sees the
/// scroll the one before it asked for.
struct PerChar<'input, I> {
    inner: I,
    rest: &'input str,
}

impl<'input, I: Iterator<Item = input::Input<'input>>> Iterator for PerChar<'input, I> {
    type Item = input::Input<'input>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            match self.inner.next()? {
                input::Input::Text(text) => self.rest = text,
                other => return Some(other),
            }
        }
        let len = self.rest.chars().next().map_or(0, char::len_utf8);
        let (head, rest) = self.rest.split_at(len);
        self.rest = rest;
        Some(input::Input::Text(head))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{Input, vk};

    fn split(events: Vec<Input<'_>>) -> Vec<String> {
        PerChar { inner: events.into_iter(), rest: "" }
            .map(|e| match e {
                Input::Text(t) => t.to_string(),
                Input::Keyboard(k) => format!("{k:?}"),
                _ => unreachable!(),
            })
            .collect()
    }

    #[cfg(debug_assertions)]
    #[test]
    fn a_panic_unwinds_through_the_hook_guard() {
        let caught = std::panic::catch_unwind(|| {
            let _guard = install_panic_hook_with(|| {});
            panic!("inside a mount");
        });
        assert!(caught.is_err());
    }

    #[test]
    fn a_copy_made_as_the_draw_breaks_still_goes_out() {
        let mut tui = Tui::new().unwrap();
        let mut written = String::new();
        let flow = run_chunk(
            &mut tui,
            &mut |ctx: &mut Context| {
                ctx.clipboard_mut().write(b"hi".to_vec());
                ControlFlow::Break(())
            },
            [input::Input::Text("q")].into_iter(),
            false,
            &mut |out| written.push_str(out),
        );
        assert!(flow.is_break());
        assert_eq!(written, "\x1b]52;c;aGk=\x1b\\");
    }

    #[test]
    fn a_copy_too_large_for_the_host_stays_inside() {
        let mut tui = Tui::new().unwrap();
        tui.clipboard_mut().write(vec![b'x'; HOST_COPY_MAX + 1]);
        let scratch = scratch_arena(None);
        let mut out = BString::empty();
        flush_clipboard_to_host(&scratch, &mut out, &mut tui);
        assert!(out.is_empty());
        assert!(!tui.clipboard_mut().wants_host_sync());
        assert_eq!(tui.clipboard_mut().read().len(), HOST_COPY_MAX + 1);
    }

    #[test]
    fn text_splits_per_character_and_keeps_its_place() {
        let up = format!("{:?}", vk::UP);
        let got = split(vec![Input::Text("j\u{e9}"), Input::Keyboard(vk::UP), Input::Text("q")]);
        assert_eq!(got, ["j", "\u{e9}", up.as_str(), "q"]);
    }
}
