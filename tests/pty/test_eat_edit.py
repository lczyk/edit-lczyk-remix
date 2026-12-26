"""`e` in eat's viewer opens the file in the editor, in the same process.

The editor takes over at the line the viewer had on its top row, and
leaves the terminal as it found it when it exits. A source with no file
behind it has nothing to edit, so `e` does nothing there.
"""

import os
import re
import tempfile
import termios

from framework import EXIT, Edit, expect, test


def _rows(screen):
    return re.findall(rb"row (\d{3})", screen)


def _write_rows(path, n):
    with open(path, "w") as f:
        f.write("".join(f"row {i:03d}\n" for i in range(1, n + 1)))


def _to_editor(ed, keys=b"e", ambiguous_width=1):
    # The editor probes the terminal on startup just as the viewer did.
    mark = ed.mark()
    ed.send(keys, drain=False)
    ed.answer_probe(mark, ambiguous_width)


def _editor_frame(ed):
    return ed.screen().split(b"file  edit  view")[-1]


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
        with Edit(["--eat", "--color", "never", "--wrap", "always", "wide.txt"],
                  cols=40, rows=12, cwd=d) as ed:
            for _ in range(6):
                ed.send(b"j")
            above = ed.screen().split(b"wide.txt @")[-1].split(b"row 006")[0]
            expect(b"tail" in above and b"row 005" not in above,
                   f"row 005's continuation is not on top: {above!r}")
            _to_editor(ed)
            ed.send(b"Z")
            frame = _editor_frame(ed)
            expect(_rows(frame)[:1] == [b"005"] and b"Zrow 005" in frame,
                   f"edit did not open the wrapped line at its start: {_rows(frame)[:3]!r}")


@test
def e_does_nothing_without_a_file():
    with Edit(["--eat", "--color", "never", "-x", "--", "echo", "from a command"],
              cols=80, rows=10) as ed:
        expect(b"e edit" not in ed.screen(), "header offers edit for a command")
        ed.send(b"e")
        screen = ed.screen()
        expect(b"from a command" in screen and b"q quit" in screen, "the viewer did not stay up")


@test
def e_without_a_file_leaves_a_clicked_view_where_it_is():
    # A click focuses the textarea. A key the viewer does not act on must not
    # reach it either: the read-only buffer refuses the write, but the
    # textarea still scrolls back to the clicked row. `screen()` resizes,
    # which snaps a focused textarea too, so this reads the raw output: a
    # jump back would have to draw the clicked row again.
    with Edit(["--eat", "--color", "never", "-x", "--", "seq", "-f", "row %03g", "1", "100"],
              cols=60, rows=12) as ed:
        mark = ed.mark()
        ed.send(b"\x1b[<0;10;4M")
        ed.send(b"\x1b[<0;10;4m")
        expect(b"\x1b[?25h" in ed.buf[mark:], "setup: the click did not focus the textarea")
        mark = ed.mark()
        for _ in range(30):
            ed.send(b"j", settle=0.02)
        expect(b"row 031" in ed.plain_since(mark), "setup: j did not scroll the click away")
        for key in (b"e", b"x", "\u00a7".encode()):
            mark = ed.mark()
            ed.send(key)
            expect(b"row 003" not in ed.plain_since(mark), f"{key!r} scrolled back to the click")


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
            _to_editor(ed, b"jjje")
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
            _to_editor(ed, ambiguous_width=1)
            screen = ed.screen().decode("utf-8", "replace")
            expect("\u00a7" * 30 + "END" in screen, "the line wrapped at the viewer's width")
