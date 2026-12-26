# eat

`eat` is `edit`'s second persona: a `bat`-flavoured syntax-highlighting `cat`.
It is the same binary, busybox-style. Two ways in:

- `eat FILE` -- via the `eat -> edit` symlink that `make install` creates.
- `edit --eat FILE` -- the flag form, for when the symlink isn't around.

There is no separate `eat` build target. Highlighting comes from the same `lsh`
definitions the editor uses, so a language that highlights in one highlights in
the other.

## Output paths

`eat` picks one of three renderers, and the choice is mostly about whether
stdout is a terminal:

| stdout | invocation | renderer |
|---|---|---|
| not a tty | anything | ansi stream -- highlight, write through. Pipes, redirects and the pager all land here. |
| tty | single file (not a directory), no `--plain`, no `--line-range` | alt-screen viewer |
| tty | `-x -- CMD`, no `--plain`, no `--line-range` | the same viewer over the command's output |
| tty | `-w DIR`, no `--plain`, no `--line-range` | the same viewer over the directory's listing |

`-w` makes the viewer live (see [Live mode](#live-mode)); apart from a
directory, which only takes the viewer live, it never changes which renderer
is picked, and errors where the viewer would not be.

`--plain` (`-p`) drops highlighting, decorations and automatic paging -- it
makes `eat` behave like plain `cat`. `--paging=always` still pages.

With no arguments and a tty on stdin, `eat` lists the working directory, like
`ls` -- the same as `eat .`. With piped stdin and no arguments, it reads stdin.
Use `-` to name stdin explicitly.

## Options

```
-l, --language <LANG>   override syntax detection
-p, --plain             no highlighting, decorations, or automatic paging
-n, --number            show line numbers
    --line-range <R>    N | N: | :M | N:M
    --color <WHEN>      auto (default) | always | never
    --paging <WHEN>     auto (default) | always | never
    --wrap <WHEN>       auto (default) | always | never -- never chops instead
-x, --exec              the positionals are a command; show its stdout
-w, --watch [<DUR>]     live view: load the source again whenever it changes
-T, --tree [<DEPTH>]    list a directory as a tree, DEPTH levels deep (all by default)
-L, --list-languages [<FORMAT>]
                        print known languages (pretty (default) | plain | json)
    --version
```

Short options combine, each with its value: `-wT`, `-pn`, `-w2sT`, `-T2w`. An
option whose value may be left out takes as much of what is right behind it as
parses, and only the last one looks at the next token, so `-Tw 2s` is a two-second
watch and `-wT 2` a two-level tree. After an `=` the value is the whole rest of
the token, so `-w=2s` takes nothing behind it. An option given twice takes its
last value.

Language detection order: `-l` override, then path/filename globs (a glob
several definitions share is settled by their content detectors), then a
shebang sniff of the first line, then a content sniff, then Plain Text. The
editor uses the same chain.

### Merge conflicts

Conflict-marker lines (`<<<<<<<`, `|||||||`, `=======`, `>>>>>>>`) are
recognised in every file, Plain Text included, and drawn in magenta; each
side of the conflict is highlighted as if it were the only one. With `-n`,
every line of the block carries a magenta separator (`!` without colour)
in place of the diff mark. The editor does the same in its margin.

### Colour

Precedence, highest first:

1. `--color always` / `--color never`.
2. `FORCE_COLOR` -- any non-empty value other than `0` forces colour on.
3. `NO_COLOR` -- any non-empty value forces colour off, per <https://no-color.org>.
4. Whether stdout is a tty, or a pager is running.

The editor itself only consults `NO_COLOR`, not `FORCE_COLOR`.

### Paging

The viewer scrolls by itself, so only the stream is paged. `--paging=auto`
pages when stdout is a tty, a pager can be found and `--plain` is not given.
The pager is resolved as `EAT_PAGER`, then `PAGER`, then a `$PATH` walk for
`less`. When the pager is `less`, `eat` passes `-R` (raw ansi through) and `-F`
(quit if the content fits one screen), plus a chop flag when `--wrap=never`.

### Exec mode

`-x` turns the positionals into a command and shows its stdout in place of a
file. Put `--` before the command, or its own flags are read as `eat`'s:

```sh
eat -x -- git diff main..HEAD
eat -x -l diff -- git diff main..HEAD --stat
eat -x -- sh -c 'journalctl -u foo | tail -200'
```

The command is run as given, not through a shell, with stdin closed and
stderr captured. On a tty the viewer shows the output and `r` runs the
command again. Off a tty the output streams through like a file and the
command's exit code is `eat`'s, with its stderr forwarded. There is no path
to detect a language from, so without `-l` the output is sniffed (shebang,
then content), and most command output lands on Plain Text.

In the viewer the command runs in the background: the screen paints at once
with a `*` status in the header until it has landed, keys work while it runs, and
the output lands when it returns. One run at a time -- `r` while one is
running does nothing. Quitting kills the command and its children. A command
that prints forever never lands; `eat` promises "run to completion", not a
stream.

A rerun that fails without producing anything keeps what is on screen and
puts the reason in the header: the exit code and the last stderr line, as in
`[exit 128: fatal: bad revision 'nope']`. A command that exits nonzero *with*
output (`diff`, `grep`) is shown, and the header still notes the exit code.

### Live mode

`-w` makes the viewer load the source again whenever it changes, as if `r`
had been pressed: a file is stat'ed every interval and reloaded on a change,
a command (`-w -x -- CMD`) is run every interval and reloaded when its output
differs, and a directory is listed every interval and reloaded when the
listing differs -- a file edited inside it leaves the directory's own stat
alone, and the git column needs `git`, so there is nothing cheaper to ask.
The viewport stays where the reader left it, pulled back only as far as keeps
the last row on the bottom edge. In a listing it is the selected row that stays
where it is on screen.

```sh
eat -w FILE                        # every second
eat -w 500ms -x -- git diff        # every half second
eat -w 2s .                        # the listing, git column included
```

The optional value accepts `500ms`, `30s`, `1m`, `1.5s`, or a bare number
meaning seconds. Bare `-w` polls every second, or every
`EAT_WATCH_INTERVAL_MS` milliseconds when that is a positive whole number. Intervals below 50 ms
are clamped, and a command or a directory is polled no faster than every
250 ms, since each poll is a spawn (`git status`, for a directory inside a
repository). The header has `live 500ms [x]` while it is on, and `[ ]` while it
is not. A command slower
than the interval runs again one interval after it returns; polls that find
it still running do nothing.

`R` turns it on in a view opened without `-w`, polling at once and then at the
bare `-w` interval, and off again. `eat FILE` and then `R` is the same view as
`eat -w FILE`.

Live mode needs the viewer, so `-w` errors with exit code 2 rather than
half-working: stdout not a tty, `--plain`, `--line-range`, stdin (`-`, or no
path with stdin piped in), more than one path. No path with nothing piped in
watches the working directory.

Without `-w` the viewer still polls a file every two seconds, but only to
raise an `M` (modified on disk) status in the header; the buffer moves on `r`
alone. A command is not polled at all without `-w`: there is nothing cheap to
ask it.

The status is one letter between the clock and the keys, so it never shifts the
line: `*` a load is running, `E` the last load failed (its note leads the
header), `M` modified on disk, a space nothing to say:

```
src/main.rs @ 12:34:56 M  q quit  R live 1s [ ]  e edit  r reload  w wrap [x]
```

The reload states -- when the buffer moves, what the marker says, where the
viewport lands -- are modelled in
[`doc/spec/eat-viewer.fizz`](https://github.com/lczyk/edit-lczyk-remix/blob/lczyk-remix/doc/spec/eat-viewer.fizz),
and the argument rules above (what `--` ends, what `-w` takes, what `-x`
turns the positionals into, which argv gets the viewer) in
[`doc/spec/eat-cli.fizz`](https://github.com/lczyk/edit-lczyk-remix/blob/lczyk-remix/doc/spec/eat-cli.fizz).
Both are [FizzBee](https://fizzbee.io) specs with the requirements in their
header; `make spec-check` runs the model checker through its docker image.

## Viewer keys

vi aliases mirror `less`.

| keys | action |
|---|---|
| `q`, `Ctrl+Q`, `Ctrl+W` | quit |
| `Escape` | back to the listing the view was opened from, or quit |
| `Backspace` | the same, without the quitting |
| `Enter` | open the selected row of a listing; in a [preview](#preview), have it take the window |
| `j` / `k`, `Down` / `Up` | scroll a line |
| `PageDown` / `PageUp` | scroll a page |
| `h` / `l`, `Left` / `Right` | scroll horizontally; in a listing, close or open the selected row |
| `g`, `Home` | jump to top |
| `G`, `End` | jump to bottom |
| `w` | toggle word wrap |
| `r` | load the source again: re-read the file, re-run the command, or list the directory again |
| `R` | turn the live view on or off, see [Live mode](#live-mode) |
| `e` | open the file in the editor, at the line on the top row; in a listing, the selected file |
| `Cmd+C` / `Ctrl+C` | copy the selection |
| `Cmd+A` / `Ctrl+A` | select all |

In a listing the keys that scroll move the selected row instead, see [Browsing](#browsing).

The primary modifier is `Cmd` on macOS and `Ctrl` elsewhere, same as the
editor -- see [Terminal Keyboard](./terminal-keyboard.md) if a chord doesn't
reach the program.

`e` hands over to the editor in the same process, and quitting the editor exits.
There is no way back to the viewer. The editor reads the file from disk again,
so a `-w` view hands over what is there now, not the last snapshot. Only
`EDIT_QUIRKS` applies to it, since eat's command line is not the editor's.

## Directories

A directory argument is listed where a file's contents would go -- via the
ansi stream, so on a tty a lone `eat DIR` goes to the pager rather than the
viewer, unless it is live (`-w DIR`, see [Live mode](#live-mode)), where the
viewer shows the same rows in the same colours. `-T` makes it a tree (see
[Trees](#trees)):

```
   - -M src/
   - -I target/
   3 -- .gitignore
1.2k -M Cargo.toml
 340 -N new.rs
   - -- link -> elsewhere
```

- Directories first, then files, each sorted case-insensitively. Dotfiles
  are listed; `.` and `..` are not. A symlink to a directory groups with the
  directories and shows its target.
- A directory whose only entry is another directory is shown with it,
  `foo/bar/baz/`, down to the first directory that holds something else --
  several entries, a file, a symlink, a `.git`, or nothing. Symlinks are never
  expanded. The git column covers everything under the whole path.
- Size in decimal units, like `eza`, at most four characters wide.
  Directories and symlinks show `-`.
- The git column is `eza --git`'s: staged then unstaged, `N` new, `M`
  modified, `D` deleted, `R` renamed, `T` type change, `U` conflicted, `I`
  ignored, `-` unchanged. Every unmerged pair (`AA`, `DD`, `UU`, ...) shows
  as `UU`. A directory shows the most notable status inside it
  (ignored files inside it don't count). Outside a repo, or with no `git` on
  `$PATH`, the column is left out.
- File names are coloured by the language their name matches -- globs only,
  nothing is opened -- hashed onto the six ansi-16 hues, so a language keeps
  its colour. Names that match no language stay uncoloured.
- Control characters in names are escaped as rust escapes (`\u{1b}`), like
  `eza`, so a filename cannot send escape sequences to the terminal.

`--plain` lists names only, with a trailing `/` on directories. `-n` and
`--line-range` apply to the rows as they would to lines.

### Trees

`-T` lists each directory's entries under its row, `eza -T` style, with the
same columns and the branches drawn in the name column (shown here as a pipe
sees them; a terminal gets box drawing). The top level has no branches, as
there is no row above it for them to hang off:

```
   - -M src/
   - -- |-- bin/
1.2k -- |   `-- tool.rs
1.2k -M |-- main.rs
 340 -N `-- new.rs
   - -I target/
1.2k -- Cargo.toml
```

- Bare `-T` goes all the way down; `-T 2` (or `-T2`, `--tree=2`) stops after
  two levels, and `-T 1` is the flat listing.
- `.git` and directories git ignores are shown but not entered, so
  `target/` and `node_modules/` stay one row. Outside a repository, or listing
  an ignored directory itself, only `.git` is. Symlinks in the tree are never
  followed.
- A collapsed chain (`foo/bar/baz/`) is one row, ignored or not, and its
  entries follow it unless it is ignored.
- The git column still sums up: a directory shows the most notable status
  anywhere below it, down to the leaves, whether or not they are listed.
- `--plain` keeps the branches, since without them a tree is a list of
  names with no shape. Like the gutter, they are box drawing with colour
  and `|--`, `` `-- ``, `|` without (`--color never`, a pipe).

`-wT DIR` watches the tree like a flat listing: the whole tree is listed
again every interval and reloaded when it differs.

### Browsing

A listing in the viewer (`-w`, with or without `-T`) has one row selected,
unless it is empty. It is shaded, or marked with a `<` on its right edge
without colour. `Up`, `Down`, the paging keys, `Home` and `End` move it, and
the listing scrolls to keep it on screen. The mouse wheel scrolls without
moving it, and scrolls sideways when wrap is off.

- `Right` opens the selected directory in place, its entries listed under it as
  in a [tree](#trees). Directories in it are closed, unless they were left open or
  `-T` has them open. On one that is open it steps to the first entry.
  On a file it opens a [preview](#preview).
- `Left` closes the selected directory. On any other row, or if there is nothing
  in it, it steps to the directory the row is listed under.
- `-T` is only what is open to begin with: nothing without it, everything with
  it, two levels with `-T 2`.
- `Right` also opens `.git` and ignored directories, which `-T` leaves closed. A
  symlink to a directory only opens with `Enter`.
- What was opened or closed stays so across reloads, and while something else is
  open over the listing. The git column of a directory just opened is as old as
  the last load, until the next one.
- `Enter` opens the row as a view of its own over the listing: a file, or
  another listing for a directory. It starts out wrapped and live as the
  listing is, so from `eat -wT` a file is watched from the start. `R` and `w`
  then apply to that view alone.
- `Escape` or `Backspace` goes back to the listing, on the same row and at the
  same scroll. It is not polled while something is open over it, and catches up
  on the way back if it is live.
- `e` opens the selected file in the editor.
- The selection belongs to the entry, not the row number: files coming and
  going above it move it along. If the entry goes away, the row that took its
  place is selected.
- A pipe, a socket or a device is not opened, since reading one may never end.
  The header says why, as it does for a file that cannot be read.

### Preview

`Right` on a file opens it in a pane on the right half of the window, next to
the listing. The keys then go to the pane, and the header is about the file.

- `Left` closes the pane and goes back to the listing, as do `Escape` and
  `Backspace`. With wrap off it scrolls back to the first column before that.
- `Enter` has the file take the whole window, as if it had been opened with
  `Enter` to begin with.
- The listing is polled along with the pane if it is live. The pane starts out
  wrapped and live as the listing is.
- The mouse wheel scrolls the side it is over. Text can be selected on either;
  if both have a selection, the pane's is copied.
- In a window of under 80 columns the file opens over the listing instead, and
  `Left` still goes back.

## Multi-file output

With a tty and two or more files, each is preceded by a `--- <path> ---`
header, bold when colour is on. One file, or a non-tty stdout, gets a plain
concatenation with no headers. `--plain` never emits headers.

## Environment

- `EAT_PAGER` -- pager override, beats `PAGER`.
- `EAT_WATCH_INTERVAL_MS` -- poll interval for bare `-w`, in milliseconds.
- `FORCE_COLOR` / `NO_COLOR` -- see [Colour](#colour).
