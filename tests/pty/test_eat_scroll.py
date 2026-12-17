"""Horizontal scroll in the eat viewer.

End re-anchors on the tail and must not reset the columns the reader
scrolled to: a tail snap only moves the vertical offset. Scrolling right
is bounded by the text's own width, so a fast flick crosses a wide line
in one go and stops at its end.
"""

import os
import re
import tempfile

from framework import (
    Edit,
    expect,
    pause,
    test,
)


def _numbered_lines(n):
    # Column 24 (three Right presses at 8 columns each) lands inside the
    # per-line tag, so a row that still shows its tag is one whose
    # horizontal offset was kept.
    return ["line %03d " % i + ("L%02d-" % i) * 30 for i in range(n)]


WHEEL_RIGHT = b"\x1b[<67;10;5M"


def _write(path, lines):
    with open(path, "w") as f:
        f.write("\n".join(lines) + "\n")


@test
def end_keeps_columns():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "long.txt")
        _write(path, _numbered_lines(30))
        with Edit(["--eat", "--color", "never", "--wrap", "never", path],
                  cols=40, rows=8) as ed:
            for _ in range(3):
                ed.send(b"l")
            ed.send(b"g")
            expect(b"L00-L00" in ed.plain, "not scrolled right at the top")
            mark = ed.mark()
            ed.send(b"G")
            frame = ed.plain_since(mark)
            expect(b"L29-L29" in frame, "End did not reach the tail")
            expect(b"line 029" not in frame, "End reset the horizontal offset")
            ed.send(b"q")


def _wide_file(path):
    """A wide line, a block of short ones, then a second wide line.

    Column ~185 carries a distinct tag on each wide line, so what is on
    screen says which columns the viewport is showing.
    """
    _write(path,
           ["start " + "." * 180 + " END"]
           + ["short %d" % i for i in range(20)]
           + ["begin " + "-" * 180 + " TAIL"])


@test
def a_fast_flick_crosses_a_wide_line_in_one_go():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "wide.txt")
        _wide_file(path)
        with Edit(["--eat", "--color", "never", "--wrap", "never", path],
                  cols=40, rows=10) as ed:
            mark = ed.mark()
            # one write, as a trackpad flick arrives: the events queue up
            # faster than frames are painted.
            os.write(ed.fd, WHEEL_RIGHT * 80)
            pause(1.2)
            ed.drain()
            frame = ed.plain_since(mark)
            expect(b"END" in frame, "the flick stalled short of the line's end")


@test
def moving_down_onto_short_lines_keeps_the_columns():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "wide.txt")
        _wide_file(path)
        with Edit(["--eat", "--color", "never", "--wrap", "never", path],
                  cols=40, rows=10) as ed:
            os.write(ed.fd, WHEEL_RIGHT * 80)
            pause(1.2)
            ed.drain()
            expect(b"END" in ed.plain, "did not reach the right edge")
            mark = ed.mark()
            # down through the short block onto the second wide line: the
            # short rows are all left of the viewport, and their width must
            # not drag it back.
            for _ in range(14):
                ed.send(b"j")
            frame = ed.plain_since(mark)
            expect(b"TAIL" in frame, "moving down dragged the viewport back")
            expect(b"begin" not in frame, "viewport landed at column 0")


@test
def a_resize_keeps_the_viewport():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "long.txt")
        _write(path, _numbered_lines(60))
        with Edit(["--eat", "--color", "never", "--wrap", "never", path],
                  cols=40, rows=8) as ed:
            for _ in range(20):
                ed.send(b"j")
            expect(b"line 020" in ed.plain, "did not scroll down before the resize")
            # the viewer never shows a cursor, so the reader's place is the
            # viewport, and a new width must not pull it to the cursor's row.
            screen = ed.screen()
            expect(b"line 020" in screen, f"the resize moved the viewport: {screen[:200]!r}")
            expect(b"line 000" not in screen, "the resize jumped to the top")
            ed.send(b"q")


@test
def keys_read_together_each_count():
    # A held key repeats faster than frames are drawn, so several presses
    # can arrive in one read; each is still a press.
    import re
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "rows.txt")
        _write(path, ["row %03d" % i for i in range(1, 101)])
        with Edit(["--eat", "--color", "never", path], cols=40, rows=10) as ed:
            ed.send(b"jjjjj")
            rows = re.findall(rb"row (\d{3})", ed.screen())
            expect(rows[:1] == [b"006"], f"five presses in one read: {rows[:2]!r}")
            ed.send(b"jq")
            status = ed.wait_exit(1.0)
            expect(status == 0, f"q after j in the same read did not quit cleanly: {status}")


@test
def presses_read_together_apply_in_order():
    import re
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "rows.txt")
        _write(path, ["row %03d" % i for i in range(1, 101)])
        with Edit(["--eat", "--color", "never", path], cols=40, rows=10) as ed:
            ed.send(b"G")
            last_page = re.findall(rb"row (\d{3})", ed.screen())[:1]
        with Edit(["--eat", "--color", "never", path], cols=40, rows=10) as ed:
            ed.send(b"Gk")
            rows = re.findall(rb"row (\d{3})", ed.screen())
            want = [b"%03d" % (int(last_page[0]) - 1)]
            expect(rows[:1] == want, f"k after G: {rows[:2]!r}, want {want!r}")
            ed.send(b"g")
            ed.send(b"kj")
            rows = re.findall(rb"row (\d{3})", ed.screen())
            expect(rows[:1] == [b"002"], f"k at the top then j: {rows[:2]!r}")


