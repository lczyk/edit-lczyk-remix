"""Opening files from a live listing in eat.

The arrow keys move a shaded row, Enter opens it over the listing and Esc
comes back to it. Right on a file opens it in a pane next to the listing.
Without colour there is no shade, so the row carries a `<` on its right edge,
which is what most of these look for.
"""

import base64
import os
import re
import tempfile

from framework import (
    BACKSPACE,
    COPY,
    DOWN,
    END,
    ENTER,
    ESC,
    HOME,
    LEFT,
    RIGHT,
    UP,
    Edit,
    _set_winsize,
    expect,
    pause,
    test,
)

PAGE_DOWN = b"\x1b[6~"
WHEEL_RIGHT = b"\x1b[<67;5;5M"


def _tree(d, files):
    for name in files:
        path = os.path.join(d, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write("".join(f"{name} line {i}\n" for i in range(40)))


def _browse(d, argv=("-w", "300ms"), rows=12, color="never", cols=60):
    return Edit(["--eat", "--color", color, *argv], cols=cols, rows=rows, cwd=d)


def _frame(ed):
    # `screen()` repaints more than once, and a live view adds headers of its
    # own after that. The last piece with a body is what is on screen.
    pieces = re.split(rb"(?=\S+ @ \d\d:\d\d:\d\d)", ed.screen())
    return next((p for p in reversed(pieces) if len(p) > 300), b"")


def _selected(ed):
    # The mark is alone at the end of its row; names here have no `<`.
    return [r.decode() for r in re.findall(rb"([\w.]+/?) *<", _frame(ed))]


def _wait(ed, cond, what, tries=10):
    for _ in range(tries):
        if cond():
            return
        pause(0.1)
        ed.drain()
    expect(False, f"{what}: {_frame(ed)!r}")


@test
def the_arrows_move_one_selected_row():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["a.txt", "b.txt", "c.txt"])
        with _browse(d) as ed:
            _wait(ed, lambda: _selected(ed) == ["a.txt"], "the first row is not selected")
            for key, want in [(UP, "a.txt"), (DOWN, "b.txt"), (DOWN, "c.txt"), (DOWN, "c.txt"),
                              (HOME, "a.txt"), (END, "c.txt")]:
                ed.send(key)
                expect(_selected(ed) == [want], f"{key!r}: {_selected(ed)}, want {want}")


@test
def right_and_left_open_and_close_a_directory_in_place():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["sub/deep/a.txt", "sub/b.txt", "z.txt"])
        with _browse(d) as ed:
            _wait(ed, lambda: _selected(ed) == ["sub/"], "no listing")
            for key, want, shown in [
                (LEFT, "sub/", 0),
                (RIGHT, "sub/", 2),
                (RIGHT, "deep/", 2),
                (RIGHT, "deep/", 3),
                (DOWN, "a.txt", 3),
                (LEFT, "deep/", 3),
                (LEFT, "deep/", 2),
                (LEFT, "sub/", 2),
                (LEFT, "sub/", 0),
            ]:
                ed.send(key)
                _wait(ed, lambda: _selected(ed) == [want]
                      and len(re.findall(rb"\|-- |`-- ", _frame(ed))) == shown,
                      f"{key!r} did not get to {want} with {shown} rows below")


@test
def an_open_directory_is_still_open_after_a_reload_and_on_the_way_back():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["sub/a.txt", "z.txt"])
        with _browse(d) as ed:
            _wait(ed, lambda: _selected(ed) == ["sub/"], "no listing")
            ed.send(RIGHT)
            _wait(ed, lambda: b"a.txt" in _frame(ed), "the directory did not open")
            ed.send(DOWN)
            _wait(ed, lambda: _selected(ed) == ["a.txt"], "not opened")
            _tree(d, ["sub/b.txt"])
            _wait(ed, lambda: b"b.txt" in _frame(ed), "the new file is not listed")
            ed.send(ENTER)
            _wait(ed, lambda: b"a.txt line 0" in _frame(ed), "the file did not open")
            _tree(d, ["sub/c.txt"])
            ed.send(ESC)
            _wait(ed, lambda: _selected(ed) == ["a.txt"] and b"c.txt" in _frame(ed),
                  "closed on the way back")


