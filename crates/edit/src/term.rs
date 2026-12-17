//! Terminal setup + probing. Switch alt-screen + mouse + bracketed paste
//! modes, push kitty kbd proto flag 1, query OSC 4/10/11 palette, probe
//! ambiguous-width via DSR. Returns the captured palette + width as
//! [`TerminalProbe`]; restore happens via the [`RestoreModes`] drop guard.
//!
//! Hoisted out of `bin/edit/main.rs::setup_terminal` so external mount
//! callers (eat's alt-screen modes, any future embedder of edit's tui) get
//! the same orchestration without duplicating the escape-sequence wiring.
//!
//! The caller decides what to do with the probe result (apply the palette,
//! reflow buffers for ambiguous-width change, etc.) -- this module only
//! emits + parses.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use stdext::arena::scratch_arena;

use crate::framebuffer::{INDEXED_COLORS_COUNT, IndexedColor};
use crate::helpers::CoordType;
use crate::oklab::StraightRgba;
use crate::{sys, vt};

/// Result of [`setup`]: terminal-reported palette + ambiguous-width measurement.
pub struct TerminalProbe {
    pub indexed_colors: [StraightRgba; INDEXED_COLORS_COUNT],
    pub ambiguous_width: CoordType,
}

/// Whether the modes [`setup`] sets are on, so they are restored once: a
/// panic hook restores them and then unwinding drops the guard, and a second
/// kitty pop would take the shell's own flags off the terminal's stack.
static MODES_SET: AtomicBool = AtomicBool::new(false);

/// RAII guard. Dropping it emits the inverse of the mode-switch sequences
/// (alt-screen leave, mouse off, bracketed paste off, kitty kbd pop, cursor
/// show, default cursor style, clear title).
pub struct RestoreModes(());

impl Drop for RestoreModes {
    fn drop(&mut self) {
        restore_modes();
    }
}

/// Undo [`setup`]'s modes, if they are still set. For a panic hook, which
/// runs while the guard is still alive.
pub fn restore_modes() {
    if let Some(seq) = take_restore() {
        sys::write_stdout(seq);
    }
}

fn take_restore() -> Option<&'static str> {
    // Reverse order of the mode-set in `setup`. We deliberately do NOT
    // reset 1036 (meta-sends-escape) because most apps expect it on.
    // `CSI < u` pops the kitty kbd proto flags we pushed.
    MODES_SET.swap(false, Ordering::Relaxed).then_some(
        "\x1b[<u\x1b[0 q\x1b[?25h\x1b]0;\x07\x1b]22;default\x07\x1b[?1003;1006;2004l\x1b[?1049l",
    )
}

/// Emit setup + probe sequences, then read terminal responses until CSI c
/// (terminal capabilities reply) closes the round-trip. `fallback_palette`
/// seeds the returned palette; OSC 4/10/11 responses overwrite individual
/// slots. Slots the terminal doesn't report stay at the fallback value.
///
/// The replies are parsed apart from the caller's input: a probe that gives
/// up partway through a sequence must not leave the caller's parser inside it.
pub fn setup(
    fallback_palette: [StraightRgba; INDEXED_COLORS_COUNT],
) -> (TerminalProbe, RestoreModes) {
    let mut vt_parser = vt::Parser::new();
    MODES_SET.store(true, Ordering::Relaxed);
    sys::write_stdout(concat!(
        // 1049: Alternative Screen Buffer
        // 1003: Any Event Mouse Tracking (motion without a button, for hover)
        // 1006: SGR Mouse Mode
        // 2004: Bracketed Paste Mode
        // 1036: meta-sends-escape (Alt -> ESC+char)
        "\x1b[?1049h\x1b[?1003;1006;2004h\x1b[?1036h",
        // Kitty keyboard protocol: push flag 1 for disambiguated escape codes.
        // Unsupporting terminals silently ignore.
        "\x1b[>1u",
        // OSC 4 palette queries for indices 0..16.
        "\x1b]4;0;?;1;?;2;?;3;?;4;?;5;?;6;?;7;?\x07",
        "\x1b]4;8;?;9;?;10;?;11;?;12;?;13;?;14;?;15;?\x07",
        // OSC 10/11 for default fg/bg.
        "\x1b]10;?\x07\x1b]11;?\x07",
        // Ambiguous-width probe: write "…" and ask for cursor position.
        // Windows conhost (old) measures by display width, not wcwidth.
        "\r…\x1b[6n",
        // CSI c: device attributes. All terminals reply; we use it to
        // bound the read loop since not every terminal supports the OSC
        // queries above.
        "\x1b[c",
    ));

    let mut probe = Probe::new(fallback_palette);

    // Generous: a lone ESC at this point almost certainly came from a VT
    // response, not a keypress. A terminal that never answers gets the
    // fallbacks once it runs out, rather than a hang in raw mode.
    let deadline = Instant::now() + Duration::from_secs(3);
    while !probe.done {
        let scratch = scratch_arena(None);
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let Some(input) = sys::read_stdin(&scratch, left) else {
            break;
        };
        // Whoever reads input next asks for the size afresh.
        _ = sys::take_resize();

        let mut vt_stream = vt_parser.parse(&input);
        while let Some(token) = vt_stream.next() {
            probe.feed(token);
        }
    }

    (
        TerminalProbe {
            indexed_colors: probe.indexed_colors,
            ambiguous_width: probe.ambiguous_width,
        },
        RestoreModes(()),
    )
}

