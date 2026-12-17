//! Command-line surface: argument parsing, the quirks table, filename
//! vetting, and the help / version output.
//!
//! Split out from `main.rs` so the runtime concerns there (terminal
//! bootstrap, the event loop, draw dispatch) aren't interleaved with a
//! few hundred lines of argv handling. Nothing here touches the tui.

use std::collections::HashSet;
use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use edit::helpers::{CoordType, Point};

#[cfg(debug_assertions)]
use crate::devlog;
use crate::document;
#[cfg(debug_assertions)]
use crate::keybindings;

/// Toggleable behaviours. Parsed from `--quirks=a,b,c`.
///
/// Canonical spellings are positive (`color`, `animations`). Entries
/// marked `default` are on at startup and disabled with
/// `--quirks=-NAME`; entries without `default` are off until enabled
/// with `--quirks=NAME`. `polyflag::defaults` seeds the set from this
/// table so it doubles as schema and policy.
const KNOWN_QUIRKS: &[polyflag::KnownToken] = &[
    polyflag::token!(default "unicode"),
    polyflag::token!(default "color"; "colour"),
    polyflag::token!(default "animations"),
    polyflag::token!(default "safe-filenames"),
    polyflag::token!("create"; "allow-create", "allowcreate"),
];

/// What to open: a file, and optionally where to put the cursor. The cursor
/// lands on the top row of the viewport.
pub(crate) struct Launch {
    pub path: PathBuf,
    pub goto: Option<Point>,
}

/// The outcome of the command line: open something, or stop here with an
/// exit code (help, version, a usage error).
pub(crate) enum Parsed {
    Launch(Launch),
    Exit(ExitCode),
}

const USAGE_ERROR: u8 = 2;

fn usage_error(msg: impl std::fmt::Display) -> Parsed {
    eprintln!("edit: {msg}");
    Parsed::Exit(ExitCode::from(USAGE_ERROR))
}

