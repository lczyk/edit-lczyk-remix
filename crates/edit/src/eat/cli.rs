//! Argument parsing for the eat persona: one table of options and one
//! loop over the argv, [`parse_argv`].
//!
//! Hand-rolled for two things a stock parser won't do. `-w`, `-T` and `-L`
//! take a value that may be left out, and short options combine (`-wT`,
//! `-nw2sT`), optional values included.

use crate::langlist::ListFormat;

#[derive(PartialEq, Debug)]
pub(crate) struct Cli {
    pub(crate) language: Option<String>,
    pub(crate) plain: bool,
    pub(crate) number: bool,
    pub(crate) line_range: Option<String>,
    pub(crate) color: ColorMode,
    pub(crate) paging: PagingMode,
    pub(crate) wrap: WrapMode,
    pub(crate) watch: Option<PollInterval>,
    pub(crate) tree: Option<TreeDepth>,
    pub(crate) exec: bool,
    pub(crate) list_languages: Option<ListFormat>,
    pub(crate) version: bool,
    /// The paths, or with `exec` the command and its arguments.
    pub(crate) files: Vec<String>,
}

impl Default for Cli {
    fn default() -> Self {
        Cli {
            language: None,
            plain: false,
            number: false,
            line_range: None,
            color: ColorMode::Auto,
            paging: PagingMode::Auto,
            wrap: WrapMode::Auto,
            watch: None,
            tree: None,
            exec: false,
            list_languages: None,
            version: false,
            files: Vec::new(),
        }
    }
}

const HELP: &str = "\
eat -- a bat-like syntax-highlighting cat.

Arguments:
  [FILES...]           files to read (- for stdin); a directory is listed. with
                       -x, the command and its arguments

Options:
  -l, --language LANG  override syntax detection (required for stdin if no
                       shebang)
  -p, --plain          no highlighting, decorations, or paging -- act like cat
  -n, --number         show line numbers
      --line-range R   N | N: | :M | N:M
      --color WHEN     auto, always, never
      --paging WHEN    auto, always, never
      --wrap WHEN      auto, always, never (never chops long lines instead)
  -w, --watch [DUR]    live view: load the source again whenever it changes,
                       polled every DUR (500ms, 2s, 1m; a bare number is
                       seconds). without DUR it is 1s, or EAT_WATCH_INTERVAL_MS.
                       a command or a directory polls no faster than 250ms.
                       needs a tty and one file, one directory or a command;
                       with no path and nothing piped in it watches the working
                       directory
  -T, --tree [DEPTH]   list a directory as a tree, DEPTH levels deep, or all of
                       them. .git and git-ignored directories are not entered
  -x, --exec           run a command and show its stdout instead of reading
                       files. put -- before the command:
                       eat -x -- git diff main..HEAD
  -L, --list-languages [FORMAT]
                       print known languages and exit: pretty (default), plain,
                       json
      --version        print version and exit
  -h, --help           print this help and exit

Short options combine, each with its value: -wT, -nw2sT, -T2w.
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColorMode {
    Auto,
    Always,
    Never,
}

impl ColorMode {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(ColorMode::Auto),
            "always" => Ok(ColorMode::Always),
            "never" => Ok(ColorMode::Never),
            _ => Err(format!("invalid color mode: {value}. expected auto, always, or never")),
        }
    }
}

/// resolve whether to emit ansi colour, following the de-facto-standard
/// precedence (highest wins):
///
///   1. explicit cli flag (`--color always|never`).
///   2. `FORCE_COLOR` env var (any non-empty value other than `0`) -> on.
///   3. `NO_COLOR` env var (any non-empty value, per <https://no-color.org>) -> off.
///   4. fall back to whether the output stream is a tty.
///
/// kept as a free function so the various entry points (bulk render, follow,
/// list-languages) can all share it. testable via the `_with_env` variant
/// that takes the env values as parameters.
pub(crate) fn resolve_use_color(mode: ColorMode, output_is_tty: bool) -> bool {
    let force = std::env::var_os("FORCE_COLOR");
    let no = std::env::var_os("NO_COLOR");
    resolve_use_color_with_env(mode, output_is_tty, force.as_deref(), no.as_deref())
}