@test
def closing_a_directory_scrolled_away_shows_its_row():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["sub/f%02d.txt" % i for i in range(40)] + ["z.txt"])
        with _browse(d, ["-w", "300ms", "-T"], rows=8) as ed:
            _wait(ed, lambda: _selected(ed) == ["sub/"], "no listing")
            for _ in range(6):
                ed.send(b"\x1b[<65;5;5M")
            _wait(ed, lambda: _selected(ed) == [], "the wheel did not scroll")
            ed.send(LEFT)
            _wait(ed, lambda: _selected(ed) == ["sub/"] and b"z.txt" in _frame(ed), "not closed")


@test
def the_selected_row_is_shaded_in_colour():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["a.txt", "b.txt"])
        with _browse(d, color="always") as ed:
            _wait(ed, lambda: b"b.txt" in ed.plain, "no listing")
            mark = ed.mark()
            ed.send(DOWN)
            moved = ed.buf[mark:]

            def background(name):
                expect(name in moved, f"{name!r} was not repainted: {moved!r}")
                return re.findall(rb"\x1b\[(4[89]|4[0-7]|10[0-7])\b", moved.split(name)[0])[-1:]

            expect(background(b"b.txt") == [b"48"], f"the selected row has no shade: {moved!r}")
            expect(background(b"a.txt") != [b"48"], f"the row left is still shaded: {moved!r}")
            expect(_selected(ed) == [], "a colour listing has the colourless mark")


@test
def enter_opens_a_file_live_and_esc_returns_to_its_row():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["a.txt", "b.txt", "sub/c.txt"])
        with _browse(d, ["-w", "300ms", "-T"]) as ed:
            _wait(ed, lambda: b"b.txt" in ed.plain, "no listing")
            ed.send(DOWN)
            expect(_selected(ed) == ["c.txt"], f"selected {_selected(ed)}")
            ed.send(ENTER)
            screen = _frame(ed)
            expect(b"sub/c.txt line 0" in screen, f"the file did not open: {screen!r}")
            expect(b"live 300ms" in screen, "the file is not live as the listing was")
            with open(os.path.join(d, "sub/c.txt"), "w") as f:
                f.write("changed\n")
            _wait(ed, lambda: b"changed" in _frame(ed), "the open file is not watched")
            for back in (ESC, BACKSPACE):
                ed.send(back)
                _wait(ed, lambda: _selected(ed) == ["c.txt"], f"{back!r} did not go back")
                ed.send(ENTER)
                _wait(ed, lambda: b"changed" in _frame(ed), "did not open again")
            ed.send(ESC)
            _wait(ed, lambda: _selected(ed) == ["c.txt"], "not back in the listing")
            ed.send(BACKSPACE)
            expect(_selected(ed) == ["c.txt"], "backspace left the first view")
            ed.send(ESC)
            expect(ed.wait_exit(3) == 0, "esc in the first view did not quit")


@test
def coming_back_keeps_the_scroll_and_a_file_opens_at_its_top():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["f%02d.txt" % i for i in range(40)])
        with _browse(d, rows=11) as ed:
            _wait(ed, lambda: _selected(ed) == ["f00.txt"], "no listing")
            for _ in range(2):
                ed.send(PAGE_DOWN)
            ed.send(UP)
            before = re.findall(rb"f\d\d\.txt", _frame(ed))
            expect(_selected(ed) == ["f17.txt"], f"selected {_selected(ed)}")
            ed.send(ENTER)
            expect(b"f17.txt line 0" in _frame(ed), "the file did not open at its top")
            for _ in range(5):
                ed.send(DOWN)
            lines = re.findall(rb"line (\d+)", _frame(ed))
            expect(lines[:1] == [b"5"], f"the arrows do not scroll the file: {lines}")
            ed.send(ESC)
            _wait(ed, lambda: _selected(ed) == ["f17.txt"], "the selection moved")
            after = re.findall(rb"f\d\d\.txt", _frame(ed))
            expect(after == before, f"the listing scrolled: {before} then {after}")


@test
def rewrapping_keeps_the_selection_on_screen():
    # Each name takes three rows wrapped, so the ones above the selected one
    # push it off the bottom unless the listing scrolls after them.
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["%02d" % i + "y" * 120 for i in range(12)])
        with _browse(d, ["-w", "300ms", "--wrap", "never"], rows=10) as ed:
            _wait(ed, lambda: re.search(rb"00y+<", _frame(ed)), "no listing")
            for _ in range(8):
                ed.send(DOWN)
            _wait(ed, lambda: re.search(rb"08y+<", _frame(ed)), "row 08 is not selected")
            ed.send(b"w")
            _wait(ed, lambda: re.search(rb"08y+ *<", _frame(ed)), "wrapping hid the selection")