pub(crate) fn parse_args() -> Parsed {
    // --help anywhere before `--` wins over everything else on the line.
    if env::args_os().skip(1).take_while(|a| a != "--").any(|a| a == "-h" || a == "--help") {
        print!("{}", help_text());
        return Parsed::Exit(ExitCode::SUCCESS);
    }

    let mut path: Option<PathBuf> = None;
    let mut accept_flags = true;
    let mut quirks = match env_quirks() {
        Ok(q) => q,
        Err(exit) => return exit,
    };
    let mut seen_quirks_flag = false;

    for arg in env::args_os().skip(1) {
        if accept_flags {
            if arg == "--" {
                accept_flags = false;
                continue;
            }
            if arg == "-v" || arg == "--version" {
                print_version();
                return Parsed::Exit(ExitCode::SUCCESS);
            }
            if arg == "-L" || arg == "--list-languages" {
                return Parsed::Exit(edit::langlist::list_languages(
                    edit::langlist::ListFormat::Pretty,
                ));
            }
            if let Some(value) = arg
                .to_str()
                .and_then(|s| s.strip_prefix("--list-languages=").or_else(|| s.strip_prefix("-L=")))
            {
                return match edit::langlist::ListFormat::parse(value) {
                    Ok(fmt) => Parsed::Exit(edit::langlist::list_languages(fmt)),
                    Err(e) => usage_error(e),
                };
            }
            if let Some(list) = arg.to_str().and_then(|s| s.strip_prefix("--quirks=")) {
                if seen_quirks_flag {
                    return usage_error("--quirks may only be passed once");
                }
                seen_quirks_flag = true;
                if let Err(e) =
                    polyflag::apply_with_callback(list, KNOWN_QUIRKS, &mut quirks, warn_deprecated)
                {
                    return usage_error(format_args!(
                        "unknown quirk {:?}\nknown quirks: {}",
                        e.0,
                        known_quirks_for_help(),
                    ));
                }
                continue;
            }
            #[cfg(debug_assertions)]
            if let Some(p) = arg.to_str().and_then(|s| s.strip_prefix("--logfile=")) {
                if let Err(e) = devlog::open(Path::new(p)) {
                    eprintln!("edit: failed to open logfile: {e}");
                }
                continue;
            }
            #[cfg(debug_assertions)]
            if arg == "--force-reset-config" {
                if let Err(e) = keybindings::force_reset() {
                    eprintln!("edit: failed to reset config: {e:?}");
                    return Parsed::Exit(ExitCode::FAILURE);
                }
                eprintln!("edit: config reset");
                continue;
            }

            // Unknown flag: anything starting with `-` that survived the
            // checks above. Refuse rather than silently treating it as a
            // path. Use `--` to open files whose names start with `-`.
            if arg.to_str().is_some_and(|s| s.starts_with('-') && s != "-") {
                let arg = arg.to_string_lossy();
                return usage_error(format_args!(
                    "unknown option {arg:?}\n\
                     try 'edit --help', or 'edit --quirks=-safe-filenames -- {arg}' to open a \
                     file with that name"
                ));
            }
        }

        if path.is_some() {
            return usage_error("only one file argument is supported");
        }
        path = Some(PathBuf::from(&arg));
    }

    let Some(raw) = path else {
        eprint!("{}", help_text());
        return Parsed::Exit(ExitCode::from(USAGE_ERROR));
    };

    // A path that exists is taken as it stands: a file named `x:5` is not
    // `x` at line 5. A dangling symlink exists too.
    let exists =
        !matches!(raw.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    let (path, goto) = if exists {
        (raw, None)
    } else {
        let (p, goto) = parse_filename_goto(&raw);
        (p.to_path_buf(), goto)
    };
    launch(&quirks, Launch { path, goto })
}

/// The editor as reached from eat's viewer: no command line of its own, so
/// only `EDIT_QUIRKS` and the defaults apply. The path is the one eat had
/// open, taken literally. Its name is not vetted: the check guards against
/// a surprising name typed on a command line, and this file is already open.
pub(crate) fn handoff(path: PathBuf, goto: Point) -> Parsed {
    match env_quirks() {
        Ok(mut quirks) => {
            quirks.remove("safe-filenames");
            launch(&quirks, Launch { path, goto: Some(goto) })
        }
        Err(exit) => exit,
    }
}

fn warn_deprecated(spelling: &str, canonical: &'static str) {
    eprintln!("edit: warning: --quirks={spelling} is deprecated, use {canonical}");
}

/// The defaults with `EDIT_QUIRKS` layered on, before any cli flag, so a
/// `--quirks=-name` override can negate an env-provided default.
fn env_quirks() -> Result<HashSet<&'static str>, Parsed> {
    debug_assert!(check_quirks_table(), "KNOWN_QUIRKS has duplicate or empty spelling");
    let mut quirks = polyflag::defaults(KNOWN_QUIRKS);
    if let Err(e) = polyflag::apply_env_for_flag_with_callback(
        "edit",
        "quirks",
        KNOWN_QUIRKS,
        &mut quirks,
        warn_deprecated,
    ) {
        return Err(usage_error(format_args!(
            "{} contains unknown quirk {:?}\nknown quirks: {}",
            polyflag::env_var_name("edit", "quirks"),
            e.0,
            known_quirks_for_help(),
        )));
    }
    Ok(quirks)
}

