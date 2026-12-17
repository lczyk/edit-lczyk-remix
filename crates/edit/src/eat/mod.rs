//! eat -- a bat-like syntax-highlighting cat persona for edit.
//!
//! Reached by argv0 (a symlink named `eat`) or `edit --eat`. Three output
//! paths, picked in [`main`]:
//!
//! - **non-tty** -- highlight to ansi and write through, in [`stream`].
//!   Pipes, redirects, and the pager all land here.
//! - **tty snapshot** -- a read-only alt-screen viewer, in [`views`].
//!
//! `-x` swaps the file for a command's stdout ([`exec`]) and takes the
//! same two paths: the viewer on a tty, the stream otherwise.
//!
//! A directory argument goes down the non-tty path whatever stdout is,
//! as a [`listing`] in place of the file body, unless `-w` watches it: a
//! live listing takes the viewer. [`route`] has the whole table.
//!
//! The viewer's keymap and terminal setup are in [`viewer`]; everything
//! shares language detection via [`detect`].
//!
//! `e` in the viewer ends eat with [`Next::Edit`]: the caller opens the
//! file in the editor, in the same process.

pub mod cli;
pub mod detect;
pub mod exec;
pub mod gutter_view;
pub mod listing;
pub mod route;
pub mod source;
pub mod stream;
pub mod theme;
pub mod viewer;
pub mod views;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use cli::{Cli, LineRange, parse_cli, parse_line_range, prog_name, resolve_use_color};
use detect::{resolve_language, resolve_language_with};
use route::{Env, Plan, SourceSpec};

use crate::helpers::CoordType;

/// What the caller does once eat is done.
pub enum Next {
    Exit(ExitCode),
    /// Open `path` in the editor with logical line `line` on the top row.
    Edit {
        path: PathBuf,
        line: CoordType,
    },
}

fn run_viewer(spec: SourceSpec, watch: Option<Duration>, cli: &Cli) -> Next {
    let lang = match &spec {
        SourceSpec::File(path) => match resolve_language(path, cli.language.as_deref()) {
            Ok(lang) => Some(lang),
            Err(name) => return Next::Exit(unknown_language(&name)),
        },
        // `-l` or nothing: the output is sniffed once it is there.
        SourceSpec::Command(_) => match cli.language.as_deref() {
            Some(name) => match resolve_language_with(None, Some(name), Vec::new) {
                Ok(lang) => Some(lang),
                Err(name) => return Next::Exit(unknown_language(&name)),
            },
            None => None,
        },
        // A listing paints its own colours; no language gets a say.
        SourceSpec::Dir(_) => Some(lsh_defs::PLAIN),
        SourceSpec::Stdin => unreachable!("route keeps stdin off the viewer"),
    };
    // A command is a spawn per poll, not a stat, and so is a listing (its
    // git column): fifty of these at 50ms would be a core. The floor is a
    // quarter second, said in the header.
    let floor = match &spec {
        SourceSpec::Command(_) | SourceSpec::Dir(_) => Duration::from_millis(250),
        SourceSpec::File(_) | SourceSpec::Stdin => Duration::ZERO,
    };
    let watch = watch.map(|w| w.max(floor));
    // Only a file has something for the editor to open.
    let edit_path = match &spec {
        SourceSpec::File(path) => Some(path.clone()),
        SourceSpec::Command(_) | SourceSpec::Dir(_) | SourceSpec::Stdin => None,
    };
    let use_color = resolve_use_color(cli.color, true);
    // Tree branches follow the colour choice, as in the stream.
    let listing = listing::Opts { plain: false, depth: cli.tree.map(|t| t.0), ascii: !use_color };
    let source = source::Source::new(spec, listing);
    let wrap = cli.wrap.resolve();
    let editable = edit_path.is_some();
    match views::run_snapshot(source, lang, cli.number, use_color, wrap, watch, editable) {
        Ok(views::Outcome::Quit) => Next::Exit(ExitCode::SUCCESS),
        Ok(views::Outcome::Edit { line }) => match edit_path {
            Some(path) => Next::Edit { path, line },
            None => unreachable!("the view only offers edit when told the source is editable"),
        },
        Err(e) => {
            eprintln!("{}: {e}", prog_name());
            Next::Exit(ExitCode::FAILURE)
        }
    }
}

fn unknown_language(name: &str) -> ExitCode {
    eprintln!("{}: unknown language '{name}'", prog_name());
    ExitCode::from(2)
}

/// main entry point for eat. called from edit's argv0 dispatch -- either via a
/// symlink named `eat` or via `edit --eat`, which `via_eat_flag` tells apart
/// for the help text alone. there is no separate cargo target.
///
/// The caller owns process setup: the scratch arena is initialised before
/// this runs.
pub fn main(via_eat_flag: bool) -> Next {
    let cli: Cli = parse_cli(via_eat_flag);

    if let Some(fmt) = cli.list_languages {
        return Next::Exit(crate::langlist::list_languages(fmt.0));
    }

    if cli.version {
        println!("{} {}", prog_name(), version::version!());
        return Next::Exit(ExitCode::SUCCESS);
    }

    let line_range: Option<LineRange> = match cli.line_range.as_deref().map(parse_line_range) {
        Some(Ok(r)) => Some(r),
        Some(Err(e)) => {
            eprintln!("{}: invalid --line-range: {e}", prog_name());
            return Next::Exit(ExitCode::from(2));
        }
        None => None,
    };

    let plan = match route::route(&cli, &Env::detect()) {
        Ok(plan) => plan,
        Err(usage) => {
            let prog = prog_name();
            eprintln!("{prog}: {}", usage.message(&prog));
            return Next::Exit(ExitCode::from(2));
        }
    };

    // An unknown `-l` is refused whatever the plan; the viewer resolves it
    // again on the way in.
    if let Some(name) = cli.language.as_deref()
        && lsh_defs::detect::find_language(name).is_none()
    {
        return Next::Exit(unknown_language(name));
    }

    match plan {
        Plan::Viewer { source, watch } => run_viewer(source, watch, &cli),
        Plan::Stream { sources } => Next::Exit(stream::run(&sources, &cli, line_range)),
    }
}