@test
def a_copy_read_with_q_still_reaches_the_terminal():
    from framework import primary
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "rows.txt")
        _write(path, ["copy me"])
        with Edit(["--eat", "--color", "never", path], cols=40, rows=8) as ed:
            ed.send(primary("a"))
            mark = ed.mark()
            ed.send(primary("c") + b"q")
            status = ed.wait_exit(1.0)
            expect(status == 0, f"q did not quit cleanly: {status}")
            expect(b"\x1b]52;c;" in ed.buf[mark:], "the copy never reached the terminal")


@test
def a_scroll_right_read_with_a_scroll_down_sees_the_new_rows():
    # The rightward bound comes from the rows on screen: `l` must see the
    # wide row that `j`, read in the same chunk, brought into view. So must
    # a wheel step right after one down.
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "rows.txt")
        wide = "wide" + "".join("<%03d>" % i for i in range(60))
        _write(path, ["s%d" % i for i in range(1, 8)] + [wide] + ["t"] * 20)
        wheel_down, wheel_right = b"\x1b[<65;5;4M", b"\x1b[<67;5;4M"
        for down, right in ((b"j", b"l"), (b"\x1b[B", b"l"), (wheel_down, wheel_right)):
            with Edit(["--eat", "--color", "never", "--wrap", "never", path],
                      cols=40, rows=8) as ed:
                ed.send(down + right)
                screen = ed.screen()
                expect(b"<002>" in screen and b"wide<000>" not in screen,
                       f"the scroll right after {down!r} was lost")


@test
def toggling_wrap_keeps_the_top_line_and_the_selection():
    import base64

    from framework import primary

    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "rows.txt")
        # The first line wraps, so rows and lines differ above the top line.
        # Line 32's tail is past the right edge, and shows only wrapped.
        lines = ["row %03d" % i for i in range(1, 101)]
        lines[0] += " " + "x" * 100
        lines[31] += " " + "y" * 40 + "TAIL"
        _write(path, lines)
        with Edit(["--eat", "--color", "never", "--wrap", "never", path], cols=40, rows=10) as ed:
            for _ in range(30):
                ed.send(b"j", settle=0.02)
            ed.send(primary("a"))
            for wrapped in (True, False):
                ed.send(b"w")
                screen = ed.screen()
                expect((b"TAIL" in screen) == wrapped, f"w did not set wrap {wrapped}")
                # a selection shows its spaces as middle dots
                rows = re.findall(rb"row(?: |\xc2\xb7)(\d{3})", screen)
                expect(rows[:1] == [b"031"], f"w ({wrapped}) moved the view: {rows[:2]!r}")
            mark = ed.mark()
            ed.send(primary("c"))
            copied = re.search(rb"\x1b]52;c;([A-Za-z0-9+/=]*)", ed.buf[mark:])
            expect(copied and b"row 100" in base64.b64decode(copied.group(1)),
                   "w dropped the selection")


@test
def toggling_wrap_near_the_end_keeps_the_top_line():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "rows.txt")
        lines = ["row %03d" % i for i in range(1, 101)]
        lines[98] += " " + "y" * 40 + "TAIL"
        _write(path, lines)
        with Edit(["--eat", "--color", "never", "--wrap", "never", path], cols=40, rows=10) as ed:
            for _ in range(97):
                ed.send(b"j", settle=0.01)
            screen = ed.screen()
            rows = re.findall(rb"row (\d{3})", screen)
            expect(rows[:1] == [b"098"], f"setup: not scrolled to row 098: {rows[:2]!r}")
            expect(b"TAIL" not in screen, "setup: the wide line shows unwrapped")
            ed.send(b"w")
            screen = ed.screen()
            expect(b"TAIL" in screen, "w did not wrap")
            rows = re.findall(rb"row (\d{3})", screen)
            expect(rows[:1] == [b"098"], f"w pulled the view back: {rows[:2]!r}")


@test
def a_resize_keeps_the_top_line_when_lines_wrap():
    from framework import _set_winsize

    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "rows.txt")
        lines = ["row %03d" % i for i in range(1, 41)]
        lines[0] += " " + "x" * 80
        _write(path, lines)
        with Edit(["--eat", "--color", "never", "--wrap", "always", path], cols=34, rows=8) as ed:
            for _ in range(5):
                ed.send(b"j", settle=0.02)
            rows = re.findall(rb"row (\d{3})", ed.screen())
            expect(rows[:1] == [b"003"], f"setup: not scrolled to row 003: {rows[:2]!r}")
            ed.cols = 100
            _set_winsize(ed.fd, ed.cols, ed.rows)
            rows = re.findall(rb"row (\d{3})", ed.screen())
            expect(rows[:1] == [b"003"], f"the resize moved the view: {rows[:2]!r}")


@test
def a_resize_after_a_click_keeps_the_scroll():
    # A click focuses the textarea, which makes its cursor look like the
    # reader's place to a reflow. In the viewer the place is the viewport.
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "rows.txt")
        _write(path, ["row %03d" % i for i in range(1, 101)])
        with Edit(["--eat", "--color", "never", path], cols=40, rows=10) as ed:
            mark = ed.mark()
            ed.send(b"\x1b[<0;10;4M")
            ed.send(b"\x1b[<0;10;4m")
            expect(b"\x1b[?25h" in ed.buf[mark:], "setup: the click did not focus the textarea")
            for _ in range(30):
                ed.send(b"j", settle=0.02)
            # screen() resizes the terminal and back
            rows = re.findall(rb"row (\d{3})", ed.screen().split(b"rows.txt @")[-1])
            expect(rows[:1] == [b"031"], f"the resize moved the view: {rows[:2]!r}")
