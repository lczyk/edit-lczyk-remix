"""The command line before the TUI starts.

A usage error goes to stderr with a failing exit code, so a script can
tell it from a clean exit. A path that exists is opened as it stands,
even when its name looks like a `FILE:LINE` goto.
"""

import os
import re
import subprocess
import tempfile
import time

from framework import EDIT_BIN, Edit, expect, pause, test


def _run_cli(argv, cwd=None, timeout=5.0):
    proc = subprocess.run([EDIT_BIN] + argv, capture_output=True, cwd=cwd, timeout=timeout)
    return proc.returncode, proc.stdout, proc.stderr


@test
def unknown_option_is_a_usage_error():
    rc, out, err = _run_cli(["--bogus"])
    expect(rc == 2, f"expected exit code 2, got {rc}")
    expect(b"unknown option" in err, f"expected the message on stderr, got: {err!r}")
    expect(out == b"", f"expected nothing on stdout, got: {out!r}")


@test
def refusing_to_create_fails():
    with tempfile.TemporaryDirectory() as tmp:
        rc, _out, err = _run_cli(["missing.txt"], cwd=tmp)
        expect(rc != 0, f"expected a failing exit code, got {rc}")
        expect(b"refusing to create" in err, f"expected the message on stderr, got: {err!r}")


@test
def existing_file_named_like_a_goto_opens_as_is():
    with tempfile.TemporaryDirectory() as tmp:
        with open(os.path.join(tmp, "notes:2"), "w") as f:
            f.write("literal colon file\n")
        with Edit(["notes:2"], cols=60, rows=10, cwd=tmp) as ed:
            expect(b"literal colon file" in ed.screen(), "the file named notes:2 was not opened")


@test
def goto_line_lands_on_the_top_row():
    with tempfile.TemporaryDirectory() as tmp:
        with open(os.path.join(tmp, "long.txt"), "w") as f:
            f.write("".join(f"row {i:03d}\n" for i in range(1, 101)))
        with Edit(["long.txt:50"], cols=40, rows=12, cwd=tmp) as ed:
            # The screen carries no newlines; rows follow one another in order.
            rows = re.findall(rb"row (\d{3})", ed.screen())
            expect(rows[:1] == [b"050"], f"line 50 is not the top row: {rows[:3]!r}")


@test
def goto_near_the_end_keeps_the_last_page_full():
    with tempfile.TemporaryDirectory() as tmp:
        with open(os.path.join(tmp, "long.txt"), "w") as f:
            f.write("".join(f"row {i:03d}\n" for i in range(1, 101)))
        with Edit(["long.txt:99"], cols=40, rows=12, cwd=tmp) as ed:
            # Ten text rows: 092..100 and the empty line after the last newline.
            rows = re.findall(rb"row (\d{3})", ed.screen())
            want = [b"%03d" % i for i in range(92, 101)]
            expect(rows[:9] == want, f"last page not full: {rows[:9]!r}")


@test
def a_parent_relative_path_opens_the_parent_file():
    with tempfile.TemporaryDirectory() as tmp:
        child = os.path.join(tmp, "child")
        os.mkdir(child)
        with open(os.path.join(tmp, "notes.txt"), "w") as f:
            f.write("the parent file\n")
        with open(os.path.join(child, "notes.txt"), "w") as f:
            f.write("the child file\n")
        with Edit(["../notes.txt"], cols=60, rows=10, cwd=child) as ed:
            screen = ed.screen()
            expect(b"the parent file" in screen, f"../notes.txt opened the wrong file: {screen!r}")


@test
def a_dangling_symlink_named_like_a_goto_is_not_a_goto():
    with tempfile.TemporaryDirectory() as tmp:
        with open(os.path.join(tmp, "notes"), "w") as f:
            f.write("the real notes\n")
        os.symlink(os.path.join(tmp, "nowhere"), os.path.join(tmp, "notes:2"))
        rc, _out, err = _run_cli(["notes:2"], cwd=tmp)
        expect(rc != 0, f"expected a refusal, got exit {rc}")
        expect(b"refusing to create" in err, f"expected a create refusal, got: {err!r}")


@test
def no_file_prints_help_on_stderr():
    rc, out, err = _run_cli([])
    expect(rc == 2, f"expected exit code 2, got {rc}")
    expect(b"Usage: edit" in err and out == b"", f"help not on stderr: out={out!r}")
    rc, out, _err = _run_cli(["--help"])
    expect(rc == 0 and b"Usage: edit" in out, "--help must print to stdout and succeed")


