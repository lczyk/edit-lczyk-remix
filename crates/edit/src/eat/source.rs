//! What eat reads, behind one surface: a file, stdin, a command's stdout
//! or a directory listing. A [`Source`] is built from a [`SourceSpec`] and
//! produces a [`Load`] on request. The stream asks once and waits
//! ([`Source::load`]); the viewer starts a load and polls for it
//! ([`Source::start`] / [`Source::poll`]), so a slow command or listing
//! never holds up the screen, and asks [`Source::probe`] between loads whether there
//! is anything new to fetch.
//!
//! Nothing here knows about a text buffer or a terminal: content comes
//! back as a reader, as bytes or as listing rows, and the sink decides
//! what to do with it.

use std::io::{self, BufRead as _, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use crate::watch::FileStat;

use super::exec;
use super::listing::{self, Folds, GitStatus, Node, Row};
use super::route::SourceSpec;

/// A source, with whatever state its kind keeps between loads.
pub(crate) struct Source {
    kind: Kind,
    /// A synchronous kind's load, parked between `start` and `poll`.
    ready: Option<Result<Load, String>>,
}

enum Kind {
    File {
        path: PathBuf,
        /// What the file looked like when it was last loaded, for `probe`.
        stat: Option<FileStat>,
    },
    Stdin,
    Command {
        argv: Vec<String>,
        /// Length and hash of the previous stdout, so the same output
        /// again is `Unchanged` without keeping a copy of it.
        last: Option<(usize, u64)>,
        run: Option<exec::Run>,
    },
    Dir {
        path: PathBuf,
        opts: listing::Opts,
        folds: Folds,
        /// The previous listing, so the same rows again are `Unchanged`,
        /// and the git status it was made with.
        last: Option<Vec<Row>>,
        git: Option<Arc<GitStatus>>,
        run: Option<JoinHandle<io::Result<Listing>>>,
    },
}

type Listing = (Vec<Row>, Option<Arc<GitStatus>>);

/// What a load produced.
pub(crate) enum Load {
    New(Snapshot),
    /// Nothing to show again: the same bytes or rows as last time, or a
    /// command that failed without producing anything.
    Unchanged(Option<Failure>),
}

pub(crate) struct Snapshot {
    pub(crate) content: Content,
    /// A command that did not exit 0, output or not.
    pub(crate) failure: Option<Failure>,
}

pub(crate) enum Content {
    /// Streamed; `size_hint` is the total length when it is known.
    Reader {
        reader: Box<dyn Read>,
        size_hint: Option<usize>,
    },
    Bytes(Vec<u8>),
    /// A directory listing, one row per entry.
    Rows(Vec<Row>),
}

/// What a command's nonzero exit left behind.
pub(crate) struct Failure {
    pub(crate) status: ExitStatus,
    pub(crate) stderr: Vec<u8>,
}

impl Failure {
    fn of(out: &exec::Output) -> Option<Failure> {
        (!out.status.success()).then(|| Failure { status: out.status, stderr: out.stderr.clone() })
    }

    /// One line for a header: the exit code and the last stderr line.
    pub(crate) fn note(&self) -> String {
        exec::failure_note_of(self.status, &self.stderr)
    }
}

/// What a cheap look at the source says, between loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Probe {
    Changed,
    Unchanged,
    /// The source has no cheap probe; the only way to know is a load.
    Unknown,
}

impl Content {
    /// The content as lines, `\n` stripped, as `BufRead::lines` gives
    /// them: invalid utf-8 is an error, not a replacement character.
    pub(crate) fn lines(self) -> io::Result<Vec<String>> {
        match self {
            Content::Reader { reader, .. } => {
                BufReader::with_capacity(128 * 1024, reader).lines().collect()
            }
            Content::Bytes(bytes) => bytes.lines().collect(),
            Content::Rows(rows) => Ok(rows.into_iter().map(|r| r.text).collect()),
        }
    }
}

impl Source {
    /// `listing` is how a directory is listed; nothing else reads it.
    pub(crate) fn new(spec: SourceSpec, listing: listing::Opts) -> Source {
        let kind = match spec {
            SourceSpec::File(path) => Kind::File { path, stat: None },
            SourceSpec::Stdin => Kind::Stdin,
            SourceSpec::Command(argv) => Kind::Command { argv, last: None, run: None },
            SourceSpec::Dir(path) => Kind::Dir {
                path,
                opts: listing,
                folds: Folds::new(),
                last: None,
                git: None,
                run: None,
            },
        };
        Source { kind, ready: None }
    }