/// Apply `quirks` to the global rendering state and vet the path against
/// them. NO_COLOR (per https://no-color.org) is honoured the same way as
/// `--quirks=-color`.
fn launch(quirks: &HashSet<&'static str>, launch: Launch) -> Parsed {
    edit::glyphs::set_ascii_only(!quirks.contains("unicode"));
    edit::glyphs::set_no_color(!quirks.contains("color") || edit::glyphs::env_disables_color());
    edit::glyphs::set_no_animations(!quirks.contains("animations"));
    document::set_allow_create(quirks.contains("create"));

    let path = &launch.path;
    // A path that can't be looked up (permissions, a symlink loop) is that
    // error, not a missing file.
    let exists = match path.try_exists() {
        Ok(exists) => exists,
        Err(e) => {
            eprintln!("edit: {}: {e}", path.display());
            return Parsed::Exit(ExitCode::FAILURE);
        }
    };
    if path.is_dir() {
        eprintln!("edit: {}: Is a directory", path.display());
        return Parsed::Exit(ExitCode::FAILURE);
    }
    // Refuse weird filenames (see [`is_safe_filename`]). Catches creation of
    // new files with surprising names and rare-but-real existing files with
    // weird names (e.g. left behind by a buggy tool).
    let name = path.file_name().map(|s| s.to_string_lossy()).unwrap_or_default();
    if quirks.contains("safe-filenames") && !is_safe_filename(&name) {
        eprintln!("edit: refusing filename {name:?}\npass `--quirks=-safe-filenames` to allow");
        return Parsed::Exit(ExitCode::FAILURE);
    }
    // edit never creates directories regardless of this quirk.
    if !quirks.contains("create") && !exists {
        eprintln!(
            "edit: refusing to create new file: {}\npass `--quirks=create` to allow",
            path.display()
        );
        return Parsed::Exit(ExitCode::FAILURE);
    }
    Parsed::Launch(launch)
}

/// Parse a filename like `foo.txt:123:45` into `(foo.txt, Some(Point { y: 122, x: 44 }))`.
fn parse_filename_goto(path: &Path) -> (&Path, Option<Point>) {
    fn parse(s: &[u8]) -> Option<CoordType> {
        if s.is_empty() {
            return None;
        }

        let mut num: CoordType = 0;
        for &b in s {
            if !b.is_ascii_digit() {
                return None;
            }
            let digit = (b - b'0') as CoordType;
            num = num.checked_mul(10)?.checked_add(digit)?;
        }
        Some(num)
    }

    fn find_colon_rev(bytes: &[u8], offset: usize) -> Option<usize> {
        (0..offset.min(bytes.len())).rev().find(|&i| bytes[i] == b':')
    }

    let bytes = path.as_os_str().as_encoded_bytes();
    let colend = match find_colon_rev(bytes, bytes.len()) {
        Some(colend) if colend > 0 => colend,
        _ => return (path, None),
    };

    let last = match parse(&bytes[colend + 1..]) {
        Some(last) => last,
        None => return (path, None),
    };
    let last = (last - 1).max(0);
    let mut len = colend;
    let mut goto = Point { x: 0, y: last };

    if let Some(colbeg) = find_colon_rev(bytes, colend)
        && colbeg != 0
        && let Some(first) = parse(&bytes[colbeg + 1..colend])
    {
        let first = (first - 1).max(0);
        len = colbeg;
        goto = Point { x: last, y: first };
    }

    let path = &bytes[..len];
    let path = unsafe { OsStr::from_encoded_bytes_unchecked(path) };
    let path = Path::new(path);
    (path, Some(goto))
}