@test
def a_name_that_is_not_utf8_is_refused_cleanly():
    bad = b"x\xffy"
    proc = subprocess.run([EDIT_BIN, "--eat", bad], capture_output=True, timeout=5)
    expect(proc.returncode == 2, f"eat: expected exit code 2, got {proc.returncode}")
    expect(b"not valid utf-8" in proc.stderr and b"panicked" not in proc.stderr,
           f"eat: {proc.stderr!r}")
    proc = subprocess.run([EDIT_BIN, bad], capture_output=True, timeout=5)
    expect(proc.returncode == 1, f"edit: expected exit code 1, got {proc.returncode}")
    expect(b"refusing to create" in proc.stderr and b"panicked" not in proc.stderr,
           f"edit: {proc.stderr!r}")


@test
def goto_at_a_wrap_boundary_puts_the_caret_row_on_top():
    # A column exactly where the line wraps is the start of the next row,
    # which is where the caret is drawn and so the row that goes on top.
    with tempfile.TemporaryDirectory() as tmp:
        text = "".join(chr(ord("a") + i % 26) for i in range(300))
        with open(os.path.join(tmp, "wide.txt"), "w") as f:
            f.write("short\n" * 30 + text + "\n" + "short\n" * 30)
        # `screen()` repaints one column narrower first; the last frame is
        # the one at the real width.
        def last_frame(ed):
            return ed.screen().split(b"file  edit  view")[-1]

        with Edit(["wide.txt:31"], cols=40, rows=12, cwd=tmp) as ed:
            first_row = re.search(rb"(abcd[a-z]+)", last_frame(ed)).group(1)
        width = len(first_row)
        with Edit([f"wide.txt:31:{width + 1}"], cols=40, rows=12, cwd=tmp) as ed:
            want = text[width:width + 8].encode()
            top = re.search(rb"\x94\x82 ?([a-z]+)", last_frame(ed))
            expect(top and top.group(1).startswith(want),
                   f"top row is not the wrapped continuation: {top and top.group(1)!r}")


@test
def a_path_that_cannot_be_looked_up_is_an_error_not_a_missing_file():
    # A symlink loop fails the lookup for any user, root included, which a
    # chmod'ed directory does not.
    with tempfile.TemporaryDirectory() as tmp:
        loop = os.path.join(tmp, "loop.txt")
        os.symlink(loop, loop)
        rc, _out, err = _run_cli([loop])
        expect(rc == 1, f"expected exit code 1, got {rc}")
        expect(b"refusing to create" not in err and b"symbolic links" in err,
               f"expected the lookup error: {err!r}")


@test
def eat_unknown_option_is_a_usage_error():
    proc = subprocess.run([EDIT_BIN, "--eat", "--bogus"], capture_output=True, timeout=5)
    expect(proc.returncode == 2, f"expected exit code 2, got {proc.returncode}")
    expect(b"--bogus" in proc.stderr, f"expected the option named on stderr: {proc.stderr!r}")


@test
def a_narrow_terminal_gets_its_rail_width_from_the_start():
    # Below 60 columns the minimap rail is one cell, not two. Sized late, the
    # rail changes the wrap width under the opening layout, so lines that wrap
    # at one width and fit at the other are laid out again at the next frame.
    # `screen()` resizes, which relays out too, so this reads the raw output.
    with tempfile.TemporaryDirectory() as tmp:
        with open(os.path.join(tmp, "fit.txt"), "w") as f:
            for i in range(1, 101):
                f.write(("L%03d" % i).ljust(43, "x") + "\n")
        with Edit(["fit.txt:100"], cols=50, rows=14, cwd=tmp) as ed:
            ed.drain()
            expect(re.search(rb"L099x{39}", ed.plain),
                   "the opening layout did not fit the lines to the one-cell rail")
            mark = ed.mark()
            pause(0.6)
            # a late rail waits for a frame, so give it one: a step right,
            # which repaints the status and nothing else
            ed.send(b"\x1b[C")
            late = ed.plain_since(mark)
            expect(b"100:2" in late, f"no frame after the key: {late[-120:]!r}")
            expect(b"L09" not in late, f"the text was laid out again: {late[:120]!r}")


@test
def a_terminal_that_never_answers_the_probe_still_gets_the_editor():
    with tempfile.TemporaryDirectory() as tmp:
        with open(os.path.join(tmp, "notes.txt"), "w") as f:
            f.write("hello\n")
        with Edit(["notes.txt"], cols=60, rows=10, cwd=tmp, answer_probe=False) as ed:
            deadline = time.monotonic() + 8
            while b"hello" not in ed.plain and time.monotonic() < deadline:
                ed.drain(0.2)
            expect(b"hello" in ed.plain, "the editor never opened")


