"""Typing characters inserts them into the buffer."""

from framework import END, Edit, expect, fixture, test


@test
def type_at_end_of_line():
    with Edit([fixture("hello.txt")]) as ed:
        ed.send(END)
        ed.send(b" XYZ")
        expect(
            b"hello world hello again hello XYZ" in ed.plain,
            f"typed text not in frame; got: {ed.plain[-300:]!r}",
        )


@test
def a_resize_inside_a_key_sequence_still_reads_the_key():
    import os
    import tempfile

    from framework import _set_winsize, pause

    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "two.txt")
        with open(path, "w") as f:
            f.write("first\nsecond\n")
        with Edit([path], cols=60, rows=10) as ed:
            expect(b"second" in ed.screen(), "setup: the file is not on screen")
            # A down arrow whose bytes straddle a resize, then a marker.
            ed.send(b"\x1b", settle=0, drain=False)
            _set_winsize(ed.fd, 65, 10)
            ed.cols = 65
            pause(0.03)
            ed.send(b"[B")
            ed.send(b"Z")
            shown = ed.screen()
            expect(b"[8;" not in shown and b"[B" not in shown, f"the sequence was typed: {shown[-400:]!r}")
            expect(b"Zsecond" in shown, f"the arrow was lost: {shown[-400:]!r}")
