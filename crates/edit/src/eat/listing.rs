//! `eat DIR`: an eza-flavoured long listing in place of file contents.
//!
//! One row per entry -- size, git status, name -- with directories first
//! and dotfiles included. File names are coloured by the language their
//! name resolves to (globs only; no entry is opened to sniff it), hashed
//! onto the six ansi-16 hues so a language keeps its colour across runs.
//! Control characters in names are escaped, so a hostile filename cannot
//! drive the terminal. A directory whose only entry is another directory
//! is shown with it, `foo/bar/`, down to the first that isn't.
//!
//! With a depth ([`Opts::depth`]) the listing is a tree: each directory's
//! entries follow it, hung off branch glyphs in the name column,
//! `.git` and git-ignored directories shown but not entered. The depth is
//! only where it starts: [`Folds`] are the directories the reader has
//! opened or closed since.
//!
//! A row is text plus the spans to colour it ([`Row`]); the sink decides
//! whether that becomes sgr ([`Row::ansi`]) or framebuffer attributes.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use lsh::runtime::Ansi16;
use lsh_defs::detect::process_file_associations;
use lsh_defs::{FILE_ASSOCIATIONS, PLAIN};

use crate::buffer::{PinnedSpan, indexed_color};
use crate::framebuffer::Attributes;
use crate::hash::hash_str;

/// One listing row: the text, the spans that colour parts of it, in order
/// and non-overlapping, and the entry it stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) node: Node,
    pub(crate) text: String,
    pub(crate) spans: Vec<Span>,
}

/// The entry a row stands for, and its place in the tree.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Node {
    /// Where the entry is; for a collapsed chain, its last directory. The
    /// text can't be read back into it: names are escaped there.
    pub(crate) path: PathBuf,
    /// How many rows it is nested under.
    pub(crate) depth: usize,
    /// For a directory that can be entered, whether it was.
    pub(crate) open: Option<bool>,
    /// How many directories above `path` are on the same row.
    pub(crate) chain: usize,
}

impl Node {
    /// Every directory on the row, the last one first.
    pub(crate) fn dirs(&self) -> impl Iterator<Item = &Path> {
        self.path.ancestors().take(self.chain + 1)
    }
}

/// Directories opened (`true`) or closed by hand, whatever the depth says.
pub(crate) type Folds = HashMap<PathBuf, bool>;

/// Whether the row of `dirs`, the last one of its chain first, was opened or
/// closed. One closed as a row of its own stays so when it joins a chain.
pub(crate) fn folded<'a>(folds: &Folds, dirs: impl Iterator<Item = &'a Path>) -> Option<bool> {
    let mut dirs = dirs.map(|dir| folds.get(dir).copied());
    let last = dirs.next()?;
    if dirs.any(|open| open == Some(false)) { Some(false) } else { last }
}

/// What `git status` had to say about the listed directory.
pub(crate) type GitStatus = Vec<([u8; 2], String)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) range: Range<usize>,
    pub(crate) style: Style,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Style {
    pub(crate) color: Option<Ansi16>,
    pub(crate) bold: bool,
    pub(crate) dim: bool,
}

const DIM: Style = Style { color: None, bold: false, dim: true };
const DIR: Style = Style { color: Some(Ansi16::Blue), bold: true, dim: false };
const SYMLINK: Style = Style { color: Some(Ansi16::Cyan), bold: false, dim: false };

/// How to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Opts {
    /// Names only: no size, no git column.
    pub(crate) plain: bool,
    /// `Some(n)`: a tree `n` levels deep (`usize::MAX` for all of them);
    /// `None`: the flat listing of the directory itself. [`Folds`] go
    /// over either.
    pub(crate) depth: Option<usize>,
    /// Ascii branch glyphs, as the gutter does without colour.
    pub(crate) ascii: bool,
}

impl Style {
    fn color(color: Ansi16) -> Style {
        Style { color: Some(color), bold: false, dim: false }
    }

    /// The sgr sequence that starts this style, `\x1b[1;34m` for a bold
    /// blue, or empty when there is nothing to set.
    pub(crate) fn sgr(&self) -> String {
        let mut params: Vec<String> = Vec::new();
        if self.bold {
            params.push("1".to_string());
        }
        if self.dim {
            params.push("2".to_string());
        }
        if let Some(c) = self.color {
            let n = c as u8;
            params.push(if n < 8 { 30 + n } else { 90 + n - 8 }.to_string());
        }
        if params.is_empty() { String::new() } else { format!("\x1b[{}m", params.join(";")) }
    }
}

impl Row {
    fn plain(node: Node, text: String) -> Row {
        Row { node, text, spans: Vec::new() }
    }

    fn push(&mut self, text: &str, style: Option<Style>) {
        let start = self.text.len();
        self.text.push_str(text);
        if let Some(style) = style
            && style != Style::default()
            && !text.is_empty()
        {
            self.spans.push(Span { range: start..self.text.len(), style });
        }
    }