    /// The source as a header or an error message names it.
    pub(crate) fn label(&self) -> String {
        match &self.kind {
            Kind::File { path, .. } | Kind::Dir { path, .. } => path.display().to_string(),
            Kind::Stdin => "stdin".to_string(),
            Kind::Command { argv, .. } => exec::label(argv),
        }
    }

    /// The path on disk, for language detection and the gutter baseline.
    pub(crate) fn path(&self) -> Option<&Path> {
        match &self.kind {
            Kind::File { path, .. } | Kind::Dir { path, .. } => Some(path),
            Kind::Stdin | Kind::Command { .. } => None,
        }
    }

    /// Whether a load is in flight.
    pub(crate) fn is_running(&self) -> bool {
        matches!(&self.kind, Kind::Command { run: Some(_), .. } | Kind::Dir { run: Some(_), .. })
    }

    /// Has the source changed since it was last loaded? A file compares
    /// its stat; a vanished file, or one that has appeared, counts as a
    /// change. Everything else has to be loaded to find out.
    pub(crate) fn probe(&self) -> Probe {
        match &self.kind {
            Kind::File { path, stat } => match (stat, FileStat::from_path(path).ok()) {
                (Some(a), Some(b)) if *a == b => Probe::Unchanged,
                (None, None) => Probe::Unchanged,
                _ => Probe::Changed,
            },
            Kind::Stdin | Kind::Command { .. } | Kind::Dir { .. } => Probe::Unknown,
        }
    }

    /// Read everything, now. `Err` is why nothing could be read: a file
    /// that would not open, a command that would not spawn.
    pub(crate) fn load(&mut self) -> Result<Load, String> {
        match &mut self.kind {
            Kind::Command { argv, last, .. } => {
                let out = exec::run(argv).map_err(|e| e.to_string())?;
                Ok(finish_command(out, last))
            }
            _ => self.load_now(),
        }
    }

    /// Begin a load. A command is spawned, and a directory, whose git
    /// column is one too, is listed on a thread; both land through
    /// [`poll`]. Every other kind is read here and handed back by the next
    /// `poll`. `Err` is a spawn failure. A load already running is left to
    /// finish.
    ///
    /// [`poll`]: Source::poll
    pub(crate) fn start(&mut self) -> Result<(), String> {
        match &mut self.kind {
            Kind::Command { argv, run, .. } => {
                if run.is_none() {
                    *run = Some(exec::start(argv).map_err(|e| e.to_string())?);
                }
                Ok(())
            }
            Kind::Dir { path, opts, folds, run, .. } => {
                if run.is_none() {
                    let (path, opts, folds) = (path.clone(), *opts, folds.clone());
                    *run = Some(on_thread(move || {
                        let git = listing::status(&path, opts).map(Arc::new);
                        let rows = listing::render(&path, opts, &folds, git.as_deref())?;
                        Ok((rows, git))
                    })?);
                }
                Ok(())
            }
            _ => {
                self.ready = Some(self.load_now());
                Ok(())
            }
        }
    }

    /// Begin a load of a listing with the row of `node` opened or closed, in
    /// place of one in flight. False if that one has it so already. It goes
    /// by the git status of the last load: asking git takes most of a
    /// listing's time, and this one is waited for. Other kinds have nothing
    /// to open.
    pub(crate) fn fold(&mut self, node: &Node, open: bool) -> Result<bool, String> {
        let Kind::Dir { path, opts, folds, git, run, .. } = &mut self.kind else {
            return Ok(false);
        };
        let mut changed = false;
        for dir in node.dirs() {
            changed |= folds.insert(dir.to_path_buf(), open) != Some(open);
        }
        let starts = changed || run.is_none();
        if starts {
            let (path, opts, folds, git) = (path.clone(), *opts, folds.clone(), git.clone());
            *run = Some(on_thread(move || {
                let rows = listing::render(&path, opts, &folds, git.as_deref())?;
                Ok((rows, git))
            })?);
        }
        Ok(starts)
    }

    /// Whether the row of `node` was opened or closed, if it was.
    pub(crate) fn folded(&self, node: &Node) -> Option<bool> {
        match &self.kind {
            Kind::Dir { folds, .. } => listing::folded(folds, node.dirs()),
            _ => None,
        }
    }

