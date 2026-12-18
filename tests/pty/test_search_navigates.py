"""Typing into Find + Enter keeps hits visible across successive matches."""

from framework import ENTER, FIND, Edit, expect, fixture, test


@test
def needle_reflected_and_enter_navigates():
    with Edit([fixture("hello.txt")]) as ed:
        ed.send(FIND)
        ed.send(b"foo")
        expect(b"Find: foo" in ed.plain, "needle 'foo' not reflected in Find panel")

        # typing selected the hit on line 2. Enter steps to line 3, then wraps.
        for want in (b"3:10", b"2:21"):
            mark = ed.mark()
            ed.send(ENTER)
            expect(want in ed.plain_since(mark), f"Enter did not move to {want!r}")