// The `NO_COLOR`-only half of this precedence lives in `crate::glyphs`,
// where the editor -- which has no `ColorMode` -- reads it.
pub(crate) fn resolve_use_color_with_env(
    mode: ColorMode,
    output_is_tty: bool,
    force_color: Option<&std::ffi::OsStr>,
    no_color: Option<&std::ffi::OsStr>,
) -> bool {
    // explicit cli flag wins.
    match mode {
        ColorMode::Always => return true,
        ColorMode::Never => return false,
        ColorMode::Auto => {}
    }
    // FORCE_COLOR overrides NO_COLOR + tty status. accept any non-empty value
    // except literal "0" (matches the convention used by chalk, supports-color,
    // and friends in the js ecosystem).
    if let Some(v) = force_color
        && !v.is_empty()
        && v != "0"
    {
        return true;
    }
    // NO_COLOR: any non-empty value disables, per https://no-color.org.
    if let Some(v) = no_color
        && !v.is_empty()
    {
        return false;
    }
    // fall back to terminal detection.
    output_is_tty
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PagingMode {
    Auto,
    Always,
    Never,
}

impl PagingMode {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(PagingMode::Auto),
            "always" => Ok(PagingMode::Always),
            "never" => Ok(PagingMode::Never),
            _ => Err(format!("invalid paging mode: {value}. expected auto, always, or never")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WrapMode {
    Auto,
    Always,
    Never,
}

impl WrapMode {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(WrapMode::Auto),
            "always" => Ok(WrapMode::Always),
            "never" => Ok(WrapMode::Never),
            _ => Err(format!("invalid wrap mode: {value}. expected auto, always, or never")),
        }
    }
}

impl WrapMode {
    /// Wrap state the tui views start in. `auto` wraps: the tui only ever runs
    /// on a tty, and clipping long lines by default hides content.
    pub(crate) fn resolve(self) -> bool {
        !matches!(self, WrapMode::Never)
    }
}

/// a poll interval parsed off the cli. accepts `30s`, `500ms`,
/// `1m`, `1.5s`, or a bare number (= seconds). minimum 50ms; smaller values
/// are silently clamped. zero / negative / non-finite values are rejected.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PollInterval(pub std::time::Duration);

impl PollInterval {
    /// minimum permitted poll interval. 50ms is enough headroom for a tui
    /// redraw + tick; anything below is just busy-looping w/out user value.
    pub const MIN: std::time::Duration = std::time::Duration::from_millis(50);

    /// default poll interval applied when `-w` is given w/out a value.
    pub const DEFAULT: std::time::Duration = std::time::Duration::from_secs(1);

    /// The interval when none was given: `EAT_WATCH_INTERVAL_MS` if it is
    /// set to a positive number, [`PollInterval::DEFAULT`] otherwise.
    pub fn from_env() -> Self {
        let ms = std::env::var("EAT_WATCH_INTERVAL_MS").ok();
        ms.and_then(|ms| ms.parse::<u64>().ok())
            .and_then(|ms| Self::parse(&format!("{ms}ms")).ok())
            .unwrap_or(PollInterval(Self::DEFAULT))
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        let s = value.trim();
        if s.is_empty() {
            return Err("empty duration".into());
        }
        // split numeric prefix from unit suffix.
        let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
        let (num_part, unit) = s.split_at(split);
        let n: f64 = num_part.parse().map_err(|_| format!("invalid duration: {value}"))?;
        if !n.is_finite() || n < 0.0 {
            return Err(format!("invalid duration: {value}"));
        }
        let ms = match unit {
            "" => n * 1000.0, // bare number = seconds
            "s" => n * 1000.0,
            "ms" => n,
            "m" => n * 60_000.0,
            other => {
                return Err(format!("invalid duration unit: '{other}' (expected ms, s, or m)"));
            }
        };
        if ms <= 0.0 {
            return Err("duration must be positive".into());
        }
        let mut d = std::time::Duration::from_millis(ms.round() as u64);
        if d < Self::MIN {
            d = Self::MIN;
        }
        Ok(PollInterval(d))
    }
}

/// `-T`'s depth: a positive count of levels, or `all`, which bare `-T`
/// means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TreeDepth(pub(crate) usize);

impl TreeDepth {
    const ALL: TreeDepth = TreeDepth(usize::MAX);

    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        if value == "all" {
            return Ok(TreeDepth::ALL);
        }
        match value.parse::<usize>() {
            Ok(n) if n > 0 => Ok(TreeDepth(n)),
            _ => Err(format!("invalid depth: {value} (expected a positive number or all)")),
        }
    }
}