    /// The row's spans for a `TextBuffer` to paint. Dim has no framebuffer
    /// attribute, so a dim span paints plain.
    pub(crate) fn pinned(&self) -> Vec<PinnedSpan> {
        self.spans
            .iter()
            .map(|s| PinnedSpan {
                range: s.range.clone(),
                color: s.style.color.map(indexed_color),
                attr: if s.style.bold { Attributes::Bold } else { Attributes::None },
            })
            .collect()
    }

    /// The row as ansi text: each span wrapped in its sgr and a reset.
    pub(crate) fn ansi(&self, use_color: bool) -> String {
        if !use_color || self.spans.is_empty() {
            return self.text.clone();
        }
        let mut out = String::with_capacity(self.text.len() + self.spans.len() * 12);
        let mut at = 0;
        for span in &self.spans {
            out.push_str(&self.text[at..span.range.start]);
            out.push_str(&span.style.sgr());
            out.push_str(&self.text[span.range.clone()]);
            out.push_str("\x1b[m");
            at = span.range.end;
        }
        out.push_str(&self.text[at..]);
        out
    }
}

struct Entry {
    path: PathBuf,
    name: String,
    is_dir: bool,
    /// `Some` for a symlink, holding where it points.
    link_target: Option<String>,
    size: u64,
    /// The sole-subdirectory chain below a real directory, shown with it.
    chain: Vec<String>,
    /// The path of the directory this entry sits in, below the listed
    /// one, `/`-joined and empty at the top; set by the walk.
    parent: String,
    /// Tree position: for this entry and each ancestor below the top level,
    /// whether it is the last of its siblings (which draws the branch).
    last: Vec<bool>,
    /// [`Node::open`], set by the walk.
    open: Option<bool>,
}

impl Entry {
    fn node(&self) -> Node {
        Node {
            path: self.path.clone(),
            depth: self.last.len(),
            open: self.open,
            chain: self.chain.len(),
        }
    }

    /// A real directory, not a link to one: gets the trailing `/`.
    fn is_real_dir(&self) -> bool {
        self.is_dir && self.link_target.is_none()
    }

    /// The entry's own path below the listed dir, `/`-joined, unescaped:
    /// where a git status at or below it is charged to this row.
    fn anchor(&self) -> String {
        if self.parent.is_empty() {
            self.name.clone()
        } else {
            format!("{}/{}", self.parent, self.name)
        }
    }

    /// The entry's path with its chain, below the listed dir, unescaped:
    /// what a git-ignored directory at or above it covers.
    fn rel_path(&self) -> String {
        let mut path = self.anchor();
        for seg in &self.chain {
            path.push('/');
            path.push_str(seg);
        }
        path
    }

    /// The branch glyphs before the name: one column per level below the
    /// top, which has none, a bar where an ancestor has siblings still to
    /// come, a tee or a corner for the entry itself.
    fn branches(&self, ascii: bool) -> String {
        let mut out = String::new();
        for (i, &last) in self.last.iter().enumerate() {
            let tail = i + 1 == self.last.len();
            out.push_str(match (tail, last, ascii) {
                (false, false, false) => "\u{2502}   ",
                (false, false, true) => "|   ",
                (false, true, _) => "    ",
                (true, false, false) => "\u{251c}\u{2500}\u{2500} ",
                (true, false, true) => "|-- ",
                (true, true, false) => "\u{2514}\u{2500}\u{2500} ",
                (true, true, true) => "`-- ",
            });
        }
        out
    }

    fn shown_name(&self) -> String {
        let mut shown = escape_controls(&self.name).into_owned();
        for seg in &self.chain {
            shown.push('/');
            shown.push_str(&escape_controls(seg));
        }
        if self.is_real_dir() {
            shown.push('/');
        }
        shown
    }
}

/// The git status of the whole subtree, which fills the git column and
/// tells the walk which directories not to enter. A flat plain listing has
/// no use for either. `None` outside a repository, too.
pub(crate) fn status(dir: &Path, opts: Opts) -> Option<GitStatus> {
    let enters = opts.depth.is_some_and(|d| d > 1);
    if opts.plain && !enters { None } else { gutter::git::dir_status(dir).ok() }
}

/// Render the listing of `dir`, one row per entry.
pub(crate) fn render(
    dir: &Path,
    opts: Opts,
    folds: &Folds,
    git: Option<&GitStatus>,
) -> io::Result<Vec<Row>> {
    let ignored: Vec<&str> = git
        .into_iter()
        .flatten()
        .filter(|(xy, _)| xy == b"!!")
        .map(|(_, rel)| rel.trim_end_matches('/'))
        .collect();

    let mut entries = Vec::new();
    let mut walk = Walk { ignored: &ignored, folds, last: Vec::new(), out: &mut entries };
    walk.enter(dir, "", opts.depth.unwrap_or(1))?;

    if opts.plain {
        return Ok(entries
            .iter()
            .map(|e| Row::plain(e.node(), e.branches(opts.ascii) + &e.shown_name()))
            .collect());
    }

    let git = git.map(|status| {
        let paths: Vec<(String, String)> =
            entries.iter().map(|e| (e.anchor(), e.rel_path())).collect();
        git_columns(&paths, status)
    });

    let rows = entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let mut row = Row::plain(e.node(), String::new());
            if e.is_dir || e.link_target.is_some() {
                row.push("   -", Some(DIM));
            } else {
                row.push(&format!("{:>4}", human_size(e.size)), None);
            }
            row.push(" ", None);
            if let Some(cols) = &git {
                for &c in &cols[i] {
                    row.push(c.encode_utf8(&mut [0; 4]), Some(git_style(c)));
                }
                row.push(" ", None);
            }
            row.push(&e.branches(opts.ascii), Some(DIM));
            push_name(&mut row, dir, e);
            row
        })
        .collect();
    Ok(rows)
}

