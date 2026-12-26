"""`eat -w`: the live view.

The viewer polls the source and loads it again when it changed, as if
`r` had been pressed: the viewport stays, the marker says what the last
load had to say. It needs a tty and one file, one directory or a command,
and refuses everything else with exit 2 rather than half-working.
"""

import os
import re
import subprocess
import tempfile

from framework import EDIT_BIN, HOME, Edit, expect, pause, test


def _write(path, lines):
    with open(path, "w") as f:
        f.write("\n".join(lines) + "\n")


def _numbered(n, tag):
    return ["line %03d %s" % (i, tag) for i in range(n)]


def _run_cli(argv, timeout=5.0):
    proc = subprocess.run([EDIT_BIN] + argv, capture_output=True, timeout=timeout)
    return proc.returncode, proc.stdout, proc.stderr


def _settles_on(ed, needle, tries=10):
    for _ in range(tries):
        pause(0.2)
        ed.drain()
        if needle in ed.plain:
            return True
    return False


@test
def a_changed_file_is_loaded_without_a_keypress():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "doc.txt")
        _write(path, _numbered(40, "v1"))
        with Edit(["--eat", "--color", "never", "-w", "200ms", path], cols=120, rows=8) as ed:
            expect(b"live 200ms [x]" in ed.plain, "the header does not say it is live")
            for _ in range(10):
                ed.send(b"j")
            expect(b"line 010 v1" in ed.plain, "did not scroll before the change")
            _write(path, _numbered(40, "v2"))
            expect(_settles_on(ed, b"line 010 v2"), "the change was not picked up")
            expect(b"line 000 v2" not in ed.plain, "the reload lost the viewport")
            ed.send(b"q")


@test
def a_changed_command_output_is_loaded_without_a_keypress():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "doc.txt")
        _write(path, _numbered(40, "v1"))
        env = {"EAT_WATCH_INTERVAL_MS": "300"}
        with Edit(["--eat", "--color", "never", "-w", "-x", "--", "cat", path],
                  cols=120, rows=8, env=env) as ed:
            expect(b"live 300ms [x]" in ed.plain, "the env default did not reach the header")
            for _ in range(10):
                ed.send(b"j")
            _write(path, _numbered(40, "v2"))
            expect(_settles_on(ed, b"line 010 v2"), "the change was not picked up")
            expect(b"line 000 v2" not in ed.plain, "the reload lost the viewport")
            ed.send(b"q")


@test
def a_changed_directory_is_listed_without_a_keypress():
    with tempfile.TemporaryDirectory() as d:
        os.mkdir(os.path.join(d, "sub"))
        _write(os.path.join(d, "main.rs"), ["fn main() {}"])
        # 120 columns: the temp dir's path comes before `live` in the header.
        with Edit(["--eat", "--color", "never", "-w", "300ms", d], cols=120, rows=8) as ed:
            expect(_settles_on(ed, b"live 300ms"), "the header does not say it is live")
            expect(b"sub/" in ed.plain and b"main.rs" in ed.plain,
                   f"the listing is not on screen: {ed.plain[:200]!r}")
            _write(os.path.join(d, "later.txt"), ["x"])
            expect(_settles_on(ed, b"later.txt"), "the new entry was not picked up")
            os.remove(os.path.join(d, "main.rs"))
            for _ in range(10):
                pause(0.2)
                ed.drain()
                if b"main.rs" not in ed.screen():
                    break
            expect(b"main.rs" not in ed.screen(), "the removed entry is still listed")
            ed.send(b"q")


@test
def a_vanished_file_keeps_the_screen_and_says_so():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "doc.txt")
        _write(path, _numbered(10, "v1"))
        with Edit(["--eat", "--color", "never", "-w", "200ms", path], cols=80, rows=8) as ed:
            os.remove(path)
            expect(_settles_on(ed, b"[No such file"), "no note in the header")
            screen = ed.screen()
            expect(b"line 000 v1" in screen, "the buffer was blanked")
            _write(path, _numbered(10, "v3"))
            expect(_settles_on(ed, b"line 000 v3"), "the file coming back was not picked up")
            ed.send(b"q")