pub(crate) struct LineRange {
    pub(crate) start: Option<usize>,
    pub(crate) end: Option<usize>,
}

pub(crate) fn parse_line_range(s: &str) -> Result<LineRange, String> {
    if s.is_empty() {
        return Err("empty line range".into());
    }

    let (start_str, end_str) = match s.split_once(':') {
        Some((l, r)) => (l, r),
        None => (s, ""),
    };

    let start = if start_str.is_empty() {
        None
    } else {
        Some(start_str.parse::<usize>().map_err(|e| format!("invalid line number: {e}"))?)
    };
    let end = if end_str.is_empty() {
        None
    } else {
        Some(end_str.parse::<usize>().map_err(|e| format!("invalid line number: {e}"))?)
    };

    Ok(LineRange { start, end })
}

/// File stem of argv[0], used as the program name prefix in messages.
pub(crate) fn prog_name() -> String {
    std::env::args_os()
        .next()
        .as_deref()
        .and_then(|p| std::path::Path::new(p).file_stem())
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "eat".to_string())
}

/// The process's argv as a [`Cli`]. Help and usage errors exit from here.
pub(crate) fn parse_cli(via_eat_flag: bool) -> Cli {
    // The parser takes `&str`, so a name that is not utf-8 can't reach eat.
    let argv: Vec<String> = match std::env::args_os().map(|a| a.into_string()).collect() {
        Ok(argv) => argv,
        Err(bad) => {
            eprintln!("{}: argument is not valid utf-8: {}", prog_name(), bad.to_string_lossy());
            std::process::exit(2);
        }
    };
    let Some((argv0, args)) = argv.split_first() else {
        eprintln!("{}: empty argv", prog_name());
        std::process::exit(1);
    };
    let invoked = if via_eat_flag { format!("{argv0} --eat") } else { argv0.clone() };

    match parse_argv(args, via_eat_flag, PollInterval::from_env()) {
        Ok(Parsed::Run(cli)) => cli,
        Ok(Parsed::Help) => {
            print!("Usage: {invoked} [OPTIONS] [--] [FILES...]\n\n{HELP}");
            std::process::exit(0);
        }
        Err(e) => {
            eprintln!("{}: {e}\nRun {invoked} --help for more information.", prog_name());
            std::process::exit(2);
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Parsed {
    Run(Cli),
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opt {
    Language,
    Plain,
    Number,
    LineRange,
    Color,
    Paging,
    Wrap,
    Watch,
    Tree,
    Exec,
    ListLanguages,
    Version,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Takes {
    Nothing,
    Value,
    /// A value that may be left out. A separate token is only taken for it
    /// when it parses as one, so `-w FILE` is a bare `-w` and a file.
    MaybeValue,
}

const OPTIONS: [(Opt, Option<char>, &str, Takes); 13] = [
    (Opt::Language, Some('l'), "language", Takes::Value),
    (Opt::Plain, Some('p'), "plain", Takes::Nothing),
    (Opt::Number, Some('n'), "number", Takes::Nothing),
    (Opt::LineRange, None, "line-range", Takes::Value),
    (Opt::Color, None, "color", Takes::Value),
    (Opt::Paging, None, "paging", Takes::Value),
    (Opt::Wrap, None, "wrap", Takes::Value),
    (Opt::Watch, Some('w'), "watch", Takes::MaybeValue),
    (Opt::Tree, Some('T'), "tree", Takes::MaybeValue),
    (Opt::Exec, Some('x'), "exec", Takes::Nothing),
    (Opt::ListLanguages, Some('L'), "list-languages", Takes::MaybeValue),
    (Opt::Version, None, "version", Takes::Nothing),
    (Opt::Help, Some('h'), "help", Takes::Nothing),
];

/// `args` is the argv after the program name; `watch_default` is what a
/// bare `-w` polls at. An option given twice takes its last value.
pub(crate) fn parse_argv(
    args: &[String],
    via_eat_flag: bool,
    watch_default: PollInterval,
) -> Result<Parsed, String> {
    if asks_for_help(args) {
        return Ok(Parsed::Help);
    }
    let mut cli = Cli::default();
    let mut rest = args;
    while let Some((arg, after)) = rest.split_first() {
        rest = after;
        if arg == "--" {
            cli.files.extend_from_slice(rest);
            break;
        } else if via_eat_flag && arg == "--eat" {
            // How `edit --eat` got here, not an option of eat's.
        } else if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            let Some(&(opt, _, _, takes)) = OPTIONS.iter().find(|o| o.2 == name) else {
                return Err(format!("unrecognized option '--{name}'"));
            };
            let shown = format!("--{name}");
            match value {
                Some(_) if takes == Takes::Nothing => {
                    return Err(format!("option '{shown}' takes no value"));
                }
                Some(value) => cli.set(opt, &shown, value)?,
                None => cli.set_from_next(opt, takes, &shown, &mut rest, watch_default)?,
            }
        } else if let Some(cluster) = arg.strip_prefix('-')
            && !cluster.is_empty()
        {
            if parse_cluster(&mut cli, cluster, &mut rest, watch_default)? {
                return Ok(Parsed::Help);
            }
        } else {
            cli.files.push(arg.clone());
        }
    }
    Ok(Parsed::Run(cli))
}

/// `-h` / `--help` anywhere before `--` wins over whatever else is wrong
/// with the line. Past it they belong to the paths or, with `-x`, the
/// command.
fn asks_for_help(args: &[String]) -> bool {
    args.iter().take_while(|a| *a != "--").any(|a| a == "-h" || a == "--help")
}

/// The letters after a single dash, `wT` or `nw2sT`. What follows an
/// option that takes a value is that value if all of it is one. For an
/// optional value it may also be just the front of it, and the letters go
/// on from there. Only the last option can take the next token. True if
/// one of the letters asked for help.
fn parse_cluster(
    cli: &mut Cli,
    cluster: &str,
    rest: &mut &[String],
    watch_default: PollInterval,
) -> Result<bool, String> {
    let mut letters = cluster;
    while let Some(c) = letters.chars().next() {
        letters = &letters[c.len_utf8()..];
        let Some(&(opt, _, _, takes)) = OPTIONS.iter().find(|o| o.1 == Some(c)) else {
            return Err(if cluster.chars().count() == 1 {
                format!("unrecognized option '-{c}'")
            } else {
                format!("unrecognized option '-{c}' in '-{cluster}'")
            });
        };
        if opt == Opt::Help {
            return Ok(true);
        }
        let shown = format!("-{c}");
        if let Some(value) = letters.strip_prefix('=') {
            if takes == Takes::Nothing {
                return Err(format!("option '{shown}' takes no value"));
            }
            cli.set(opt, &shown, value)?;
            return Ok(false);
        }
        match takes {
            Takes::Nothing => cli.switch(opt),
            _ if letters.is_empty() => {
                cli.set_from_next(opt, takes, &shown, rest, watch_default)?;
            }
            Takes::Value => {
                cli.set(opt, &shown, letters)?;
                return Ok(false);
            }
            Takes::MaybeValue => match attached_value_len(opt, letters) {
                0 => cli.set_default(opt, watch_default),
                n => {
                    cli.set(opt, &shown, &letters[..n])?;
                    letters = &letters[n..];
                }
            },
        }
    }
    Ok(false)
}

/// How much of `letters` is the value of the optional-value option before
/// it: all of it if it parses, else a leading number (with its unit, for a
/// duration), else none.
fn attached_value_len(opt: Opt, letters: &str) -> usize {
    if opt.accepts(letters) {
        return letters.len();
    }
    let number = |decimal: bool| {
        letters
            .find(|c: char| !(c.is_ascii_digit() || (decimal && c == '.')))
            .unwrap_or(letters.len())
    };
    match opt {
        Opt::Watch => match number(true) {
            0 => 0,
            n => {
                let unit = ["ms", "s", "m"].into_iter().find(|u| letters[n..].starts_with(u));
                n + unit.map_or(0, str::len)
            }
        },
        Opt::Tree => number(false),
        _ => 0,
    }
}

impl Opt {
    /// Whether `value` is one this optional-value option would take.
    fn accepts(self, value: &str) -> bool {
        match self {
            Opt::Watch => PollInterval::parse(value).is_ok(),
            Opt::Tree => TreeDepth::parse(value).is_ok(),
            Opt::ListLanguages => ListFormat::parse(value).is_ok(),
            _ => false,
        }
    }
}

impl Cli {
    fn switch(&mut self, opt: Opt) {
        match opt {
            Opt::Plain => self.plain = true,
            Opt::Number => self.number = true,
            Opt::Exec => self.exec = true,
            Opt::Version => self.version = true,
            _ => unreachable!("{opt:?} is not a switch"),
        }
    }

    fn set(&mut self, opt: Opt, shown: &str, value: &str) -> Result<(), String> {
        let bad = |e: String| format!("option '{shown}': {e}");
        match opt {
            Opt::Language => self.language = Some(value.to_string()),
            Opt::LineRange => self.line_range = Some(value.to_string()),
            Opt::Color => self.color = ColorMode::parse(value).map_err(bad)?,
            Opt::Paging => self.paging = PagingMode::parse(value).map_err(bad)?,
            Opt::Wrap => self.wrap = WrapMode::parse(value).map_err(bad)?,
            Opt::Watch => self.watch = Some(PollInterval::parse(value).map_err(bad)?),
            Opt::Tree => self.tree = Some(TreeDepth::parse(value).map_err(bad)?),
            Opt::ListLanguages => {
                self.list_languages = Some(ListFormat::parse(value).map_err(bad)?);
            }
            _ => unreachable!("{opt:?} takes no value"),
        }
        Ok(())
    }

    fn set_default(&mut self, opt: Opt, watch_default: PollInterval) {
        match opt {
            Opt::Watch => self.watch = Some(watch_default),
            Opt::Tree => self.tree = Some(TreeDepth::ALL),
            Opt::ListLanguages => self.list_languages = Some(ListFormat::Pretty),
            _ => unreachable!("{opt:?} has no default value"),
        }
    }

    /// An option with nothing attached: its value is the next token, if it
    /// needs one or the token is one.
    fn set_from_next(
        &mut self,
        opt: Opt,
        takes: Takes,
        shown: &str,
        rest: &mut &[String],
        watch_default: PollInterval,
    ) -> Result<(), String> {
        let next = rest.first();
        match (takes, next) {
            (Takes::Nothing, _) => self.switch(opt),
            (Takes::Value, None) => return Err(format!("option '{shown}' needs a value")),
            (Takes::MaybeValue, next) if !next.is_some_and(|n| opt.accepts(n)) => {
                self.set_default(opt, watch_default);
            }
            (_, Some(value)) => {
                self.set(opt, shown, value)?;
                *rest = &rest[1..];
            }
            (Takes::MaybeValue, None) => unreachable!("no token is not a value"),
        }
        Ok(())
    }
}

// pre-existing layout: `mod tests` sits in the middle of the file, with
// more pub items following. didn't trigger clippy when this was a standalone
// crate; after the absorption (0f0d8f7) it now lives as an inner module of
// edit and the lint fires. moving the test block to the bottom of the file
// would be a big mechanical churn; allow until that cleanup pass.
#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use std::time::Duration;

    use super::*;

    // shebang + content-sniff tests now live in `lsh_defs::detect::tests` --
    // the impls moved to the shared crate so both `eat` and `edit` consume the
    // same detection logic.

    // --- argv ---

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    const SECOND: PollInterval = PollInterval(PollInterval::DEFAULT);

    fn try_parse(parts: &[&str]) -> Result<Parsed, String> {
        parse_argv(&argv(parts), false, SECOND)
    }

    fn parse(parts: &[&str]) -> Cli {
        match try_parse(parts) {
            Ok(Parsed::Run(cli)) => cli,
            other => panic!("{parts:?}: {other:?}"),
        }
    }

    fn secs(n: u64) -> Option<PollInterval> {
        Some(PollInterval(Duration::from_secs(n)))
    }

    #[test]
    fn an_optional_value_is_the_next_token_only_when_it_parses() {
        let cases: [(&[&str], Cli); 11] = [
            (&["-L"], Cli { list_languages: Some(ListFormat::Pretty), ..Cli::default() }),
            (&["-L", "json"], Cli { list_languages: Some(ListFormat::Json), ..Cli::default() }),
            (&["-w"], Cli { watch: secs(1), ..Cli::default() }),
            (&["-w", "x.log"], Cli { watch: secs(1), files: argv(&["x.log"]), ..Cli::default() }),
            (
                &["--watch", "2s", "x.log"],
                Cli { watch: secs(2), files: argv(&["x.log"]), ..Cli::default() },
            ),
            (&["-w", "--", "2s"], Cli { watch: secs(1), files: argv(&["2s"]), ..Cli::default() }),
            (&["-w", "-n"], Cli { watch: secs(1), number: true, ..Cli::default() }),
            (
                &["-T", "src"],
                Cli { tree: Some(TreeDepth::ALL), files: argv(&["src"]), ..Cli::default() },
            ),
            (
                &["-T", "2", "src"],
                Cli { tree: Some(TreeDepth(2)), files: argv(&["src"]), ..Cli::default() },
            ),
            (&["--tree=3"], Cli { tree: Some(TreeDepth(3)), ..Cli::default() }),
            // twice, the last one counts.
            (&["-T", "-T2"], Cli { tree: Some(TreeDepth(2)), ..Cli::default() }),
        ];
        for (args, want) in cases {
            assert_eq!(parse(args), want, "{args:?}");
        }
        assert!(TreeDepth::parse("0").is_err());
        assert!(TreeDepth::parse("x").is_err());
    }

    #[test]
    fn options_take_an_attached_value() {
        for form in ["-w3s", "-w=3s", "--watch=3s"] {
            let cli = parse(&[form, "-x", "git", "diff"]);
            assert_eq!(cli.watch, secs(3), "{form}");
            assert_eq!(cli.files, argv(&["git", "diff"]), "{form}");
        }
        for form in ["-lrust", "-l=rust", "--language=rust"] {
            assert_eq!(parse(&[form, "a.txt"]).language.as_deref(), Some("rust"), "{form}");
        }
        for form in ["-Ljson", "-L=json", "--list-languages=json"] {
            assert_eq!(parse(&[form]).list_languages, Some(ListFormat::Json), "{form}");
        }
        let cli = parse(&["--color=never", "--paging=never", "--wrap=never", "--line-range=2:"]);
        assert_eq!(
            (cli.color, cli.paging, cli.wrap, cli.line_range.as_deref()),
            (ColorMode::Never, PagingMode::Never, WrapMode::Never, Some("2:"))
        );
        // the value is the option's to reject, never a fallback to the default.
        for form in ["-w=", "-w0", "-wjunk", "--watch=junk", "-L=junk", "--color=", "-T0"] {
            assert!(try_parse(&[form, "a.txt"]).is_err(), "{form}");
        }
        for form in ["-n=1", "--plain=1", "-nw=junk", "-l", "--color", "-q", "-nq", "--bogus"] {
            assert!(try_parse(&[form]).is_err(), "{form}");
        }
    }

    #[test]
    fn short_options_combine() {
        let all = Some(TreeDepth::ALL);
        let cases: [(&[&str], Cli); 11] = [
            (&["-wT"], Cli { watch: secs(1), tree: all, ..Cli::default() }),
            (&["-Tw"], Cli { watch: secs(1), tree: all, ..Cli::default() }),
            (&["-pn"], Cli { plain: true, number: true, ..Cli::default() }),
            (&["-nwT"], Cli { number: true, watch: secs(1), tree: all, ..Cli::default() }),
            (&["-w2sT"], Cli { watch: secs(2), tree: all, ..Cli::default() }),
            (&["-w2T3n"], {
                Cli { watch: secs(2), tree: Some(TreeDepth(3)), number: true, ..Cli::default() }
            }),
            (&["-w1mT"], Cli { watch: secs(60), tree: all, ..Cli::default() }),
            (&["-T2w"], Cli { watch: secs(1), tree: Some(TreeDepth(2)), ..Cli::default() }),
            (&["-Tall"], Cli { tree: all, ..Cli::default() }),
            // the last one still reads the next token, and only the last.
            (&["-Tw", "2s"], Cli { watch: secs(2), tree: all, ..Cli::default() }),
            (
                &["-wT", "2s"],
                Cli { watch: secs(1), tree: all, files: argv(&["2s"]), ..Cli::default() },
            ),
        ];
        for (args, want) in cases {
            assert_eq!(parse(args), want, "{args:?}");
        }
        // a required value takes the rest of the letters, whatever they are.
        assert_eq!(parse(&["-nlwT"]).language.as_deref(), Some("wT"));
        assert_eq!(try_parse(&["-nh"]), Ok(Parsed::Help));
    }

    #[test]
    fn the_help_lists_every_option() {
        for (_, short, long, takes) in OPTIONS {
            let line = HELP
                .lines()
                .find(|l| l.trim_start().starts_with('-') && l.contains(&format!("--{long}")))
                .unwrap_or_else(|| panic!("--{long} is not in the help"));
            if let Some(c) = short {
                assert!(line.trim_start().starts_with(&format!("-{c}, ")), "{line}");
            }
            let value = line.split(&format!("--{long}")).nth(1).unwrap();
            let shown = match value.strip_prefix(' ').and_then(|v| v.chars().next()) {
                Some('[') => Takes::MaybeValue,
                Some(c) if c.is_ascii_uppercase() => Takes::Value,
                _ => Takes::Nothing,
            };
            assert_eq!(shown, takes, "{line}");
        }
        assert!(HELP.lines().all(|l| l.len() <= 80));
    }

    #[test]
    fn help_only_before_the_separator() {
        assert_eq!(try_parse(&["a.txt", "--bogus", "--help"]), Ok(Parsed::Help));
        assert_eq!(try_parse(&["-x", "-h", "--", "ls"]), Ok(Parsed::Help));
        assert_eq!(parse(&["-x", "--", "ls", "--help"]).files, argv(&["ls", "--help"]));
        assert_eq!(parse(&["--", "-h"]).files, argv(&["-h"]));
        // a word, not an option.
        assert_eq!(parse(&["-x", "git", "help"]).files, argv(&["git", "help"]));
    }

    #[test]
    fn the_eat_flag_is_dropped_only_when_injected() {
        let with = |args: &[&str]| parse_argv(&argv(args), true, SECOND);
        let files = |files: &[&str]| Ok(Parsed::Run(Cli { files: argv(files), ..Cli::default() }));
        assert_eq!(with(&["--eat", "a.txt"]), files(&["a.txt"]));
        assert_eq!(with(&["--", "--eat"]), files(&["--eat"]));
        assert!(try_parse(&["--eat", "a.txt"]).is_err());
    }

    /// Every argv up to four tokens over the alphabet the parser can trip
    /// over, checked against the rules the matrix promises rather than
    /// against expected outputs.
    #[test]
    fn every_short_argv_parses_by_the_rules() {
        const ALPHABET: [&str; 8] = ["-w", "2s", "-x", "--", "a.txt", "-", "-n", "-nw"];
        let mut count = 0;
        let mut stack: Vec<Vec<&str>> = vec![vec![]];
        while let Some(seq) = stack.pop() {
            if seq.len() < 4 {
                for t in ALPHABET {
                    let mut next = seq.clone();
                    next.push(t);
                    stack.push(next);
                }
            }
            count += 1;
            let cli = parse(&seq);
            let sep = seq.iter().position(|t| *t == "--").unwrap_or(seq.len());
            let (before, after) = (&seq[..sep], seq.get(sep + 1..).unwrap_or(&[]));
            let is_watch = |t: &str| t == "-w" || t == "-nw";

            // flags are only flags before the separator.
            assert_eq!(cli.exec, before.contains(&"-x"), "{seq:?}");
            assert_eq!(cli.number, before.iter().any(|t| *t == "-n" || *t == "-nw"), "{seq:?}");

            // the last -w takes a duration right after it, else the default.
            let last_watch = before.iter().rposition(|t| is_watch(t));
            let want = last_watch.map(|i| if before.get(i + 1) == Some(&"2s") { 2 } else { 1 });
            assert_eq!(cli.watch, want.and_then(secs), "{seq:?}");

            // the positionals are what is left, in order: a bare dash among
            // them, and everything after the separator.
            let mut files: Vec<&str> = Vec::new();
            for (i, t) in before.iter().enumerate() {
                let is_value = *t == "2s" && i > 0 && is_watch(before[i - 1]);
                if !is_value && (*t == "-" || !t.starts_with('-')) {
                    files.push(t);
                }
            }
            files.extend(after);
            assert_eq!(cli.files, files, "{seq:?}");
        }
        assert_eq!(count, 1 + 8 + 64 + 512 + 4096);
    }

    // --- line range parsing ---

    #[test]
    fn line_range_parses() {
        for (text, start, end) in [
            ("5", Some(5), None),
            ("5:", Some(5), None),
            (":10", None, Some(10)),
            ("5:10", Some(5), Some(10)),
        ] {
            let r = parse_line_range(text).unwrap();
            assert_eq!((r.start, r.end), (start, end), "{text:?}");
        }
        assert!(parse_line_range("").is_err());
    }

    // --- color mode parsing ---

    #[test]
    fn color_mode_parsing() {
        assert_eq!(ColorMode::parse("auto").unwrap(), ColorMode::Auto);
        assert_eq!(ColorMode::parse("always").unwrap(), ColorMode::Always);
        assert_eq!(ColorMode::parse("never").unwrap(), ColorMode::Never);
    }

    #[test]
    fn color_mode_invalid() {
        assert!(ColorMode::parse("nope").is_err());
    }

    // --- NO_COLOR / FORCE_COLOR resolution ---

    fn rc(mode: ColorMode, tty: bool, force: Option<&str>, no: Option<&str>) -> bool {
        use std::ffi::OsStr;
        resolve_use_color_with_env(mode, tty, force.map(OsStr::new), no.map(OsStr::new))
    }

    #[test]
    fn cli_always_wins_over_everything() {
        assert!(rc(ColorMode::Always, false, None, Some("1")));
        assert!(rc(ColorMode::Always, false, Some("0"), Some("yes")));
    }

    #[test]
    fn cli_never_wins_over_everything() {
        assert!(!rc(ColorMode::Never, true, Some("1"), None));
        assert!(!rc(ColorMode::Never, true, None, None));
    }

    #[test]
    fn force_color_overrides_no_color_and_tty() {
        assert!(rc(ColorMode::Auto, false, Some("1"), Some("1")));
        assert!(rc(ColorMode::Auto, false, Some("3"), None));
        assert!(rc(ColorMode::Auto, false, Some("true"), None));
    }

    #[test]
    fn force_color_zero_or_empty_does_not_force() {
        assert!(!rc(ColorMode::Auto, false, Some("0"), None));
        assert!(!rc(ColorMode::Auto, false, Some(""), None));
    }

    #[test]
    fn no_color_disables_for_any_non_empty_value() {
        assert!(!rc(ColorMode::Auto, true, None, Some("1")));
        assert!(!rc(ColorMode::Auto, true, None, Some("yes")));
        assert!(!rc(ColorMode::Auto, true, None, Some("anything")));
    }

    #[test]
    fn no_color_empty_does_not_disable() {
        // per the spec, only non-empty values count.
        assert!(rc(ColorMode::Auto, true, None, Some("")));
    }

    #[test]
    fn auto_falls_back_to_tty_when_env_silent() {
        assert!(rc(ColorMode::Auto, true, None, None));
        assert!(!rc(ColorMode::Auto, false, None, None));
    }

    // --- paging mode parsing ---

    #[test]
    fn paging_mode_parsing() {
        assert_eq!(PagingMode::parse("auto").unwrap(), PagingMode::Auto);
        assert_eq!(PagingMode::parse("always").unwrap(), PagingMode::Always);
        assert_eq!(PagingMode::parse("never").unwrap(), PagingMode::Never);
    }

    // --- poll interval ---

    #[test]
    fn poll_interval_parsing() {
        let p = |s: &str| PollInterval::parse(s).map(|d| d.0);
        assert_eq!(p("250ms"), Ok(Duration::from_millis(250)));
        assert_eq!(p("2"), Ok(Duration::from_secs(2)));
        assert_eq!(p("2s"), Ok(Duration::from_secs(2)));
        assert_eq!(p("1.5s"), Ok(Duration::from_millis(1500)));
        assert_eq!(p("1m"), Ok(Duration::from_secs(60)));
        assert_eq!(p("30s"), Ok(Duration::from_secs(30)));
        // clamping at MIN
        assert_eq!(p("10ms"), Ok(PollInterval::MIN));
        assert_eq!(p("0.001s"), Ok(PollInterval::MIN));
    }

    #[test]
    fn poll_interval_rejections() {
        assert!(PollInterval::parse("").is_err());
        assert!(PollInterval::parse("abc").is_err());
        assert!(PollInterval::parse("10x").is_err());
        assert!(PollInterval::parse("-5s").is_err());
        assert!(PollInterval::parse("0").is_err());
        assert!(PollInterval::parse("0ms").is_err());
    }
}