struct Walk<'a> {
    ignored: &'a [&'a str],
    folds: &'a Folds,
    /// The tree position being built, empty at the top level.
    last: Vec<bool>,
    out: &'a mut Vec<Entry>,
}

impl Walk<'_> {
    /// The entries of `dir` (at `parent` below the listed directory),
    /// sorted, each followed by its own entries while `levels` allows or
    /// where the folds say so.
    fn enter(&mut self, dir: &Path, parent: &str, levels: usize) -> io::Result<()> {
        let mut entries = read_entries(dir)?;
        sort_entries(&mut entries);
        let count = entries.len();
        for (i, mut e) in entries.into_iter().enumerate() {
            e.parent = parent.to_string();
            let nested = !parent.is_empty();
            if nested {
                self.last.push(i + 1 == count);
                e.last = self.last.clone();
            }
            let (sub, sub_parent) = (e.path.clone(), e.rel_path());
            let by_depth = levels > 1
                && e.is_real_dir()
                && e.name != ".git"
                && !self.ignored.iter().any(|ign| covers(ign, &sub_parent));
            if e.is_real_dir() {
                e.open = Some(folded(self.folds, e.node().dirs()).unwrap_or(by_depth));
            }
            let open = e.open == Some(true);
            self.out.push(e);
            if open {
                // Opened by hand where the depth would not have, it shows
                // one level. An unreadable subdirectory ends its branch,
                // not the listing.
                let _ = self.enter(&sub, &sub_parent, if by_depth { levels - 1 } else { 1 });
            }
            if nested {
                self.last.pop();
            }
        }
        Ok(())
    }
}