@test
def coming_back_keeps_the_columns_scrolled_to():
    # The file is far narrower than the listing, so its width must not bound
    # where the listing goes back to.
    with tempfile.TemporaryDirectory() as d:
        name = "".join("%03d" % i for i in range(40))
        _tree(d, [name])
        with open(os.path.join(d, name), "w") as f:
            f.write("ab\n")
        with _browse(d, ["-w", "300ms", "--wrap", "never"]) as ed:
            _wait(ed, lambda: b"000001" in _frame(ed), "no listing")
            for _ in range(5):
                ed.send(WHEEL_RIGHT)
            columns = re.findall(rb"\d{9,}", _frame(ed))
            expect(columns and b"000001" not in columns[0], f"did not scroll right: {columns}")
            ed.send(ENTER)
            _wait(ed, lambda: b"ab" in _frame(ed), "the file did not open at its first column")
            ed.send(ESC)
            _wait(ed, lambda: re.findall(rb"\d{9,}", _frame(ed)) == columns, "columns lost")


@test
def control_characters_in_a_name_stay_out_of_the_header():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["a\x1b]0;owned\x07b"])
        with _browse(d) as ed:
            _wait(ed, lambda: b"owned" in _frame(ed), "no listing")
            ed.send(ENTER)
            _wait(ed, lambda: b"a\\u{1b}]0;owned\\u{7}b @" in ed.screen(), "no escaped name")
            expect(b"\x1b]0;owned" not in ed.buf, "the name reached the terminal raw")


@test
def a_live_listing_catches_up_on_the_way_back():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["a.txt"])
        with _browse(d, ["-w", "60m"]) as ed:
            _wait(ed, lambda: b"a.txt" in _frame(ed), "no listing")
            ed.send(ENTER)
            _wait(ed, lambda: b"a.txt line 0" in _frame(ed), "the file did not open")
            _tree(d, ["b.txt"])
            ed.send(ESC)
            _wait(ed, lambda: b"b.txt" in _frame(ed), "the new file is not listed")


@test
def rewrapping_keeps_all_of_the_selected_row_on_screen():
    # On the bottom row, the size column alone stays when the name wraps.
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["%02d" % i + "y" * 60 for i in range(12)])
        with _browse(d, ["-w", "300ms", "--wrap", "never"], rows=5) as ed:
            _wait(ed, lambda: re.search(rb"00y+<", _frame(ed)), "no listing")
            for _ in range(3):
                ed.send(DOWN)
            _wait(ed, lambda: re.search(rb"03y+<", _frame(ed)), "row 03 is not selected")
            ed.send(b"w")
            _wait(ed, lambda: re.search(rb"03y+.*<.*y+ *<", _frame(ed), re.S), "half a row")


@test
def an_unreadable_file_is_not_handed_to_the_editor():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["a.txt"])
        os.chmod(os.path.join(d, "a.txt"), 0)
        with _browse(d) as ed:
            _wait(ed, lambda: b"a.txt" in _frame(ed), "no listing")
            ed.send(b"e")
            _wait(ed, lambda: b"[a.txt: Permission denied" in ed.screen(), "no reason")


@test
def rows_coming_and_going_leave_the_selection_on_its_file():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["b.txt", "c.txt", "d.txt"])
        with _browse(d) as ed:
            _wait(ed, lambda: _selected(ed) == ["b.txt"], "no listing")
            ed.send(DOWN)
            _tree(d, ["a.txt"])
            _wait(ed, lambda: b"a.txt" in _frame(ed), "the new file is not listed")
            expect(_selected(ed) == ["c.txt"], f"selected {_selected(ed)}")
            os.remove(os.path.join(d, "c.txt"))
            _wait(ed, lambda: _selected(ed) == ["d.txt"], "the next file is not selected")


@test
def a_row_that_cannot_be_opened_says_why():
    with tempfile.TemporaryDirectory() as d:
        os.mkfifo(os.path.join(d, "pipe"))
        with _browse(d) as ed:
            _wait(ed, lambda: _selected(ed) == ["pipe"], "no listing")
            ed.send(ENTER)
            _wait(ed, lambda: b"[pipe: not a regular file]" in ed.screen(), "no reason")
            ed.send(DOWN)
            _wait(ed, lambda: b"not a regular" not in ed.screen(), "it outlived the next key")
            ed.send(UP)
            ed.send(b"e")
            _wait(ed, lambda: b"[pipe: not a regular file]" in ed.screen(), "no reason for e")