@test
def watch_refuses_what_the_viewer_cannot_show():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "doc.txt")
        _write(path, ["x"])
        cases = [
            (["--eat", "-w", path], b"needs a tty"),
            (["--eat", "-w", "-x", "--", "cat", path], b"needs a tty"),
            (["--eat", "-w"], b"cannot watch stdin"),
            (["--eat", "-w", "-"], b"cannot watch stdin"),
            (["--eat", "-w", path, path], b"takes a single file"),
            (["--eat", "-w", "-p", d], b"--plain"),
            (["--eat", "-w", "--plain", path], b"--plain"),
        ]
        for argv, why in cases:
            rc, out, err = _run_cli(argv)
            expect(rc == 2, f"{argv}: exit {rc}, want 2: {err!r}")
            expect(why in err, f"{argv}: got {err!r}")


@test
def a_moving_pointer_does_not_hold_off_the_reload():
    # Motion that changes nothing on screen draws no frame, but the poll
    # still has to run while the pointer keeps moving.
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "live.txt")
        _write(path, _numbered(5, "old"))
        with Edit(["--eat", "--color", "never", "-w", "200ms", path], cols=60, rows=10) as ed:
            _write(path, _numbered(5, "new"))
            os.utime(path, (1, 1))
            seen = False
            for i in range(40):
                ed.send(b"\x1b[<35;%d;5M" % (10 + i % 20), settle=0.04)
                if b"new" in ed.plain:
                    seen = True
                    break
            expect(seen, "the reload waited for the pointer to stop")


@test
def keys_between_polls_do_not_put_them_off():
    # Keys every 550ms against a 600ms interval: each lands just before a
    # poll is due. Counted from the last frame, the poll waits for the key
    # after, which halves the polls; on a cadence of its own it does not.
    import re
    import time

    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "live.txt")
        _write(path, ["v00"])
        with Edit(["--eat", "--color", "never", "-w", "600ms", path], cols=60, rows=10) as ed:
            start = time.monotonic()
            version = 0
            next_key = start + 0.55
            while time.monotonic() - start < 4.4:
                version += 1
                _write(path, ["v%02d" % version])
                os.utime(path, (version, version))
                if time.monotonic() >= next_key:
                    ed.send(HOME, settle=0, drain=False)
                    next_key += 0.55
                ed.drain(0.05)
                pause(0.05)
            seen = set(re.findall(rb"v(\d\d)", ed.plain))
            expect(len(seen) >= 6, f"polled {len(seen)} times in 4.4s at 600ms")


@test
def shift_r_turns_the_live_view_on_and_off():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "doc.txt")
        _write(path, _numbered(5, "v1"))
        env = {"EAT_WATCH_INTERVAL_MS": "200"}
        with Edit(["--eat", "--color", "never", "doc.txt"], cols=120, rows=8, env=env, cwd=d) as ed:
            expect(b"R live 200ms [ ]" in ed.screen(), "live without being asked")
            ed.send(b"R")
            expect(b"R live 200ms [x]" in ed.screen(), "R did not turn the live view on")
            _write(path, _numbered(5, "v2"))
            expect(_settles_on(ed, b"line 000 v2"), "the change was not picked up")
            ed.send(b"R")
            expect(b"R live 200ms [ ]" in ed.screen(), "R did not turn the live view off")
            _write(path, _numbered(5, "v3"))
            pause(0.6)
            expect(b"v3" not in ed.screen(), "still loading with the live view off")
            ed.send(b"q")


@test
def a_live_view_looks_the_same_however_it_was_turned_on():
    with tempfile.TemporaryDirectory() as d:
        _write(os.path.join(d, "doc.txt"), _numbered(20, "v1"))

        def screen(argv, keys):
            with Edit(["--eat", "--color", "always", *argv, "doc.txt"], cols=100, rows=8, cwd=d,
                      env={"EAT_WATCH_INTERVAL_MS": "1000"}) as ed:
                ed.send(keys)
                shown = re.sub(rb"\d\d:\d\d:\d\d", b"clock", ed.screen())
                ed.send(b"q")
                return shown

        asked, pressed = screen(["-w"], b""), screen([], b"R")
        expect(b"R live 1s [x]" in asked, f"not live: {asked!r}")
        expect(asked == pressed, f"-w: {asked!r}, R: {pressed!r}")
        static = screen([], b"")
        expect(static.replace(b"live 1s [ ]", b"live 1s [x]") == asked, f"static: {static!r}")
