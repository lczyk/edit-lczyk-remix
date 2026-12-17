"""eat's viewer honours the colour choice: `--color never` and `NO_COLOR`
paint the view without colour, as they do the streamed output."""

import os
import re
import tempfile

from framework import Edit, expect, test


@test
def color_never_paints_without_colour():
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "main.rs")
        with open(path, "w") as f:
            f.write('fn main() {\n    let s = "text"; // note\n}\n')
        colour = re.compile(rb"\x1b\[[0-9;]*(?:38|48)[;:][0-9;:]*m|\x1b\[[0-9;]*(?:3|4|9|10)[0-7]m")
        with Edit(["--eat", "--color", "always", path], cols=60, rows=10) as ed:
            expect(colour.search(ed.buf), "setup: --color always painted no colour")
        for argv, env in ((["--color", "never"], None), ([], {"NO_COLOR": "1"})):
            with Edit(["--eat"] + argv + ["main.rs"], cols=60, rows=10, env=env, cwd=d) as ed:
                screen = ed.screen()
                expect(b"main.rs @" in screen and b"fn main()" in screen,
                       f"{argv or env}: the viewer did not come up: {screen[-200:]!r}")
                found = colour.search(ed.buf)
                expect(found is None, f"{argv or env} painted colour: {found and found.group(0)!r}")


@test
def a_colourless_tree_uses_ascii_branches():
    with tempfile.TemporaryDirectory() as d:
        os.mkdir(os.path.join(d, "sub"))
        for name in ("sub/a.txt", "b.txt"):
            with open(os.path.join(d, name), "w") as f:
                f.write("x\n")
        # the live view is where the viewer lists a tree itself
        with Edit(["--eat", "--color", "never", "-w", "1s", "-T", "--", d], cols=60, rows=10) as ed:
            screen = ed.screen()
            expect(b"`-- " in screen and "\u2500".encode() not in screen,
                   f"the tree did not use ascii branches: {screen[-300:]!r}")
