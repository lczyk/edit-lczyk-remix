"""A directory argument.

edit refuses one with a cat-style `edit: PATH: Is a directory` and a
failing exit code, before it reaches the TUI. eat lists it instead, in
the place the file's contents would go.
"""

import os
import subprocess
import tempfile

from framework import EDIT_BIN, Edit, expect, test


def _run_cli(argv, cwd=None, timeout=5.0):
    proc = subprocess.run(
        [EDIT_BIN] + argv,
        capture_output=True,
        cwd=cwd,
        timeout=timeout,
    )
    return proc.returncode, proc.stdout + proc.stderr


@test
def edit_refuses_a_directory():
    with tempfile.TemporaryDirectory() as tmp:
        rc, out = _run_cli([tmp])
        expect(rc != 0, f"expected a failing exit code, got {rc}")
        expect(f"edit: {tmp}: Is a directory".encode() in out,
               f"expected a cat-style message, got: {out!r}")


@test
def edit_refuses_the_current_directory():
    with tempfile.TemporaryDirectory() as tmp:
        rc, out = _run_cli(["."], cwd=tmp)
        expect(rc != 0, f"expected a failing exit code, got {rc}")
        expect(b"edit: .: Is a directory" in out,
               f"expected a cat-style message, got: {out!r}")


@test
def edit_refuses_a_directory_whose_name_looks_like_a_goto():
    # `x:5` would otherwise parse as `x` at line 5.
    with tempfile.TemporaryDirectory() as tmp:
        os.mkdir(os.path.join(tmp, "dir:5"))
        rc, out = _run_cli(["dir:5"], cwd=tmp)
        expect(rc != 0, f"expected a failing exit code, got {rc}")
        expect(b"edit: dir:5: Is a directory" in out,
               f"expected a cat-style message, got: {out!r}")


def _eat_fixture(tmp):
    os.mkdir(os.path.join(tmp, "sub"))
    with open(os.path.join(tmp, "main.rs"), "w") as f:
        f.write("x" * 1234)
    with open(os.path.join(tmp, ".dotfile"), "w") as f:
        f.write("abc")


@test
def eat_lists_a_directory():
    with tempfile.TemporaryDirectory() as tmp:
        _eat_fixture(tmp)
        rc, out = _run_cli(["--eat", "--color", "never", tmp])
        expect(rc == 0, f"expected success, got {rc}: {out!r}")
        # The temp dir sits outside any repo, so there is no git column.
        expect(out == b"   - sub/\n   3 .dotfile\n1.2k main.rs\n",
               f"unexpected listing: {out!r}")


@test
def eat_plain_lists_names_only():
    with tempfile.TemporaryDirectory() as tmp:
        _eat_fixture(tmp)
        rc, out = _run_cli(["--eat", "-p", tmp])
        expect(rc == 0, f"expected success, got {rc}: {out!r}")
        expect(out == b"sub/\n.dotfile\nmain.rs\n", f"unexpected listing: {out!r}")


@test
def eat_tree_lists_each_directory_under_its_row():
    with tempfile.TemporaryDirectory() as tmp:
        _eat_fixture(tmp)
        os.makedirs(os.path.join(tmp, "sub", "deep"))
        with open(os.path.join(tmp, "sub", "deep", "x.rs"), "w") as f:
            f.write("")
        # outside a repo nothing is pruned; -p keeps the branches, since
        # they are the tree, and off a tty they are ascii like the gutter.
        rc, out = _run_cli(["--eat", "-p", "-T", tmp])
        expect(rc == 0, f"expected success, got {rc}: {out!r}")
        expect(out == b"|-- sub/deep/\n|   `-- x.rs\n|-- .dotfile\n`-- main.rs\n",
               f"unexpected tree: {out!r}")
        rc, out = _run_cli(["--eat", "-p", "-T", "1", tmp])
        expect(out == b"sub/deep/\n.dotfile\nmain.rs\n", f"one level is the flat listing: {out!r}")
        rc, out = _run_cli(["--eat", "--color", "never", "-T2", tmp])
        expect(out == b"   - |-- sub/deep/\n   0 |   `-- x.rs\n   3 |-- .dotfile\n1.2k `-- main.rs\n",
               f"unexpected tree: {out!r}")
        rc, out = _run_cli(["--eat", "--color", "always", "-p", "--tree=1", tmp])
        expect(out == b"sub/deep/\n.dotfile\nmain.rs\n", f"a one-level tree has no branches: {out!r}")
        rc, out = _run_cli(["--eat", "--color", "always", "-p", "-T", tmp])
        expect(out.startswith("\u251c\u2500\u2500 sub/deep/\n\u2502   \u2514".encode()),
               f"colour draws box branches: {out!r}")


@test
def eat_lists_a_directory_among_files():
    with tempfile.TemporaryDirectory() as tmp:
        _eat_fixture(tmp)
        hello = os.path.join(tmp, "hello.txt")
        with open(hello, "w") as f:
            f.write("hello\n")
        rc, out = _run_cli(["--eat", "-p", hello, os.path.join(tmp, "sub"), hello])
        expect(rc == 0, f"expected success, got {rc}: {out!r}")
        # An empty directory lists as nothing, between the two files.
        expect(out == b"hello\nhello\n", f"unexpected output: {out!r}")
        rc, out = _run_cli(["--eat", "-p", hello, tmp])
        expect(out.startswith(b"hello\nsub/\n"), f"unexpected output: {out!r}")


@test
def eat_on_a_tty_pages_the_listing_rather_than_opening_the_viewer():
    with tempfile.TemporaryDirectory() as tmp:
        _eat_fixture(tmp)
        # A pager that leaves its mark: each row comes out backwards.
        with Edit(["--eat", tmp], env={"EAT_PAGER": "rev"}) as ed:
            expect(b"sr.niam" in ed.plain, f"expected the paged listing, got: {ed.plain!r}")
            expect(b"Is a directory" not in ed.plain,
                   f"the viewer tried to read the directory: {ed.plain!r}")
            expect(b"r reload" not in ed.plain, "a static directory took the viewer")


@test
def eat_plain_still_pages_when_told_to():
    with tempfile.TemporaryDirectory() as tmp:
        _eat_fixture(tmp)
        with Edit(["--eat", "-p", "--paging=always", tmp], env={"EAT_PAGER": "rev"}) as ed:
            expect(b"sr.niam" in ed.plain, f"expected the paged listing, got: {ed.plain!r}")


@test
def eat_without_arguments_on_a_tty_lists_the_working_directory():
    with tempfile.TemporaryDirectory() as tmp:
        _eat_fixture(tmp)
        with Edit(["--eat"], env={"PAGER": "cat"}, cwd=tmp) as ed:
            expect(b"main.rs" in ed.plain, f"expected the listing, got: {ed.plain!r}")
            expect(b"usage:" not in ed.plain, f"printed the short help: {ed.plain!r}")


@test
def eat_plain_on_a_tty_does_not_page():
    with tempfile.TemporaryDirectory() as tmp:
        _eat_fixture(tmp)
        # A pager that prints nothing, so the names only show without it.
        with Edit(["--eat", "-p", tmp], env={"EAT_PAGER": "false"}) as ed:
            expect(b"main.rs" in ed.plain, f"the listing went to the pager: {ed.plain!r}")