/// What the replies have said so far.
struct Probe {
    indexed_colors: [StraightRgba; INDEXED_COLORS_COUNT],
    ambiguous_width: CoordType,
    done: bool,
    /// An OSC reply that arrived in pieces.
    osc_buffer: String,
}

impl Probe {
    fn new(fallback_palette: [StraightRgba; INDEXED_COLORS_COUNT]) -> Self {
        Self {
            indexed_colors: fallback_palette,
            ambiguous_width: 1,
            done: false,
            osc_buffer: String::new(),
        }
    }

    fn feed(&mut self, token: vt::Token) {
        match token {
            vt::Token::Csi(csi) => match csi.final_byte {
                'c' => self.done = true,
                // CPR (Cursor Position Report) response.
                'R' => self.ambiguous_width = (csi.params[1] as CoordType - 1).clamp(1, 2),
                _ => {}
            },
            vt::Token::Osc { data, partial } => {
                if partial {
                    self.osc_buffer.push_str(data);
                    return;
                }
                // Taken before it is judged, so a reply rejected below does
                // not prefix the next one.
                let joined;
                let data = if self.osc_buffer.is_empty() {
                    data
                } else {
                    self.osc_buffer.push_str(data);
                    joined = std::mem::take(&mut self.osc_buffer);
                    &joined
                };
                self.osc_color(data);
            }
            _ => {}
        }
    }

    fn osc_color(&mut self, data: &str) {
        let mut splits = data.split_terminator(';');

        let color = match splits.next().unwrap_or("") {
            // `4;<color>;rgb:<r>/<g>/<b>`
            "4" => match splits.next().unwrap_or("").parse::<usize>() {
                Ok(val) if val < 16 => &mut self.indexed_colors[val],
                _ => return,
            },
            // `10;rgb:<r>/<g>/<b>`
            "10" => &mut self.indexed_colors[IndexedColor::Foreground as usize],
            // `11;rgb:<r>/<g>/<b>`
            "11" => &mut self.indexed_colors[IndexedColor::Background as usize],
            _ => return,
        };

        let color_param = splits.next().unwrap_or("");
        if !color_param.starts_with("rgb:") {
            return;
        }

        let mut iter = color_param[4..].split_terminator('/');
        let rgb_parts = [(); 3].map(|_| iter.next().unwrap_or("0"));
        let mut rgb = 0;

        for part in rgb_parts {
            if part.len() == 2 || part.len() == 4 {
                let Ok(mut val) = usize::from_str_radix(part, 16) else {
                    continue;
                };
                if part.len() == 4 {
                    // Round from 16 bits to 8 bits.
                    val = (val * 0xff + 0x7fff) / 0xffff;
                }
                rgb = (rgb >> 8) | ((val as u32) << 16);
            }
        }

        *color = StraightRgba::from_le(rgb | 0xff000000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_are_restored_once() {
        MODES_SET.store(true, Ordering::Relaxed);
        assert!(take_restore().is_some_and(|s| s.starts_with("\x1b[<u")));
        assert_eq!(take_restore(), None);
    }

    #[test]
    fn a_rejected_split_reply_does_not_prefix_the_next() {
        let mut probe = Probe::new(crate::framebuffer::DEFAULT_THEME);
        probe.feed(vt::Token::Osc { data: "99;rgb:", partial: true });
        probe.feed(vt::Token::Osc { data: "0/0/0", partial: false });
        probe.feed(vt::Token::Osc { data: "11;rgb:12/34/56", partial: false });
        let bg = probe.indexed_colors[IndexedColor::Background as usize];
        assert_eq!(bg, StraightRgba::from_le(0xff563412));
    }
}
