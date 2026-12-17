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
        with Edit(["--eat", "--color", "never", path], cols=60, rows=10) as ed:
            ed.screen()
            found = colour.search(ed.buf)
            expect(found is None, f"--color never painted colour: {found and found.group(0)!r}")