/// Safe-filename gate. A filename must:
/// - be non-empty.
/// - not be `.` or `..` (those name directories, not files).
/// - have at most one leading dot (`.gitignore` ok, `..tilde` not).
/// - not start with `-` (would be confused with a cli flag downstream).
/// - contain at least one ASCII letter (`123` is weird).
/// - be ASCII only (no unicode -- emoji, accented chars, CJK are weird).
/// - have a stem from `[A-Za-z0-9_+-]` and only alphanumeric extension
///   parts. Splitting on `.` after stripping any single leading dot:
///   the first segment is the stem; the rest are extensions and must be
///   plain alphanumerics (so `foo.tar.gz` is fine, `foo.b-c~d` is not).
///
/// Disable with `--quirks=-safe-filenames`.
fn is_safe_filename(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.starts_with('-') {
        return false;
    }
    if name.starts_with("..") {
        return false;
    }
    if !name.bytes().any(|b| b.is_ascii_alphabetic()) {
        return false;
    }

    let body = name.strip_prefix('.').unwrap_or(name);
    let mut parts = body.split('.');
    let Some(stem) = parts.next() else {
        return false;
    };
    if stem.is_empty()
        || !stem.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+'))
    {
        return false;
    }
    parts.all(|ext| !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Render a comma-separated list of accepted quirk spellings for use in
/// error messages. Canonicals are listed with any non-`Hidden` aliases
/// shown parenthetically -- `--quirks=` accepts both forms.
fn known_quirks_for_help() -> String {
    use polyflag::AliasStatus;
    let mut out = String::new();
    for kt in KNOWN_QUIRKS {
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(kt.canonical);
        let mut first_alt = true;
        for alias in kt.aliases {
            if matches!(alias.status, AliasStatus::Alternative | AliasStatus::Deprecated) {
                out.push_str(if first_alt { " (" } else { ", " });
                out.push_str(alias.spelling);
                first_alt = false;
            }
        }
        if !first_alt {
            out.push(')');
        }
    }
    out
}

/// Wrap [`polyflag::check_known`] so the call site is one line. Returns
/// `true` if the table is well-formed; in debug builds a malformed table
/// panics inside `check_known` before we ever return.
fn check_quirks_table() -> bool {
    polyflag::check_known(KNOWN_QUIRKS);
    true
}

fn help_text() -> String {
    let help = String::from(concat!(
        "Usage: edit [OPTIONS] [--] FILE[:LINE[:COLUMN]]\n",
        "Options:\n",
        "    --eat            Act as eat: read stdin if piped, or files from\n",
        "                     arguments, and page through them.\n",
        "                     Equivalent to running the eat binary directly.\n",
        "    -h, --help       Print this help message\n",
        "    -v, --version    Print the version number\n",
        "    -L, --list-languages[=FORMAT]\n",
        "                     Print known syntax-highlighting languages and exit.\n",
        "                     FORMAT is pretty (default), plain, or json.\n",
        "                     Use --list-languages=FORMAT or -L=FORMAT to pick.\n",
        "    --               End of options. Subsequent arguments are treated as\n",
        "                     file names even if they start with `-`.\n",
        "                     Example: `edit --quirks=-safe-filenames -- --version`\n",
        "                     opens a file called `--version` (the name needs the quirk).\n",
        "    --quirks=LIST    Comma-separated toggles. `NAME` enables, `-NAME` disables.\n",
        "                     Defaults shown in [brackets]. Known quirks:\n",
        "                       [on]  unicode        -- render UI with unicode glyphs\n",
        "                                              (box-drawing etc). disable for\n",
        "                                              ASCII-only output.\n",
        "                       [on]  color          -- emit SGR colour. disable to drop\n",
        "                                              colour while keeping attributes.\n",
        "                                              alias: colour\n",
        "                       [on]  animations     -- cursor / scroll / floater motion.\n",
        "                                              logic stays instant when disabled;\n",
        "                                              only visible interpolation is\n",
        "                                              suppressed.\n",
        "                       [on]  safe-filenames -- refuse weird filenames. names\n",
        "                                              must be ASCII-only, contain a\n",
        "                                              letter, not start with `-`, have\n",
        "                                              at most one leading dot, not be\n",
        "                                              `.` or `..`; stem is [A-Za-z0-9_+-],\n",
        "                                              extension(s) alphanumeric only.\n",
        "                                              disable to permit weird names.\n",
        "                       [off] create         -- allow creating new files. without\n",
        "                                              this, edit refuses to open / save a\n",
        "                                              missing path. edit never creates\n",
        "                                              directories regardless.\n",
        "                                              aliases: allow-create, allowcreate\n",
        "\n",
        "Arguments:\n",
        "    FILE[:LINE[:COLUMN]]    The file to open, optionally with line and column (e.g., foo.txt:123:45)\n",
        "\n",
        "Environment:\n",
        "    EDIT_QUIRKS    Comma-separated quirks applied before any --quirks flag.\n",
        "                   Use --quirks=-NAME to negate an entry from EDIT_QUIRKS.\n",
    ));
    #[cfg(debug_assertions)]
    let help = help
        + concat!(
            "\nDebug-build options:\n",
            "    --logfile=PATH          Log inputs + buffer state as JSONL\n",
            "    --force-reset-config    Wipe config dir and rewrite defaults, then continue\n",
        );
    help
}

fn print_version() {
    println!("edit {}", version::version!());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_last_numbers() {
        fn parse(s: &str) -> (&str, Option<Point>) {
            let (p, g) = parse_filename_goto(Path::new(s));
            (p.to_str().unwrap(), g)
        }

        assert_eq!(parse("123"), ("123", None));
        assert_eq!(parse("abc"), ("abc", None));
        assert_eq!(parse(":123"), (":123", None));
        assert_eq!(parse("abc:123"), ("abc", Some(Point { x: 0, y: 122 })));
        assert_eq!(parse("45:123"), ("45", Some(Point { x: 0, y: 122 })));
        assert_eq!(parse(":45:123"), (":45", Some(Point { x: 0, y: 122 })));
        assert_eq!(parse("abc:45:123"), ("abc", Some(Point { x: 122, y: 44 })));
        assert_eq!(parse("abc:def:123"), ("abc:def", Some(Point { x: 0, y: 122 })));
        assert_eq!(parse("1:2:3"), ("1", Some(Point { x: 2, y: 1 })));
        assert_eq!(parse("::3"), (":", Some(Point { x: 0, y: 2 })));
        assert_eq!(parse("1::3"), ("1:", Some(Point { x: 0, y: 2 })));
        assert_eq!(parse(""), ("", None));
        assert_eq!(parse(":"), (":", None));
        assert_eq!(parse("::"), ("::", None));
        assert_eq!(parse("a:1"), ("a", Some(Point { x: 0, y: 0 })));
        assert_eq!(parse("1:a"), ("1:a", None));
        assert_eq!(parse("file.txt:10"), ("file.txt", Some(Point { x: 0, y: 9 })));
        assert_eq!(parse("file.txt:10:5"), ("file.txt", Some(Point { x: 4, y: 9 })));
    }

    #[test]
    fn safe_filenames_accepted() {
        for name in [
            "foo",
            "foo.txt",
            "Foo_Bar.tar.gz",
            "_underscore",
            "v2",
            "1.txt",
            "foo+bar.tar.gz",
            "my-file_v2.tar.gz",
            ".gitignore",
            ".env.local",
        ] {
            assert!(is_safe_filename(name), "expected {name:?} to be safe");
        }
    }

    #[test]
    fn unsafe_filenames_rejected() {
        for name in [
            "",
            ".",
            "..",
            "...foo",
            "..tilde",
            "tilde~mid",
            "trailing~",
            "foo.b-c_d",
            "foo..txt",
            "-leading-dash.txt",
            "--double-dash",
            "with space.txt",
            "a/b",
            "a\\b",
            "foo:bar",
            "foo\"bar",
            "foo|bar",
            "foo$bar",
            "foo#bar",
            "foo,bar",
            "foo(bar)",
            "key=value.conf",
            "user@host.txt",
            "0123",
            "42",
            "h\u{e9}llo.txt",                   // hello with an acute e
            "r\u{e9}sum\u{e9}.pdf",             // resume with acutes
            "\u{444}\u{430}\u{439}\u{43b}.txt", // cyrillic
            "\u{4f60}\u{597d}.md",              // cjk
            "rocket\u{1f680}.txt",              // emoji
            "\u{1f480}",                        // emoji
            "newline\n",
        ] {
            assert!(!is_safe_filename(name), "expected {name:?} to be unsafe");
        }
    }
}