fn read_entries(dir: &Path) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for dirent in fs::read_dir(dir)? {
        match read_entry(dirent) {
            Ok(entry) => entries.push(entry),
            // Removed between the readdir and the stat; it is simply gone.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(entries)
}

fn read_entry(dirent: io::Result<fs::DirEntry>) -> io::Result<Entry> {
    let dirent = dirent?;
    let path = dirent.path();
    let meta = fs::symlink_metadata(&path)?;
    let link_target = meta
        .file_type()
        .is_symlink()
        .then(|| fs::read_link(&path).map(|t| t.to_string_lossy().into_owned()))
        .transpose()?;
    let is_dir = path.is_dir();
    let mut path = path;
    let chain = if meta.is_dir() { follow_sole_subdirs(&mut path) } else { Vec::new() };
    Ok(Entry {
        path,
        name: dirent.file_name().to_string_lossy().into_owned(),
        // Follows symlinks, so a link to a directory groups with them.
        is_dir,
        link_target,
        size: meta.len(),
        chain,
        parent: String::new(),
        last: Vec::new(),
        open: None,
    })
}

/// Move `path` down for as long as each directory holds nothing but one
/// real subdirectory, and return the names passed. Links are never
/// followed, so the walk can't loop; an unreadable level just ends it.
fn follow_sole_subdirs(path: &mut PathBuf) -> Vec<String> {
    let mut chain = Vec::new();
    // `.git` gets a row of its own, for the tree to show and not enter.
    while let Some(name) = sole_subdir(path).filter(|name| name != ".git") {
        path.push(&name);
        chain.push(name.to_string_lossy().into_owned());
    }
    chain
}

fn sole_subdir(dir: &Path) -> Option<OsString> {
    if dir.ends_with(".git") {
        return None;
    }
    let mut it = fs::read_dir(dir).ok()?;
    let only = it.next()?.ok()?;
    if it.next().is_some() || !only.file_type().ok()?.is_dir() {
        return None;
    }
    Some(only.file_name())
}

fn sort_entries(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
}

fn push_name(row: &mut Row, dir: &Path, e: &Entry) {
    let style = if e.link_target.is_some() {
        Some(SYMLINK)
    } else if e.is_dir {
        Some(DIR)
    } else {
        language_color(&dir.join(&e.name)).map(Style::color)
    };
    row.push(&e.shown_name(), style);
    if let Some(target) = &e.link_target {
        row.push(" -> ", None);
        row.push(&escape_controls(target), None);
    }
}

/// Control characters as rust escapes (`\u{1b}`, `\n`), like eza.
pub(crate) fn escape_controls(s: &str) -> Cow<'_, str> {
    if !s.chars().any(char::is_control) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c.is_control() {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// The hue for a file's language, or `None` when its name resolves to
/// none. Hashed off the language id, so a language keeps its colour.
fn language_color(path: &Path) -> Option<Ansi16> {
    const HUES: [Ansi16; 6] =
        [Ansi16::Red, Ansi16::Green, Ansi16::Yellow, Ansi16::Blue, Ansi16::Magenta, Ansi16::Cyan];
    match process_file_associations(FILE_ASSOCIATIONS, path) {
        Some(lang) if !std::ptr::eq(lang, PLAIN) => {
            Some(HUES[(hash_str(0, lang.id) % HUES.len() as u64) as usize])
        }
        _ => None,
    }
}

fn git_style(c: char) -> Style {
    match c {
        'N' => Style::color(Ansi16::Green),
        'M' => Style::color(Ansi16::Blue),
        'D' | 'U' => Style::color(Ansi16::Red),
        'R' | 'T' => Style::color(Ansi16::Yellow),
        _ => DIM,
    }
}

/// Decimal units, like eza: `340`, `1.2k`, `12k`, `3.4M`. Never wider
/// than four characters, so the column stays aligned.
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["k", "M", "G", "T", "P", "E"];
    if bytes < 1000 {
        return bytes.to_string();
    }
    let mut value = bytes as f64;
    for unit in UNITS {
        value /= 1000.0;
        // The cutoffs sit where rounding would carry into another digit:
        // 9.96 prints as `10`, and 999.5 moves up a unit rather than `1000`.
        if value < 9.95 {
            return format!("{value:.1}{unit}");
        }
        if value < 999.5 {
            return format!("{value:.0}{unit}");
        }
    }
    unreachable!("u64 tops out at 18E")
}

/// The two-column status shown for each row, eza-style: staged, then
/// unstaged, `-` for unchanged. Each row is its anchor (the entry's own
/// path) and its full path (with the collapsed chain). A directory shows
/// the most notable status among its contents, so a change is charged to
/// every row whose anchor is at or above it; an ignored path marks only
/// the rows at or below it, so ignored files deeper down don't count.
/// What git leaves out below an untracked directory is untracked as well.
fn git_columns(paths: &[(String, String)], status: &[([u8; 2], String)]) -> Vec<[char; 2]> {
    fn head(p: &str) -> &str {
        p.split_once('/').map_or(p, |(h, _)| h)
    }
    // Candidates by first segment: a status entry can only touch rows
    // that share its top-level name.
    let mut index: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, (anchor, _)) in paths.iter().enumerate() {
        index.entry(head(anchor)).or_default().push(i);
    }
    let mut cols = vec![['-', '-']; paths.len()];
    for (xy, rel) in status {
        let shown = display_status(*xy);
        if rel.is_empty() {
            if xy == b"??" {
                continue;
            }
            cols.iter_mut().for_each(|c| merge(c, shown));
            continue;
        }
        let Some(rows) = index.get(head(rel)) else { continue };
        let rel = rel.trim_end_matches('/');
        for &i in rows {
            let (anchor, full) = &paths[i];
            let hit = if xy == b"!!" { covers(rel, full) } else { covers(anchor, rel) };
            if hit {
                merge(&mut cols[i], shown);
            }
        }
    }
    // Last, as all git names below an untracked directory is what it
    // ignores there.
    let every: Vec<usize> = (0..paths.len()).collect();
    for (_, rel) in status.iter().filter(|(xy, _)| xy == b"??") {
        let rows = match rel.strip_suffix('/') {
            Some(dir) => index.get(head(dir)),
            None if rel.is_empty() => Some(&every),
            None => None,
        };
        for &i in rows.into_iter().flatten() {
            let below = rel.is_empty() || covers(rel.trim_end_matches('/'), &paths[i].1);
            // Staged as deleted, it can still be there untracked.
            if below && cols[i][1] == '-' {
                merge(&mut cols[i], display_status(*b"??"));
            }
        }
    }
    cols
}