    /// Have the next poll load again: a file's stat is dropped, and a
    /// listing in flight is left to finish by itself, unread.
    pub(crate) fn forget(&mut self) {
        match &mut self.kind {
            Kind::File { stat, .. } => *stat = None,
            Kind::Dir { run, .. } => *run = None,
            Kind::Stdin | Kind::Command { .. } => {}
        }
    }

    /// `Some` once a started load has landed.
    pub(crate) fn poll(&mut self) -> Option<Result<Load, String>> {
        match &mut self.kind {
            Kind::Command { run, last, .. } => {
                let out = match run.as_mut()?.poll() {
                    Ok(None) => return None,
                    Ok(Some(out)) => Ok(out),
                    Err(e) => Err(e.to_string()),
                };
                *run = None;
                Some(out.map(|out| finish_command(out, last)))
            }
            Kind::Dir { run, last, git, .. } => {
                let landed = run.take_if(|run| run.is_finished())?.join();
                let landed = landed.unwrap_or_else(|_| Err(io::Error::other("the listing failed")));
                Some(landed.map_err(|e| e.to_string()).map(|(rows, status)| {
                    *git = status;
                    finish_listing(rows, last)
                }))
            }
            _ => self.ready.take(),
        }
    }

    /// [`poll`], giving a load up to `grace` to finish first, so a quick
    /// one lands before the next paint. A synchronous kind lands at once.
    ///
    /// [`poll`]: Source::poll
    pub(crate) fn wait_up_to(&mut self, grace: Duration) -> Option<Result<Load, String>> {
        let until = std::time::Instant::now() + grace;
        loop {
            if let Some(load) = self.poll() {
                return Some(load);
            }
            if !self.is_running() || std::time::Instant::now() >= until {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn load_now(&mut self) -> Result<Load, String> {
        let content = match &mut self.kind {
            Kind::File { path, stat } => {
                // Nothing is on record until it opens. A file that is gone
                // stays `Unchanged` until it is back, and one that is there
                // but unreadable is `Changed`, to be tried again.
                let now = FileStat::from_path(path).ok();
                *stat = None;
                let file = std::fs::File::open(&*path).map_err(|e| e.to_string())?;
                let meta = file.metadata().ok();
                // One opens fine and only fails when read, which is too
                // late for the reader to keep what it had.
                if meta.as_ref().is_some_and(|m| m.is_dir()) {
                    return Err(io::Error::from(io::ErrorKind::IsADirectory).to_string());
                }
                *stat = now;
                let size_hint = meta.map(|m| m.len() as usize);
                Content::Reader { reader: Box::new(file), size_hint }
            }
            Kind::Stdin => {
                Content::Reader { reader: Box::new(io::stdin().lock()), size_hint: None }
            }
            Kind::Dir { path, opts, folds, last, .. } => {
                let git = listing::status(path, *opts);
                let rows = listing::render(path, *opts, folds, git.as_ref());
                return Ok(finish_listing(rows.map_err(|e| e.to_string())?, last));
            }
            Kind::Command { .. } => unreachable!("a command is loaded through its run"),
        };
        Ok(Load::New(Snapshot { content, failure: None }))
    }
}

fn on_thread(
    list: impl FnOnce() -> io::Result<Listing> + Send + 'static,
) -> Result<JoinHandle<io::Result<Listing>>, String> {
    std::thread::Builder::new().spawn(list).map_err(|e| e.to_string())
}

/// A listing into a load, `Unchanged` when it has the same rows as last
/// time.
fn finish_listing(rows: Vec<Row>, last: &mut Option<Vec<Row>>) -> Load {
    if last.as_ref() == Some(&rows) {
        return Load::Unchanged(None);
    }
    *last = Some(rows.clone());
    Load::New(Snapshot { content: Content::Rows(rows), failure: None })
}

/// A returned command into a load. A failure without output is not a
/// load: the previous content stands and the failure is the note. One
/// that exits nonzero with output (`diff`, `grep`) is loaded, and still
/// carries the failure. The same bytes as last time are `Unchanged`, so
/// a live view does not repaint for nothing.
fn finish_command(out: exec::Output, last: &mut Option<(usize, u64)>) -> Load {
    let failure = Failure::of(&out);
    if out.stdout.is_empty() && failure.is_some() {
        return Load::Unchanged(failure);
    }
    let fingerprint = (out.stdout.len(), crate::hash::hash(0, &out.stdout));
    if *last == Some(fingerprint) {
        return Load::Unchanged(failure);
    }
    *last = Some(fingerprint);
    Load::New(Snapshot { content: Content::Bytes(out.stdout), failure })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn command(parts: &[&str]) -> Source {
        Source::new(SourceSpec::Command(argv(parts)), listing::Opts::default())
    }

    fn bytes(load: Result<Load, String>) -> Vec<u8> {
        match load {
            Ok(Load::New(Snapshot { content: Content::Bytes(b), .. })) => b,
            _ => panic!("not a new load of bytes"),
        }
    }

    #[test]
    fn a_file_is_a_reader_with_a_stat_to_probe_against() {
        let dir = std::env::temp_dir().join(format!("eat-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let mut source = Source::new(SourceSpec::File(path.clone()), listing::Opts::default());
        assert_eq!(source.path(), Some(path.as_path()));
        assert_eq!(source.label(), path.display().to_string());
        assert_eq!(source.probe(), Probe::Changed, "never loaded, so anything is news");
        let Ok(Load::New(snap)) = source.load() else { panic!("a readable file loads") };
        assert!(snap.failure.is_none());
        let Content::Reader { size_hint, reader } = snap.content else { panic!("a file streams") };
        assert_eq!(size_hint, Some(8));
        assert_eq!(Content::Reader { reader, size_hint }.lines().unwrap(), ["one", "two"]);
        assert_eq!(source.probe(), Probe::Unchanged);
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        assert_eq!(source.probe(), Probe::Changed);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(source.probe(), Probe::Changed, "a vanished file is a change");
        assert!(source.load().is_err());
        assert_eq!(source.probe(), Probe::Unchanged, "and stays gone until it is back");
        std::fs::create_dir(&path).unwrap();
        assert_eq!(source.probe(), Probe::Changed);
        assert!(source.load().is_err(), "a directory in its place is not read");
        assert_eq!(source.probe(), Probe::Changed, "and is tried again");
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, "back\n").unwrap();
        assert_eq!(source.probe(), Probe::Changed);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_synchronous_source_lands_on_the_poll_after_start() {
        let mut source = Source::new(
            SourceSpec::File(PathBuf::from("/nonexistent/x")),
            listing::Opts::default(),
        );
        assert!(source.poll().is_none(), "nothing started yet");
        source.start().unwrap();
        assert!(!source.is_running());
        assert!(matches!(source.poll(), Some(Err(_))));
        assert!(source.poll().is_none(), "taken once");
    }

    #[test]
    fn a_command_is_polled_until_it_lands() {
        let mut source = command(&["sh", "-c", "sleep 0.2; echo late; exit 2"]);
        assert_eq!(source.probe(), Probe::Unknown);
        source.start().unwrap();
        assert!(source.is_running());
        assert!(source.poll().is_none(), "polled as finished before it could be");
        source.start().unwrap();
        assert!(source.is_running(), "a second start leaves the run alone");
        let out = loop {
            if let Some(out) = source.poll() {
                break out;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!source.is_running());
        let Ok(Load::New(snap)) = out else { panic!("output with a failure loads") };
        assert_eq!(snap.failure.unwrap().note(), "exit 2");
        assert!(matches!(snap.content, Content::Bytes(ref b) if b == b"late\n"));
        // a quick command lands inside the grace.
        let mut quick = command(&["echo", "now"]);
        quick.start().unwrap();
        let out = quick.wait_up_to(Duration::from_secs(2)).expect("echo returns within 2s");
        assert_eq!(bytes(out), b"now\n");
        assert!(!quick.is_running());
    }

    #[test]
    fn a_command_loads_with_its_failure_and_the_same_output_again_is_unchanged() {
        let mut source = command(&["sh", "-c", "echo out; echo err >&2; exit 3"]);
        assert_eq!(source.label(), "sh -c 'echo out; echo err >&2; exit 3'");
        assert!(source.path().is_none());
        let Ok(Load::New(snap)) = source.load() else { panic!("output with a failure loads") };
        let failure = snap.failure.expect("exit 3 is a failure");
        assert_eq!(failure.status.code(), Some(3));
        assert_eq!(failure.stderr, b"err\n");
        assert!(matches!(snap.content, Content::Bytes(ref b) if b == b"out\n"));
        // the second run: same bytes, so nothing new, but the failure
        // is still reported.
        match source.load() {
            Ok(Load::Unchanged(Some(f))) => assert_eq!(f.status.code(), Some(3)),
            _ => panic!("the same output again is unchanged"),
        }
    }

    #[test]
    fn a_failure_without_output_does_not_replace_what_was_there() {
        let flag = std::env::temp_dir().join(format!("eat-source-flag-{}", std::process::id()));
        let _ = std::fs::remove_file(&flag);
        let script = format!("if [ -e '{}' ]; then exit 4; else echo hi; fi", flag.display());
        let mut source = command(&["sh", "-c", &script]);
        assert_eq!(bytes(source.load()), b"hi\n");
        std::fs::write(&flag, "").unwrap();
        let again = source.load();
        std::fs::remove_file(&flag).unwrap();
        match again {
            Ok(Load::Unchanged(Some(f))) => assert_eq!(f.status.code(), Some(4)),
            _ => panic!("an empty failure is unchanged with the failure"),
        }
    }

    #[test]
    fn a_missing_program_is_an_error() {
        assert!(command(&["/nonexistent/eat-test-program"]).load().is_err());
        assert!(command(&["/nonexistent/eat-test-program"]).start().is_err());
        assert!(command(&[]).load().is_err());
    }

    #[test]
    fn a_fold_goes_by_the_git_status_of_the_last_load() {
        let dir = std::env::temp_dir().join(format!("eat-source-fold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/new.rs"), "").unwrap();
        let init =
            std::process::Command::new("git").arg("-C").arg(&dir).args(["init", "-q"]).status();
        assert!(init.unwrap().success());
        let mut source = Source::new(SourceSpec::Dir(dir.clone()), listing::Opts::default());
        let grace = Duration::from_secs(5);
        let texts = |source: &mut Source| match source.wait_up_to(grace) {
            Some(Ok(Load::New(snap))) => snap.content.lines().unwrap(),
            _ => panic!("a new listing lands within 5s"),
        };
        source.start().unwrap();
        assert_eq!(texts(&mut source), ["   - -- .git/", "   - -N sub/"]);

        // asked again git would find no repository, and no column.
        std::fs::rename(dir.join(".git"), dir.join("gone")).unwrap();
        // one in flight without the fold gives way to one with it.
        source.start().unwrap();
        let sub = Node { path: dir.join("sub"), ..Node::default() };
        assert!(source.fold(&sub, true).unwrap());
        assert!(!source.fold(&sub, true).unwrap(), "started over for the same");
        let rows = texts(&mut source);
        assert_eq!(
            rows,
            ["   - -- gone/", "   - -N sub/", "   0 -N \u{2514}\u{2500}\u{2500} new.rs"]
        );
        // and later loads keep it.
        source.start().unwrap();
        assert_eq!(
            texts(&mut source),
            ["   - gone/", "   - sub/", "   0 \u{2514}\u{2500}\u{2500} new.rs"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_directory_is_rows_and_the_same_listing_again_is_unchanged() {
        let dir = std::env::temp_dir().join(format!("eat-source-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.rs"), "").unwrap();
        let plain = listing::Opts { plain: true, depth: None, ascii: false };
        let mut source = Source::new(SourceSpec::Dir(dir.clone()), plain);
        assert_eq!(source.probe(), Probe::Unknown, "a listing has to be made to compare");
        let Ok(Load::New(snap)) = source.load() else { panic!("a readable dir loads") };
        assert_eq!(snap.content.lines().unwrap(), ["sub/", "a.rs"]);
        assert!(matches!(source.load(), Ok(Load::Unchanged(None))));
        std::fs::write(dir.join("b.rs"), "").unwrap();
        let Ok(Load::New(snap)) = source.load() else { panic!("a new entry is a new listing") };
        assert_eq!(snap.content.lines().unwrap(), ["sub/", "a.rs", "b.rs"]);
        // started rather than loaded, it lands through a poll.
        std::fs::write(dir.join("c.rs"), "").unwrap();
        source.start().unwrap();
        assert!(source.is_running());
        let Some(Ok(Load::New(snap))) = source.wait_up_to(Duration::from_secs(5)) else {
            panic!("a listing lands within 5s")
        };
        assert!(!source.is_running());
        assert_eq!(snap.content.lines().unwrap(), ["sub/", "a.rs", "b.rs", "c.rs"]);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(source.load().is_err());
        source.start().unwrap();
        assert!(matches!(source.wait_up_to(Duration::from_secs(5)), Some(Err(_))));
    }
}
