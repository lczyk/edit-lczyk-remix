"""What keybindings.yaml says about the six textarea chords is what happens.

Regression: cut/copy/paste/undo/redo/select_all were hardcoded to the
platform's primary modifier inside the textarea widget, and no code path
consulted the config for them. Rebinding one relabelled the menubar and
changed nothing else.
"""

from framework import END, UNDO, Edit, bindings, csi_u, expect, fixture, test

# Chords nothing binds by default, so a pass cannot come from the built-ins.
CTRL_U = csi_u(ord("u"), ctrl=True)
CTRL_J = csi_u(ord("j"), ctrl=True)


@test
def a_rebound_undo_and_redo_are_honoured():
    with bindings(undo="Ctrl+U", redo="Ctrl+J"):
        with Edit([fixture("hello.txt")]) as ed:
            ed.send(END)
            ed.send(b"ZZZ")
            expect(b"helloZZZ" in ed.screen(), "insert not visible before undo")

            ed.send(CTRL_U)
            after_undo = ed.screen()
            expect(b"hello world" in after_undo, f"line missing after undo: {after_undo[:120]!r}")
            expect(b"helloZZZ" not in after_undo, "Ctrl+U did not undo")

            ed.send(CTRL_J)
            expect(b"helloZZZ" in ed.screen(), "Ctrl+J did not redo")


@test
def the_platform_default_stops_working_once_rebound():
    # The other half of the contract: the built-in chord must give way, or
    # "rebinding" would just be "adding".
    with bindings(undo="Ctrl+U"):
        with Edit([fixture("hello.txt")]) as ed:
            ed.send(END)
            ed.send(b"ZZZ")
            ed.send(UNDO)
            expect(b"helloZZZ" in ed.screen(), "the old chord still undid the edit")


@test
def an_empty_binding_leaves_the_action_unbound():
    with bindings(undo=""):
        with Edit([fixture("hello.txt")]) as ed:
            ed.send(END)
            ed.send(b"ZZZ")
            ed.send(UNDO)
            ed.send(CTRL_U)
            expect(b"helloZZZ" in ed.screen(), "an unbound undo still undid the edit")