@test
def e_on_a_row_edits_that_file():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["a.txt", "b.txt"])
        with _browse(d) as ed:
            _wait(ed, lambda: _selected(ed) == ["a.txt"], "no listing")
            ed.send(DOWN)
            mark = ed.mark()
            ed.send(b"e", drain=False)
            ed.answer_probe(mark)
            screen = ed.screen()
            expect(b"file  edit  view" in screen and b"b.txt line 0" in screen,
                   f"b.txt is not in the editor: {screen!r}")


def _split(ed, row, line):
    # A row of the listing and a line of the preview on one row of the screen.
    return re.search(rb"%s +<\W*%s" % (re.escape(row), re.escape(line)), _frame(ed))


@test
def right_on_a_file_opens_a_pane_that_left_closes():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["a.txt", "b.txt", "c.txt"])
        with _browse(d, cols=100) as ed:
            _wait(ed, lambda: _selected(ed) == ["a.txt"], "no listing")
            ed.send(DOWN)
            for back in (LEFT, ESC, BACKSPACE):
                ed.send(RIGHT)
                _wait(ed, lambda: _split(ed, b"b.txt", b"b.txt line 1"), "no pane")
                expect(b"b.txt @" in ed.screen(), "the header is not the file's")
                # the keys are the pane's, and Right has nowhere further to go.
                for key in (DOWN, DOWN, RIGHT):
                    ed.send(key)
                _wait(ed, lambda: _split(ed, b"b.txt", b"b.txt line 3"), "did not scroll")
                ed.send(back)
                _wait(ed, lambda: _selected(ed) == ["b.txt"] and b"line" not in _frame(ed),
                      f"{back!r} did not close the pane")
            ed.send(RIGHT)
            ed.send(b"q")
            expect(ed.wait_exit(3) == 0, "q in the pane did not quit")


@test
def the_listing_and_the_pane_are_both_live():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["b.txt", "c.txt"])
        with _browse(d, cols=100) as ed:
            _wait(ed, lambda: _selected(ed) == ["b.txt"], "no listing")
            ed.send(RIGHT)
            _wait(ed, lambda: _split(ed, b"b.txt", b"b.txt line 0"), "no pane")
            _tree(d, ["a.txt"])
            _wait(ed, lambda: _split(ed, b"b.txt", b"b.txt line 1"), "the listing is not live")
            with open(os.path.join(d, "b.txt"), "w") as f:
                f.write("zero\nchanged\n")
            _wait(ed, lambda: _split(ed, b"b.txt", b"changed"), "the pane is not live")
            os.remove(os.path.join(d, "b.txt"))
            _wait(ed, lambda: b"[No such file" in ed.screen(), "nothing said it is gone")
            expect(b"changed" in _frame(ed), "the pane did not keep what it had")


@test
def enter_in_the_pane_has_it_take_the_window():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["a.txt", "b.txt"])
        with _browse(d, cols=100) as ed:
            _wait(ed, lambda: _selected(ed) == ["a.txt"], "no listing")
            for key in (DOWN, RIGHT, DOWN, DOWN):
                ed.send(key)
            _wait(ed, lambda: _split(ed, b"b.txt", b"b.txt line 3"), "no pane")
            ed.send(ENTER)
            _wait(ed, lambda: b"a.txt" not in _frame(ed), "the listing is still there")
            lines = re.findall(rb"line (\d+)", _frame(ed))
            expect(lines[:1] == [b"2"], f"the file scrolled: {lines}")
            ed.send(LEFT)
            expect(b"line 2" in _frame(ed), "left closed a file that has the window")
            ed.send(ESC)
            _wait(ed, lambda: _selected(ed) == ["b.txt"], "not back in the listing")


@test
def a_narrow_window_is_not_split():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["a.txt", "b.txt"])
        with _browse(d, cols=60) as ed:
            _wait(ed, lambda: _selected(ed) == ["a.txt"], "no listing")
            ed.send(RIGHT)
            _wait(ed, lambda: b"a.txt line 0" in _frame(ed), "the file did not open")
            expect(b"b.txt" not in _frame(ed), "the listing is next to it")
            ed.send(LEFT)
            _wait(ed, lambda: _selected(ed) == ["a.txt"], "left did not go back")