/// Whether `path` is `ancestor` or lies below it.
fn covers(ancestor: &str, path: &str) -> bool {
    path.strip_prefix(ancestor).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn display_status(xy: [u8; 2]) -> [char; 2] {
    match &xy {
        b"??" => ['-', 'N'],
        b"!!" => ['-', 'I'],
        // The unmerged pairs; `AA` and `DD` carry no `U` of their own.
        b"DD" | b"AU" | b"UD" | b"UA" | b"DU" | b"AA" | b"UU" => ['U', 'U'],
        _ => xy.map(|c| match c {
            b' ' => '-',
            b'A' | b'C' => 'N',
            c => c as char,
        }),
    }
}

fn merge(into: &mut [char; 2], from: [char; 2]) {
    fn rank(c: char) -> u8 {
        match c {
            '-' => 0,
            'I' => 1,
            'R' => 2,
            'T' => 3,
            'N' => 4,
            'D' => 5,
            'M' => 6,
            _ => 7,
        }
    }
    for (a, b) in into.iter_mut().zip(from) {
        if rank(b) > rank(*a) {
            *a = b;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eat-listing-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn directories_come_first_and_dotfiles_are_listed() {
        let dir = scratch_dir("order");
        fs::write(dir.join("b.txt"), "").unwrap();
        fs::write(dir.join("A.txt"), "").unwrap();
        fs::write(dir.join(".hidden"), "").unwrap();
        fs::create_dir(dir.join("zdir")).unwrap();
        fs::create_dir(dir.join(".git-like")).unwrap();
        assert_eq!(texts(&dir, true), [".git-like/", "zdir/", ".hidden", "A.txt", "b.txt"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_symlink_shows_its_target_and_groups_by_what_it_points_at() {
        let dir = scratch_dir("links");
        fs::create_dir(dir.join("real")).unwrap();
        fs::write(dir.join("f.rs"), "fn main() {}\n").unwrap();
        std::os::unix::fs::symlink("real", dir.join("to-dir")).unwrap();
        std::os::unix::fs::symlink("f.rs", dir.join("to-file")).unwrap();
        let rows = texts(&dir, false);
        assert!(rows[0].ends_with("real/"), "{rows:?}");
        assert!(rows[1].ends_with("to-dir -> real"), "{rows:?}");
        assert!(rows[2].ends_with("f.rs"), "{rows:?}");
        assert!(rows[3].ends_with("to-file -> f.rs"), "{rows:?}");
        // A link's size is its own, not its target's, so neither shows one.
        assert!(rows[1].starts_with("   - "), "{rows:?}");
        assert!(rows[3].starts_with("   - "), "{rows:?}");
        assert_eq!(rows.len(), 4);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_row_carries_size_and_name_and_no_git_column_outside_a_repo() {
        let dir = scratch_dir("row");
        fs::write(dir.join("f.txt"), "x".repeat(1234)).unwrap();
        fs::create_dir(dir.join("d")).unwrap();
        // temp_dir is outside any repo, so there is no status column.
        assert_eq!(texts(&dir, false), ["   - d/", "1.2k f.txt"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_language_keeps_its_colour_and_plain_text_gets_none() {
        let a = language_color(Path::new("x/one.rs"));
        let b = language_color(Path::new("y/two.rs"));
        assert!(a.is_some());
        assert_eq!(a, b);
        assert_eq!(language_color(Path::new("README")), None);
    }

    #[test]
    fn a_style_is_one_sgr_and_a_row_wraps_each_span_in_it() {
        assert_eq!(DIR.sgr(), "\x1b[1;34m");
        assert_eq!(DIM.sgr(), "\x1b[2m");
        assert_eq!(Style::color(Ansi16::Red).sgr(), "\x1b[31m");
        assert_eq!(Style::color(Ansi16::BrightCyan).sgr(), "\x1b[96m");
        assert_eq!(Style::default().sgr(), "");
        let mut row = Row::plain(Node::default(), String::new());
        row.push("   -", Some(DIM));
        row.push(" ", None);
        row.push("src/", Some(DIR));
        assert_eq!(row.text, "   - src/");
        assert_eq!(row.ansi(true), "\x1b[2m   -\x1b[m \x1b[1;34msrc/\x1b[m");
        assert_eq!(row.ansi(false), "   - src/");
        // A default style is no span at all, and neither is empty text.
        row.push("x", Some(Style::default()));
        row.push("", Some(DIM));
        assert_eq!(row.spans.len(), 2);
        // Pinned, the dim placeholder paints plain and the dir keeps bold blue.
        let pinned = row.pinned();
        assert_eq!(pinned[0].color, None);
        assert_eq!(pinned[0].attr, Attributes::None);
        assert_eq!(pinned[1].range, 5..9);
        assert_eq!(pinned[1].color, Some(crate::framebuffer::IndexedColor::Blue));
        assert_eq!(pinned[1].attr, Attributes::Bold);
    }

    /// Listed from scratch, with nothing opened or closed by hand.
    fn render(dir: &Path, opts: Opts) -> io::Result<Vec<Row>> {
        super::render(dir, opts, &Folds::new(), status(dir, opts).as_ref())
    }

    fn texts(dir: &Path, plain: bool) -> Vec<String> {
        render(dir, Opts { plain, depth: None, ascii: false })
            .unwrap()
            .into_iter()
            .map(|r| r.text)
            .collect()
    }

    fn tree(dir: &Path, depth: usize) -> Vec<String> {
        render(dir, Opts { plain: true, depth: Some(depth), ascii: true })
            .unwrap()
            .into_iter()
            .map(|r| r.text)
            .collect()
    }

    #[test]
    fn sizes_are_decimal_and_short() {
        assert_eq!(human_size(0), "0");
        assert_eq!(human_size(999), "999");
        assert_eq!(human_size(1000), "1.0k");
        assert_eq!(human_size(1234), "1.2k");
        assert_eq!(human_size(12_345), "12k");
        assert_eq!(human_size(3_400_000), "3.4M");
        assert_eq!(human_size(9_949), "9.9k");
        assert_eq!(human_size(9_960), "10k");
        assert_eq!(human_size(999_499), "999k");
        assert_eq!(human_size(999_500), "1.0M");
        assert_eq!(human_size(999_999_999), "1.0G");
        assert_eq!(human_size(u64::MAX), "18E");
    }

    #[test]
    fn a_size_never_outgrows_its_column() {
        let mut n = 1u64;
        while n < u64::MAX / 3 {
            for probe in [n - 1, n, n + n / 2, n * 3 - 1] {
                assert!(human_size(probe).len() <= 4, "{probe} -> {}", human_size(probe));
            }
            n *= 10;
        }
    }

    #[test]
    fn control_characters_in_names_are_escaped() {
        assert_eq!(escape_controls("plain.rs"), "plain.rs");
        assert_eq!(escape_controls("a\x1b[31mb"), "a\\u{1b}[31mb");
        assert_eq!(escape_controls("two\nlines"), "two\\nlines");
        let dir = scratch_dir("controls");
        fs::write(dir.join("evil\x1b]0;title\x07.txt"), "").unwrap();
        for plain in [true, false] {
            let rows: Vec<String> = render(&dir, Opts { plain, depth: None, ascii: false })
                .unwrap()
                .iter()
                .map(|r| r.ansi(true))
                .collect();
            assert!(rows[0].contains("evil\\u{1b}]0;title\\u{7}.txt"), "{rows:?}");
            assert!(!rows[0].contains('\x07'), "{rows:?}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_unmerged_pair_shows_as_a_conflict() {
        for xy in [b"DD", b"AU", b"UD", b"UA", b"DU", b"AA", b"UU"] {
            assert_eq!(display_status(*xy), ['U', 'U'], "{}", String::from_utf8_lossy(xy));
        }
        // A plain staged add is not a conflict.
        assert_eq!(display_status(*b"A "), ['N', '-']);
    }

    #[test]
    fn git_status_lands_on_the_entry_it_names() {
        let st = vec![
            (*b" M", "a.rs".to_string()),
            (*b"A ", "b.rs".to_string()),
            (*b"??", "c.rs".to_string()),
            (*b"!!", "target/".to_string()),
        ];
        let cols = git_columns(&paths(&["a.rs", "b.rs", "c.rs", "target", "clean.rs"]), &st);
        assert_eq!(cols, [['-', 'M'], ['N', '-'], ['-', 'N'], ['-', 'I'], ['-', '-']]);
    }

    #[test]
    fn a_directory_shows_the_most_notable_status_inside_it() {
        let st = vec![
            (*b"??", "src/new.rs".to_string()),
            (*b" M", "src/lib.rs".to_string()),
            (*b"!!", "src/debug.log".to_string()),
            (*b"!!", "docs/out.html".to_string()),
        ];
        let cols = git_columns(&paths(&["src", "docs"]), &st);
        // An ignored file inside a directory doesn't make the directory ignored.
        assert_eq!(cols, [['-', 'M'], ['-', '-']]);
    }

    #[test]
    fn a_wholly_ignored_dir_marks_every_entry() {
        let st = vec![(*b"!!", String::new())];
        assert_eq!(git_columns(&paths(&["a", "b"]), &st), [['-', 'I'], ['-', 'I']]);
    }

    /// Flat rows: a name's anchor is its first segment, its path the whole.
    fn paths(names: &[&str]) -> Vec<(String, String)> {
        names
            .iter()
            .map(|n| (n.split_once('/').map_or(*n, |(h, _)| h).to_string(), n.to_string()))
            .collect()
    }

    #[test]
    fn a_tree_lists_each_directory_under_its_row_with_branches() {
        let dir = scratch_dir("tree");
        fs::create_dir_all(dir.join("src/inner")).unwrap();
        fs::write(dir.join("src/inner/deep.rs"), "").unwrap();
        fs::write(dir.join("src/lib.rs"), "").unwrap();
        fs::write(dir.join("src/main.rs"), "").unwrap();
        fs::create_dir_all(dir.join(".git/objects")).unwrap();
        fs::write(dir.join(".git/HEAD"), "").unwrap();
        fs::create_dir_all(dir.join("one/two")).unwrap();
        fs::write(dir.join("one/two/x.txt"), "").unwrap();
        fs::write(dir.join("Cargo.toml"), "").unwrap();
        // one level is the flat listing with no branches at all.
        assert_eq!(tree(&dir, 1), [".git/", "one/two/", "src/", "Cargo.toml"]);
        assert_eq!(
            tree(&dir, usize::MAX),
            [
                ".git/",
                "one/two/",
                "`-- x.txt",
                "src/",
                "|-- inner/",
                "|   `-- deep.rs",
                "|-- lib.rs",
                "`-- main.rs",
                "Cargo.toml",
            ]
        );
        // two levels stop under src; the chain counts as one row.
        assert_eq!(
            tree(&dir, 2),
            [
                ".git/",
                "one/two/",
                "`-- x.txt",
                "src/",
                "|-- inner/",
                "|-- lib.rs",
                "`-- main.rs",
                "Cargo.toml"
            ]
        );
        let unicode = Opts { plain: true, depth: Some(3), ascii: false };
        let rows: Vec<String> =
            render(&dir, unicode).unwrap().into_iter().map(|r| r.text).collect();
        assert_eq!(rows[4], "\u{251c}\u{2500}\u{2500} inner/");
        assert_eq!(rows[5], "\u{2502}   \u{2514}\u{2500}\u{2500} deep.rs");
        // the full row keeps the columns in front of the branches.
        let full = render(&dir, Opts { plain: false, ..unicode }).unwrap();
        assert_eq!(full[5].text, "   0 \u{2502}   \u{2514}\u{2500}\u{2500} deep.rs");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_plain_tree_does_not_enter_an_ignored_directory_either() {
        let dir = scratch_dir("plain-ignored");
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git").arg("-C").arg(&dir).args(args).status();
            assert!(ok.unwrap().success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        // which has git name the ignored files rather than their directory.
        git(&["config", "status.showUntrackedFiles", "all"]);
        fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        fs::create_dir(dir.join("target")).unwrap();
        fs::write(dir.join("target/out.o"), "").unwrap();
        fs::create_dir(dir.join("src")).unwrap();
        fs::write(dir.join("src/lib.rs"), "").unwrap();
        assert_eq!(
            tree(&dir, usize::MAX),
            [".git/", "src/", "`-- lib.rs", "target/", ".gitignore"]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn folds_open_and_close_directories_over_what_the_depth_does() {
        let dir = scratch_dir("folds");
        for sub in ["src/inner/deep", "one/two", ".git/objects/00", "out/obj/x"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
            fs::write(dir.join(sub).join("f"), "").unwrap();
        }
        for file in ["src/lib.rs", "src/inner/mod.rs", ".git/HEAD", "out/log"] {
            fs::write(dir.join(file), "").unwrap();
        }
        std::os::unix::fs::symlink("src", dir.join("to-src")).unwrap();
        let ignored = vec![(*b"!!", "out/".to_string())];
        let list = |depth, folds: &[(&str, bool)]| {
            let folds = folds.iter().map(|(p, open)| (dir.join(p), *open)).collect();
            let opts = Opts { plain: true, depth, ascii: true };
            super::render(&dir, opts, &folds, Some(&ignored)).unwrap()
        };
        let texts =
            |rows: &[Row]| rows.iter().map(|r| r.text.trim_end().to_string()).collect::<Vec<_>>();

        // opened by hand a directory shows one level, also where the depth
        // would go all the way.
        let flat = list(None, &[("src", true)]);
        assert_eq!(
            texts(&flat),
            [".git/", "one/two/", "out/", "src/", "|-- inner/", "`-- lib.rs", "to-src -> src"]
                .map(|t| t.split(" ->").next().unwrap())
        );
        let open: Vec<_> = flat.iter().map(|r| (r.node.depth, r.node.open)).collect();
        assert_eq!(
            open,
            [
                (0, Some(false)),
                (0, Some(false)),
                (0, Some(false)),
                (0, Some(true)),
                (1, Some(false)),
                (1, None),
                (0, None)
            ]
        );
        let all = Some(usize::MAX);
        let by_hand = [("src", false), ("one/two", false), (".git", true), ("out", true)];
        assert_eq!(
            texts(&list(all, &by_hand)),
            [
                ".git/",
                "|-- objects/00/",
                "`-- HEAD",
                "one/two/",
                "out/",
                "|-- obj/x/",
                "`-- log",
                "src/",
                "to-src"
            ]
        );
        // one closed inside another stays so when the outer one is open.
        let inner = texts(&list(all, &[("src/inner", false), ("one/two", false)]));
        assert_eq!(inner[3..6], ["src/", "|-- inner/", "`-- lib.rs"]);

        let joined = [("one", false), ("one/two", true)];
        assert_eq!(texts(&list(None, &joined))[1..3], ["one/two/", "out/"]);

        let chain: Vec<_> = flat[1].node.dirs().collect();
        assert_eq!(chain, [dir.join("one/two"), dir.join("one")]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_nested_change_is_charged_to_the_row_and_every_directory_above_it() {
        let st =
            vec![(*b" M", "src/inner/deep.rs".to_string()), (*b"??", "docs/new.md".to_string())];
        let rows = vec![
            ("src".to_string(), "src".to_string()),
            ("src/inner".to_string(), "src/inner".to_string()),
            ("src/inner/deep.rs".to_string(), "src/inner/deep.rs".to_string()),
            ("src/lib.rs".to_string(), "src/lib.rs".to_string()),
            ("docs".to_string(), "docs".to_string()),
        ];
        let cols = git_columns(&rows, &st);
        assert_eq!(cols, [['-', 'M'], ['-', 'M'], ['-', 'M'], ['-', '-'], ['-', 'N']]);
        // an ignored directory marks the rows inside it, not its parent.
        let st = vec![(*b"!!", "src/target/".to_string())];
        let rows = vec![
            ("src".to_string(), "src".to_string()),
            ("src/target".to_string(), "src/target".to_string()),
            ("src/target/x.o".to_string(), "src/target/x.o".to_string()),
        ];
        assert_eq!(git_columns(&rows, &st), [['-', '-'], ['-', 'I'], ['-', 'I']]);
        // an untracked one is all git names, but for what it ignores inside.
        let ignored = (*b"!!", "src/target/".to_string());
        for untracked in ["src/", ""] {
            let st = vec![(*b"??", untracked.to_string()), ignored.clone()];
            assert_eq!(git_columns(&rows, &st), [['-', 'N'], ['-', 'I'], ['-', 'I']]);
        }
        let rows = [("src".to_string(), "src".to_string()), ("src/a".into(), "src/a".into())];
        assert_eq!(git_columns(&rows, &[(*b"??", "src/".into())]), [['-', 'N'], ['-', 'N']]);
        let st = [(*b"D ", "src/a".into()), (*b"??", "src/".into())];
        assert_eq!(git_columns(&rows, &st), [['D', 'N'], ['D', 'N']]);
    }

    #[test]
    fn a_chain_of_sole_subdirectories_collapses_into_one_row() {
        let dir = scratch_dir("chain");
        fs::create_dir_all(dir.join("foo/bar/baz")).unwrap();
        fs::write(dir.join("foo/bar/baz/x.rs"), "").unwrap();
        fs::write(dir.join("foo/bar/baz/y.rs"), "").unwrap();
        fs::create_dir_all(dir.join("a/b/c/d/e")).unwrap();
        fs::write(dir.join("f.txt"), "").unwrap();
        assert_eq!(texts(&dir, true), ["a/b/c/d/e/", "foo/bar/baz/", "f.txt"]);
        let rows = render(&dir, Opts { plain: true, depth: Some(9), ascii: true }).unwrap();
        let paths: Vec<_> = rows.iter().map(|r| r.node.path.strip_prefix(&dir).unwrap()).collect();
        let want = ["a/b/c/d/e", "foo/bar/baz", "foo/bar/baz/x.rs", "foo/bar/baz/y.rs", "f.txt"];
        assert_eq!(paths, want.map(Path::new));
        assert_eq!(texts(&dir, false), ["   - a/b/c/d/e/", "   - foo/bar/baz/", "   0 f.txt"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_chain_stops_at_a_directory_with_more_than_one_entry() {
        let dir = scratch_dir("chain-stop");
        fs::create_dir_all(dir.join("one/two")).unwrap();
        fs::create_dir(dir.join("one/two/three")).unwrap();
        fs::create_dir(dir.join("one/two/four")).unwrap();
        fs::create_dir_all(dir.join("dot/sub")).unwrap();
        fs::write(dir.join("dot/.hidden"), "").unwrap();
        fs::create_dir_all(dir.join("top/a")).unwrap();
        fs::create_dir(dir.join("top/b")).unwrap();
        assert_eq!(texts(&dir, true), ["dot/", "one/two/", "top/"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_chain_ends_before_a_git_directory() {
        let dir = scratch_dir("chain-git");
        fs::create_dir_all(dir.join("fresh/.git/objects")).unwrap();
        assert_eq!(tree(&dir, usize::MAX), ["fresh/", "`-- .git/"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_chain_ends_before_a_file_or_a_link() {
        let dir = scratch_dir("chain-end");
        fs::create_dir_all(dir.join("f/g")).unwrap();
        fs::write(dir.join("f/g/only.rs"), "").unwrap();
        fs::create_dir_all(dir.join("l/m")).unwrap();
        fs::create_dir(dir.join("target")).unwrap();
        std::os::unix::fs::symlink("../../target", dir.join("l/m/link")).unwrap();
        // A link to a dir holding a sole subdirectory is not expanded either.
        fs::create_dir_all(dir.join("real/inner")).unwrap();
        std::os::unix::fs::symlink("real", dir.join("to-real")).unwrap();
        assert_eq!(texts(&dir, true), ["f/g/", "l/m/", "real/inner/", "target/", "to-real"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unreadable_level_ends_the_chain() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch_dir("chain-perm");
        fs::create_dir_all(dir.join("p/q/r")).unwrap();
        fs::set_permissions(dir.join("p/q"), fs::Permissions::from_mode(0o000)).unwrap();
        let rows = render(&dir, Opts { plain: true, depth: None, ascii: false });
        fs::set_permissions(dir.join("p/q"), fs::Permissions::from_mode(0o755)).unwrap();
        // Root reads through a 000 dir, so the chain may run on to r.
        let rows = rows.unwrap();
        assert!(matches!(rows.as_slice(), [r] if r.text == "p/q/" || r.text == "p/q/r/"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_segment_of_a_chain_is_escaped() {
        let dir = scratch_dir("chain-escape");
        fs::create_dir_all(dir.join("a\x1b/b\x07c")).unwrap();
        assert_eq!(texts(&dir, true), ["a\\u{1b}/b\\u{7}c/"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_collapsed_row_takes_the_status_of_everything_inside_it() {
        let st = vec![
            (*b"??", "foo/bar/baz/new.rs".to_string()),
            (*b"!!", "foo/bar/baz/debug.log".to_string()),
            (*b"!!", "ign/sub/".to_string()),
            (*b"!!", "half/".to_string()),
        ];
        let cols = git_columns(&paths(&["foo/bar/baz", "ign/sub", "half/way", "clean/x"]), &st);
        // An ignored dir at or above the row's path covers the whole row;
        // an ignored file below it doesn't.
        assert_eq!(cols, [['-', 'N'], ['-', 'I'], ['-', 'I'], ['-', '-']]);
        let st = vec![(*b"!!", "foo/bar/baz/deeper/".to_string())];
        assert_eq!(git_columns(&paths(&["foo/bar/baz"]), &st), [['-', '-']]);
        // A sibling whose name merely extends the row's is not above it.
        assert!(!covers("foo/ba", "foo/bar"));
        assert!(covers("foo", "foo/bar"));
        assert!(covers("foo/bar", "foo/bar"));
    }
}