@test
def a_probe_reply_cut_off_midway_still_gets_the_editor():
    # The probe gives up on the terminal partway through an escape sequence;
    # what is read after it must not be taken as the rest of that sequence.
    from framework import EXIT

    with tempfile.TemporaryDirectory() as tmp:
        with open(os.path.join(tmp, "notes.txt"), "w") as f:
            f.write("hello\n")
        with Edit(["notes.txt"], cols=60, rows=10, cwd=tmp, answer_probe=False) as ed:
            expect(ed.wait_probe(0), "the editor exited before probing")
            os.write(ed.fd, b"\x1b]10;rgb:ff/")
            deadline = time.monotonic() + 8
            while b"hello" not in ed.plain and time.monotonic() < deadline:
                ed.drain(0.2)
            expect(b"hello" in ed.plain, "the editor never opened")
            ed.send(EXIT)
            status = ed.wait_exit(2.0)
            expect(status == 0, f"the editor did not exit cleanly: {status}")


@test
def an_association_overrides_a_known_extension_from_the_start():
    with tempfile.TemporaryDirectory() as tmp:
        os.makedirs(os.path.join(tmp, "cfg", "edit"))
        with open(os.path.join(tmp, "cfg", "edit", "associations.yaml"), "w") as f:
            f.write('associations:\n  "*.rs": python\n')
        with open(os.path.join(tmp, "main.rs"), "w") as f:
            f.write("fn main() {}\n")
        env = {"XDG_CONFIG_HOME": os.path.join(tmp, "cfg")}
        with Edit(["main.rs"], cols=80, rows=10, cwd=tmp, env=env) as ed:
            screen = ed.screen()
            expect(b"[Python]" in screen, f"the association was not applied: {screen[-160:]!r}")


@test
def eat_numbers_input_without_a_path():
    piped = subprocess.run([EDIT_BIN, "--eat", "-n"], input=b"x\ny\n", capture_output=True, timeout=5)
    expect(piped.stdout == b"1 | x\n2 | y\n", f"stdin: {piped.stdout!r}")
    ran = subprocess.run(
        [EDIT_BIN, "--eat", "-nx", "--", "echo", "hi"], capture_output=True, timeout=5
    )
    expect(ran.stdout == b"1 | hi\n", f"a command: {ran.stdout!r}")


@test
def help_version_and_languages_survive_a_reader_that_is_gone():
    asks = [["--help"], ["--version"], ["-L", "plain"]]
    for argv in asks + [["--eat", *ask] for ask in asks]:
        gone, out = os.pipe()
        os.close(gone)
        try:
            proc = subprocess.run([EDIT_BIN, *argv], stdout=out, stderr=subprocess.PIPE, timeout=5)
        finally:
            os.close(out)
        expect(proc.returncode == 0, f"{argv}: {proc.returncode} {proc.stderr!r}")


@test
def a_pager_that_does_not_start_leaves_no_colour_behind():
    with tempfile.TemporaryDirectory() as tmp:
        with open(os.path.join(tmp, "main.rs"), "w") as f:
            f.write("fn main() {}\n")
        proc = subprocess.run(
            [EDIT_BIN, "--eat", "--paging=always", "main.rs"],
            capture_output=True,
            cwd=tmp,
            env={**os.environ, "NO_COLOR": "", "FORCE_COLOR": "", "EAT_PAGER": "/no/such/pager"},
            timeout=5,
        )
    expect(proc.stdout == b"fn main() {}\n", f"got: {proc.stdout!r}")


@test
def a_pager_is_a_tty_for_colour_and_no_more():
    with tempfile.TemporaryDirectory() as tmp:
        with open(os.path.join(tmp, "main.rs"), "w") as f:
            f.write("fn main() {}\n")
        for no_color, coloured in (("", True), ("1", False)):
            proc = subprocess.run(
                [EDIT_BIN, "--eat", "--paging=always", "main.rs"],
                capture_output=True,
                cwd=tmp,
                env={**os.environ, "NO_COLOR": no_color, "FORCE_COLOR": "", "EAT_PAGER": "cat"},
                timeout=5,
            )
            expect((b"\x1b[" in proc.stdout) == coloured, f"NO_COLOR={no_color}: {proc.stdout!r}")


@test
def control_characters_in_a_name_stay_out_of_the_statusbar():
    with tempfile.TemporaryDirectory() as tmp:
        name = "a\x1b]0;owned\x07b"
        with open(os.path.join(tmp, name), "w") as f:
            f.write("body\n")
        with Edit([name], cols=80, rows=10, cwd=tmp) as ed:
            expect(b"body" in ed.screen(), "the file did not open")
            expect(b"\x1b]0;owned" not in ed.buf, "the name reached the terminal raw")