@test
def left_scrolls_an_unwrapped_pane_back_before_it_closes_it():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["a.txt"])
        with open(os.path.join(d, "a.txt"), "w") as f:
            f.write("".join("%03d" % i for i in range(60)) + "\n")
        with _browse(d, ["-w", "300ms", "--wrap", "never"], cols=100) as ed:
            _wait(ed, lambda: _selected(ed) == ["a.txt"], "no listing")
            ed.send(RIGHT)
            _wait(ed, lambda: b"000001002" in _frame(ed), "no pane")
            ed.send(RIGHT)
            _wait(ed, lambda: b"000001002" not in _frame(ed), "did not scroll")
            ed.send(LEFT)
            _wait(ed, lambda: b"000001002" in _frame(ed), "did not scroll back")
            ed.send(LEFT)
            _wait(ed, lambda: b"000001" not in _frame(ed), "did not close")


@test
def only_files_are_previewed():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["sub/a.txt"])
        os.symlink("sub", os.path.join(d, "x"))
        os.mkfifo(os.path.join(d, "y"))
        with _browse(d, cols=100) as ed:
            _wait(ed, lambda: _selected(ed) == ["sub/"], "no listing")
            ed.send(DOWN)
            before = _frame(ed)
            expect(re.search(rb"x\S* .*<", before), f"the link is not selected: {before!r}")
            ed.send(RIGHT)
            expect(b"a.txt" not in _frame(ed), "right went through a link to a directory")
            ed.send(DOWN)
            ed.send(RIGHT)
            _wait(ed, lambda: b"[y: not a regular file]" in ed.screen(), "a pipe was not refused")


@test
def splitting_and_joining_keeps_the_selection_on_screen():
    # The names wrap in half the window only, which moves every row.
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["%02d" % i + "y" * 70 for i in range(20)])
        with _browse(d, rows=10, cols=100) as ed:
            _wait(ed, lambda: re.search(rb"00y+ *<", _frame(ed)), "no listing")
            for _ in range(8):
                ed.send(DOWN)
            _wait(ed, lambda: re.search(rb"08y+ *<", _frame(ed)), "row 08 is not selected")
            ed.send(RIGHT)
            _wait(ed, lambda: re.search(rb"08y+ *<", _frame(ed)) and b"line 0" in _frame(ed),
                  "splitting hid the selection")
            ed.send(LEFT)
            _wait(ed, lambda: re.search(rb"08y{70} *<", _frame(ed)), "joining hid it")


@test
def the_mouse_scrolls_and_selects_on_either_side():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["f%02d.txt" % i for i in range(40)])
        with _browse(d, cols=100) as ed:
            _wait(ed, lambda: _selected(ed) == ["f00.txt"], "no listing")
            ed.send(RIGHT)
            _wait(ed, lambda: _split(ed, b"f00.txt", b"f00.txt line 0"), "no pane")
            ed.send(b"\x1b[<65;80;5M")
            _wait(ed, lambda: b"f00.txt line 0" not in _frame(ed), "the pane did not scroll")
            expect(_selected(ed) == ["f00.txt"], "the listing scrolled along")
            ed.send(b"\x1b[<65;5;5M")
            _wait(ed, lambda: _selected(ed) == [], "the listing did not scroll")

            # nothing is selected in the pane, so the listing's is copied.
            mark = ed.mark()
            for event in (b"0;1;5M", b"32;20;5M", b"0;20;5m"):
                ed.send(b"\x1b[<" + event)
            ed.send(COPY)
            copied = re.findall(rb"\x1b\]52;c;([\w+/=]+)", ed.buf[mark:])
            expect(copied and re.search(rb"f\d\d\.txt$", base64.b64decode(copied[-1]).rstrip()),
                   f"not copied from the listing: {copied}")


@test
def a_split_window_can_shrink_to_nothing_much():
    with tempfile.TemporaryDirectory() as d:
        _tree(d, ["a.txt", "b.txt"])
        with _browse(d, ["-w", "300ms", "-n"], cols=100) as ed:
            _wait(ed, lambda: _selected(ed) == ["a.txt"], "no listing")
            ed.send(RIGHT)
            for cols, rows in [(40, 12), (9, 5), (2, 2), (1, 1), (100, 12)]:
                _set_winsize(ed.fd, cols, rows)
                pause(0.1)
                ed.drain()
                ed.send(DOWN)
            _wait(ed, lambda: b"b.txt" in _frame(ed) and b"a.txt line 7" in _frame(ed),
                  "did not come back")
            ed.send(LEFT)
            _wait(ed, lambda: _selected(ed) == ["a.txt"], "the pane did not close")
