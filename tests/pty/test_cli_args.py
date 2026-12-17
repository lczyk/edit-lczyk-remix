"""The command line before the TUI starts.

A usage error goes to stderr with a failing exit code, so a script can
tell it from a clean exit. A path that exists is opened as it stands,
even when its name looks like a `FILE:LINE` goto.
"""

import os
import subprocess
import tempfile

from framework import EDIT_BIN, Edit, expect, test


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
        with Edit(["--quirks=-safe-filenames", "notes:2"], cols=60, rows=10, cwd=tmp) as ed:
            expect(b"literal colon file" in ed.screen(), "the file named notes:2 was not opened")
