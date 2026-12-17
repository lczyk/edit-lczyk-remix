"""`e` in eat's viewer opens the file in the editor, in the same process.

The editor takes over at the line the viewer had on its top row, and
leaves the terminal as it found it when it exits. A source with no file
behind it has nothing to edit, so `e` does nothing there.
"""

import os
import re
import tempfile
import termios

from framework import EXIT, Edit, expect, probe_replies, test

# The editor probes the terminal on startup just as the viewer did; these
# stand in for the terminal's replies, as the harness does at spawn.
PROBE_REPLIES = b"".join(probe_replies())


def _rows(screen):
    return re.findall(rb"row (\d{3})", screen)


def _write_rows(path, n):
    with open(path, "w") as f:
        f.write("".join(f"row {i:03d}\n" for i in range(1, n + 1)))


def _to_editor(ed):
    ed.send(b"e")
    ed.send(PROBE_REPLIES)


@test
def e_opens_the_viewed_line_in_the_editor():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "rows.txt")
        _write_rows(path, 100)
        with Edit(["--eat", "--color", "never", path], cols=60, rows=12) as ed:
            for _ in range(30):
                ed.send(b"j", settle=0.02)
            expect(_rows(ed.screen())[:1] == [b"031"], "viewer did not scroll to row 031")
            _to_editor(ed)
            ed.send(b"Z")
            screen = ed.screen()
            expect(b"file" in screen and b"edit" in screen, f"no editor menubar: {screen!r}")
            expect(_rows(screen)[:1] == [b"031"], f"editor not at row 031: {_rows(screen)[:3]!r}")
            expect(b"Zrow 031" in screen, "typing did not land at the top row's start")


@test
def e_on_a_wrapped_line_opens_its_logical_line():
    # Row 005 wraps over several visual rows; the view's top row is its
    # continuation, so the line to open starts above the screen.
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "wide.txt")
        with open(path, "w") as f:
            f.write("".join(f"row {i:03d}\n" for i in range(1, 5)))
            f.write("row 005 " + "x" * 120 + " tail\n")
            f.write("".join(f"row {i:03d}\n" for i in range(6, 60)))
        with Edit(["--eat", "--color", "never", "--wrap", "always", path], cols=40, rows=12) as ed:
            for _ in range(6):
                ed.send(b"j")
            expect(_rows(ed.screen())[:1] == [b"006"], "row 005's continuation is not on top")
            _to_editor(ed)
            ed.send(b"Z")
            expect(b"Zrow 005" in ed.screen(), "edit did not open the wrapped line's start")


@test
def e_does_nothing_without_a_file():
    with Edit(["--eat", "--color", "never", "-x", "--", "echo", "from a command"],
              cols=80, rows=10) as ed:
        expect(b"e edit" not in ed.screen(), "header offers edit for a command")
        ed.send(b"e")
        screen = ed.screen()
        expect(b"from a command" in screen and b"q exit" in screen, "the viewer did not stay up")


@test
def terminal_is_restored_after_the_editor_exits():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "rows.txt")
        _write_rows(path, 5)
        with Edit(["--eat", "--color", "never", path], cols=60, rows=10) as ed:
            _to_editor(ed)
            expect(b"file  edit  view" in ed.screen(), "e did not reach the editor")
            expect(not termios.tcgetattr(ed.fd)[3] & termios.ICANON, "the editor is not in raw mode")
            ed.send(EXIT)
            status = ed.wait_exit(2.0)
            expect(status == 0, f"the editor did not exit cleanly: {status}")
            expect(termios.tcgetattr(ed.fd)[3] & termios.ICANON, "the terminal was left in raw mode")


@test
def e_after_a_scroll_in_the_same_read_opens_the_scrolled_line():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "rows.txt")
        _write_rows(path, 100)
        with Edit(["--eat", "--color", "never", path], cols=60, rows=12) as ed:
            ed.send(b"jjje")
            ed.send(PROBE_REPLIES)
            ed.send(b"Z")
            expect(b"Zrow 004" in ed.screen(), "e did not see the scroll read with it")


@test
def quit_wins_over_a_later_press_in_the_same_read():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "rows.txt")
        _write_rows(path, 5)
        with Edit(["--eat", "--color", "never", path], cols=60, rows=10) as ed:
            ed.send(b"qe")
            status = ed.wait_exit(1.0)
            expect(status == 0, f"q followed by e did not quit cleanly: {status}")


@test
def the_editor_measures_at_its_own_probed_width():
    # The viewer's terminal reports ambiguous glyphs as two columns wide, the
    # editor's as one: the editor must not keep measuring at two.
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "box.txt")
        with open(path, "w") as f:
            f.write("\u00a7" * 30 + "END\n")
        with Edit(["--eat", "--color", "never", path], cols=50, rows=10, ambiguous_width=2) as ed:
            viewer = ed.screen().decode("utf-8", "replace")
            expect("END" in viewer and "\u00a7" * 30 + "END" not in viewer,
                   "the viewer did not wrap at its own width of two")
            ed.send(b"e")
            ed.send(b"".join(probe_replies(1)))
            screen = ed.screen().decode("utf-8", "replace")
            expect("\u00a7" * 30 + "END" in screen, "the line wrapped at the viewer's width")
