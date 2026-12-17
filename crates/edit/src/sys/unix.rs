//! Unix-specific platform code. Unix is the only target, so this is not
//! behind a trait -- `sys` re-exports it directly.
//!
//! Two groups live here: terminal i/o (raw-mode toggle, sigwinch-driven
//! resize injection, the polling stdin reader, stdout writes) and the
//! filesystem / ICU helpers the editor needs.

use std::ffi::{c_char, c_int, c_void};
use std::fs::File;
use std::mem::{self, ManuallyDrop, MaybeUninit};
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::path::Path;
use std::ptr::{NonNull, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::{io, thread, time};

use crate::helpers::{CoordType, Size};

use stdext::arena::Arena;
use stdext::collections::{BString, BVec};

// --- terminal i/o -----------------------------------------------------

const KIBI: usize = 1024;
const GIBI: usize = 1024 * 1024 * 1024;

struct State {
    stdin: libc::c_int,
    stdin_flags: libc::c_int,
    stdout: libc::c_int,
    stdout_initial_termios: Option<libc::termios>,
    // Buffer for incomplete UTF-8 sequences (max 4 bytes needed)
    utf8_buf: [u8; 4],
    utf8_len: usize,
}

static mut STATE: State = State {
    stdin: libc::STDIN_FILENO,
    stdin_flags: 0,
    stdout: libc::STDOUT_FILENO,
    stdout_initial_termios: None,
    utf8_buf: [0; 4],
    utf8_len: 0,
};

/// A resize is waiting for [`take_resize`].
static RESIZE: AtomicBool = AtomicBool::new(false);
/// The self-pipe a resize wakes [`read_stdin`] through: read end, write end.
/// A flag alone misses a signal that lands after the check and before the
/// wait, which then sleeps until the next key.
static WAKE: [AtomicI32; 2] = [AtomicI32::new(-1), AtomicI32::new(-1)];

extern "C" fn sigwinch_handler(_: libc::c_int) {
    RESIZE.store(true, Ordering::Relaxed);
    let fd = WAKE[1].load(Ordering::Relaxed);
    if fd >= 0 {
        // A full pipe is already a pending wake.
        unsafe { libc::write(fd, [0u8].as_ptr().cast(), 1) };
    }
}

pub fn init() -> Deinit {
    Deinit
}

pub fn switch_modes() -> io::Result<()> {
    unsafe {
        // Reopen stdin if it's redirected (= piped input).
        if libc::isatty(STATE.stdin) == 0 {
            STATE.stdin = check_int_return(libc::open(c"/dev/tty".as_ptr(), libc::O_RDONLY))?;
        }

        // Store the stdin flags so we can more easily toggle `O_NONBLOCK` later on.
        STATE.stdin_flags = check_int_return(libc::fcntl(STATE.stdin, libc::F_GETFL))?;

        // Set RESIZE and wake the reader whenever we get a SIGWINCH.
        if WAKE[0].load(Ordering::Relaxed) < 0 {
            let mut fds = [0; 2];
            check_int_return(libc::pipe(fds.as_mut_ptr()))?;
            for fd in fds {
                libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            WAKE[0].store(fds[0], Ordering::Relaxed);
            WAKE[1].store(fds[1], Ordering::Relaxed);
        }
        let mut sigwinch_action: libc::sigaction = mem::zeroed();
        sigwinch_action.sa_sigaction = sigwinch_handler as *const () as libc::sighandler_t;
        check_int_return(libc::sigaction(libc::SIGWINCH, &sigwinch_action, null_mut()))?;

        // Get the original terminal modes so we can disable raw mode on exit.
        let mut termios = MaybeUninit::<libc::termios>::uninit();
        check_int_return(libc::tcgetattr(STATE.stdout, termios.as_mut_ptr()))?;
        let mut termios = termios.assume_init();
        STATE.stdout_initial_termios = Some(termios);

        termios.c_iflag &= !(
            // When neither IGNBRK...
            libc::IGNBRK
            // ...nor BRKINT are set, a BREAK reads as a null byte ('\0'), ...
            | libc::BRKINT
            // ...except when PARMRK is set, in which case it reads as the sequence \377 \0 \0.
            | libc::PARMRK
            // Disable input parity checking.
            | libc::INPCK
            // Disable stripping of eighth bit.
            | libc::ISTRIP
            // Disable mapping of NL to CR on input.
            | libc::INLCR
            // Disable ignoring CR on input.
            | libc::IGNCR
            // Disable mapping of CR to NL on input.
            | libc::ICRNL
            // Disable software flow control.
            | libc::IXON
        );
        // Disable output processing.
        termios.c_oflag &= !libc::OPOST;
        termios.c_cflag &= !(
            // Reset character size mask.
            libc::CSIZE
            // Disable parity generation.
            | libc::PARENB
        );
        // Set character size back to 8 bits.
        termios.c_cflag |= libc::CS8;
        termios.c_lflag &= !(
            // Disable signal generation (SIGINT, SIGTSTP, SIGQUIT).
            libc::ISIG
            // Disable canonical mode (line buffering).
            | libc::ICANON
            // Disable echoing of input characters.
            | libc::ECHO
            // Disable echoing of NL.
            | libc::ECHONL
            // Disable extended input processing (e.g. Ctrl-V).
            | libc::IEXTEN
        );

        // Set the terminal to raw mode.
        termios.c_lflag &= !(libc::ICANON | libc::ECHO);
        check_int_return(libc::tcsetattr(STATE.stdout, libc::TCSANOW, &termios))?;

        Ok(())
    }
}

pub struct Deinit;

impl Drop for Deinit {
    fn drop(&mut self) {
        unsafe {
            #[allow(static_mut_refs)]
            if let Some(termios) = STATE.stdout_initial_termios.take() {
                // Restore the original terminal modes.
                libc::tcsetattr(STATE.stdout, libc::TCSANOW, &termios);
            }
        }
    }
}

pub fn inject_window_size_into_stdin() {
    RESIZE.store(true, Ordering::Relaxed);
}

/// The window size, if it changed (or was asked for) since the last call.
/// [`read_stdin`] returns early when it does. The size arrives apart from the
/// input, never inside it, since a resize can land between the bytes of a
/// key: spliced in there, it broke the key and typed both into the document.
pub fn take_resize() -> Option<Size> {
    if !RESIZE.swap(false, Ordering::Relaxed) {
        return None;
    }
    let (w, h) = get_window_size();
    (w > 0 && h > 0)
        .then(|| Size { width: (w as CoordType).min(32767), height: (h as CoordType).min(32767) })
}

/// query the terminal's current size via TIOCGWINSZ. returns `(cols, rows)`.
/// retries briefly because some terminal emulators answer slowly on startup.
/// falls back to (80, 24) if the ioctl never succeeds.
pub fn get_window_size() -> (u16, u16) {
    let mut winsz: libc::winsize = unsafe { mem::zeroed() };

    for attempt in 1.. {
        let ret = unsafe { libc::ioctl(STATE.stdout, libc::TIOCGWINSZ, &raw mut winsz) };
        if ret == -1 || (winsz.ws_col != 0 && winsz.ws_row != 0) {
            break;
        }

        if attempt == 10 {
            winsz.ws_col = 80;
            winsz.ws_row = 24;
            break;
        }

        // Some terminals are bad emulators and don't report TIOCGWINSZ immediately.
        thread::sleep(time::Duration::from_millis(10 * attempt));
    }

    (winsz.ws_col, winsz.ws_row)
}

/// Reads from stdin.
///
/// Returns `None` if there was an error reading from stdin.
/// Returns `Some("")` if the given timeout was reached.
/// Otherwise, it returns the read, non-empty string.
pub fn read_stdin(arena: &Arena, mut timeout: time::Duration) -> Option<BString<'_>> {
    unsafe {
        if RESIZE.load(Ordering::Relaxed) {
            timeout = time::Duration::ZERO;
        }

        let read_poll = timeout != time::Duration::MAX;
        let mut buf = BVec::empty();

        // We don't know if the input is valid UTF8, so we first use a Vec and then
        // later turn it into UTF8 using `from_utf8_lossy_owned`.
        // It is important that we allocate the buffer with an explicit capacity,
        // because we later use `spare_capacity_mut` to access it.
        buf.reserve(arena, 4 * KIBI);

        // We got some leftover broken UTF8 from a previous read? Prepend it.
        if STATE.utf8_len != 0 {
            buf.extend_from_slice(arena, &STATE.utf8_buf[..STATE.utf8_len]);
            STATE.utf8_len = 0;
        }

        loop {
            // Always a poll, with the wake pipe beside stdin, even for an
            // unbounded wait: a resize must be able to end it.
            let beg = time::Instant::now();
            let wake = WAKE[0].load(Ordering::Relaxed);
            let mut pollfds = [
                libc::pollfd { fd: STATE.stdin, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 },
            ];
            let nfds = if wake >= 0 { 2 } else { 1 };
            let ret;
            #[cfg(target_os = "linux")]
            {
                let ts = libc::timespec {
                    tv_sec: timeout.as_secs() as libc::time_t,
                    tv_nsec: timeout.subsec_nanos() as libc::c_long,
                };
                let ts =
                    if timeout == time::Duration::MAX { std::ptr::null() } else { &raw const ts };
                ret = libc::ppoll(pollfds.as_mut_ptr(), nfds, ts, std::ptr::null());
            }
            #[cfg(not(target_os = "linux"))]
            {
                // Rounded up: a wake cut short of its deadline would be
                // spent polling again with nothing to do.
                let ms = if timeout == time::Duration::MAX {
                    -1
                } else {
                    timeout.as_nanos().div_ceil(1_000_000).min(libc::c_int::MAX as u128)
                        as libc::c_int
                };
                ret = libc::poll(pollfds.as_mut_ptr(), nfds, ms);
            }
            if ret < 0 {
                // EINTR (typically from SIGWINCH while polling) is not an
                // error -- treat it like a no-op tick. anything else is a
                // real failure and we surface it to the caller as EOF.
                if errno() != libc::EINTR {
                    return None;
                }
            }
            if pollfds[1].revents != 0 {
                let mut drain = [0u8; 64];
                while libc::read(wake, drain.as_mut_ptr().cast(), drain.len()) > 0 {}
            }
            if RESIZE.load(Ordering::Relaxed) {
                break; // so the caller can take the resize
            }
            if ret == 0 {
                break; // Timeout? We can stop reading.
            }
            if timeout != time::Duration::MAX {
                timeout = timeout.saturating_sub(beg.elapsed());
            }
            if pollfds[0].revents == 0 {
                continue;
            }

            // If we're asked for a non-blocking read we need
            // to manipulate `O_NONBLOCK` and vice versa.
            set_tty_nonblocking(read_poll);

            // Read from stdin.
            let spare = buf.spare_capacity_mut();
            let ret = libc::read(STATE.stdin, spare.as_mut_ptr().cast(), spare.len());
            if ret > 0 {
                buf.set_len(buf.len() + ret as usize);
                break;
            }
            if ret == 0 {
                return None; // EOF
            }
            if ret < 0 {
                match errno() {
                    libc::EINTR if RESIZE.load(Ordering::Relaxed) => break,
                    libc::EAGAIN if timeout == time::Duration::ZERO => break,
                    libc::EINTR | libc::EAGAIN => {}
                    _ => return None,
                }
            }
        }

        if !buf.is_empty() {
            // We only need to check the last 3 bytes for UTF-8 continuation bytes,
            // because we should be able to assume that any 4 byte sequence is complete.
            let lim = buf.len().saturating_sub(3);
            let mut off = buf.len() - 1;

            // Find the start of the last potentially incomplete UTF-8 sequence.
            while off > lim && buf[off] & 0b1100_0000 == 0b1000_0000 {
                off -= 1;
            }

            let seq_len = match buf[off] {
                b if b & 0b1000_0000 == 0 => 1,
                b if b & 0b1110_0000 == 0b1100_0000 => 2,
                b if b & 0b1111_0000 == 0b1110_0000 => 3,
                b if b & 0b1111_1000 == 0b1111_0000 => 4,
                // If the lead byte we found isn't actually one, we don't cache it.
                // `from_utf8_lossy_owned` will replace it with U+FFFD.
                _ => 0,
            };

            // Cache incomplete sequence if any.
            if off + seq_len > buf.len() {
                STATE.utf8_len = buf.len() - off;
                STATE.utf8_buf[..STATE.utf8_len].copy_from_slice(&buf[off..]);
                buf.truncate(off);
            }
        }

        Some(BString::from_utf8_lossy(arena, buf))
    }
}

pub fn write_stdout(text: &str) {
    if text.is_empty() {
        return;
    }

    // If we don't set the TTY to blocking mode,
    // the write will potentially fail with EAGAIN.
    set_tty_nonblocking(false);

    write_all(text.as_bytes(), |w| {
        let n = unsafe { libc::write(STATE.stdout, w.as_ptr().cast(), w.len()) };
        if n >= 0 { Ok(n as usize) } else { Err(errno()) }
    });
}

/// Hand `buf` to `write` until all of it is out, resuming after a short
/// write and retrying on EINTR. Any other error, or a write that takes
/// nothing, gives up.
fn write_all(buf: &[u8], mut write: impl FnMut(&[u8]) -> Result<usize, i32>) {
    let mut written = 0;
    while written < buf.len() {
        let rest = &buf[written..];
        match write(&rest[..rest.len().min(GIBI)]) {
            Ok(0) => return,
            Ok(n) => written += n,
            Err(libc::EINTR) => {}
            Err(_) => return,
        }
    }
}

/// Sets/Resets `O_NONBLOCK` on the TTY handle.
///
/// Note that setting this flag applies to both stdin and stdout, because the
/// TTY is a bidirectional device and both handles refer to the same thing.
fn set_tty_nonblocking(nonblock: bool) {
    unsafe {
        let is_nonblock = (STATE.stdin_flags & libc::O_NONBLOCK) != 0;
        if is_nonblock != nonblock {
            STATE.stdin_flags ^= libc::O_NONBLOCK;
            let _ = libc::fcntl(STATE.stdin, libc::F_SETFL, STATE.stdin_flags);
        }
    }
}

pub fn open_stdin_if_redirected() -> Option<File> {
    unsafe {
        // Did we reopen stdin during `init()`?
        if STATE.stdin != libc::STDIN_FILENO {
            Some(File::from_raw_fd(libc::STDIN_FILENO))
        } else {
            None
        }
    }
}

#[inline]
#[cold]
fn errno() -> c_int {
    // libc unfortunately doesn't export an alias for `errno` (WHY?).
    // As such we (ab)use the stdlib and use its internal errno implementation.
    //
    // Under `-O -Copt-level=s` the 1.87 compiler fails to fully inline and
    // remove the raw_os_error() call. This leaves us with the drop() call.
    // ManuallyDrop fixes that and results in a direct `std::sys::os::errno` call.
    ManuallyDrop::new(io::Error::last_os_error()).raw_os_error().unwrap_or(0)
}

// --- filesystem + icu -------------------------------------------------

#[derive(Clone, PartialEq, Eq)]
pub struct FileId {
    st_dev: libc::dev_t,
    st_ino: libc::ino_t,
}

/// Checks whether the current process has write permission on `path`.
///
/// Uses `access(2)` with `W_OK`, which follows symlinks and honours the
/// filesystem's ACLs. Returns `false` on any error (path missing, permission
/// denied, etc.) — callers should only invoke this for paths known to exist.
pub fn is_path_writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;

    let bytes = path.as_os_str().as_bytes();
    let Ok(c_path) = std::ffi::CString::new(bytes) else {
        return false;
    };
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
}

/// Returns a unique identifier for the given file by handle or path.
pub fn file_id(file: Option<&File>, path: &Path) -> io::Result<FileId> {
    let file = match file {
        Some(f) => f,
        None => &File::open(path)?,
    };

    unsafe {
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        check_int_return(libc::fstat(file.as_raw_fd(), stat.as_mut_ptr()))?;
        let stat = stat.assume_init();
        Ok(FileId { st_dev: stat.st_dev, st_ino: stat.st_ino })
    }
}

unsafe fn load_library(name: *const c_char) -> io::Result<NonNull<c_void>> {
    unsafe {
        NonNull::new(libc::dlopen(name, libc::RTLD_LAZY))
            .ok_or_else(|| from_raw_os_error(libc::ENOENT))
    }
}

/// Loads a function from a dynamic library.
///
/// # Safety
///
/// This function is highly unsafe as it requires you to know the exact type
/// of the function you're loading. No type checks whatsoever are performed.
//
// It'd be nice to constrain T to std::marker::FnPtr, but that's unstable.
pub unsafe fn get_proc_address<T>(handle: NonNull<c_void>, name: *const c_char) -> io::Result<T> {
    unsafe {
        let sym = libc::dlsym(handle.as_ptr(), name);
        if sym.is_null() {
            Err(from_raw_os_error(libc::ENOENT))
        } else {
            Ok(mem::transmute_copy(&sym))
        }
    }
}

pub struct LibIcu {
    pub libicuuc: NonNull<c_void>,
    pub libicui18n: NonNull<c_void>,
}

pub fn load_icu() -> io::Result<LibIcu> {
    const fn const_str_eq(a: &str, b: &str) -> bool {
        let a = a.as_bytes();
        let b = b.as_bytes();
        let mut i = 0;

        loop {
            if i >= a.len() || i >= b.len() {
                return a.len() == b.len();
            }
            if a[i] != b[i] {
                return false;
            }
            i += 1;
        }
    }

    const LIBICUUC: &str = concat!(env!("EDIT_CFG_ICUUC_SONAME"), "\0");
    const LIBICUI18N: &str = concat!(env!("EDIT_CFG_ICUI18N_SONAME"), "\0");

    if const { const_str_eq(LIBICUUC, LIBICUI18N) } {
        let icu = unsafe { load_library(LIBICUUC.as_ptr().cast())? };
        Ok(LibIcu { libicuuc: icu, libicui18n: icu })
    } else {
        let libicuuc = unsafe { load_library(LIBICUUC.as_ptr().cast())? };
        let libicui18n = unsafe { load_library(LIBICUI18N.as_ptr().cast())? };
        Ok(LibIcu { libicuuc, libicui18n })
    }
}

/// ICU, by default, adds the major version as a suffix to each exported symbol.
/// They also recommend to disable this for system-level installations (`runConfigureICU Linux --disable-renaming`),
/// but I found that many (most?) Linux distributions don't do this for some reason.
/// This function returns the suffix, if any.
#[cfg(edit_icu_renaming_auto_detect)]
pub fn icu_detect_renaming_suffix(arena: &Arena, handle: NonNull<c_void>) -> BString<'_> {
    unsafe {
        type T = *const c_void;

        let mut res = BString::empty();

        // Check if the ICU library is using unversioned symbols.
        // Return an empty suffix in that case.
        if get_proc_address::<T>(handle, c"u_errorName".as_ptr()).is_ok() {
            return res;
        }

        // In the versions (63-76) and distributions (Arch/Debian) I tested,
        // this symbol seems to be always present. This allows us to call `dladdr`.
        // It's the `UCaseMap::~UCaseMap()` destructor which for some reason isn't
        // in a namespace. Thank you ICU maintainers for this oversight.
        let proc = match get_proc_address::<T>(handle, c"_ZN8UCaseMapD1Ev".as_ptr()) {
            Ok(proc) => proc,
            Err(_) => return res,
        };

        // `dladdr` is specific to GNU's libc unfortunately.
        let mut info: libc::Dl_info = mem::zeroed();
        let ret = libc::dladdr(proc, &mut info);
        if ret == 0 {
            return res;
        }

        // The library path is in `info.dli_fname`.
        let path = match std::ffi::CStr::from_ptr(info.dli_fname).to_str() {
            Ok(name) => name,
            Err(_) => return res,
        };

        let path = match std::fs::read_link(path) {
            Ok(path) => path,
            Err(_) => path.into(),
        };

        // I'm going to assume it's something like "libicuuc.so.76.1".
        let path = path.into_os_string();
        let path = path.to_string_lossy();
        let suffix_start = match path.rfind(".so.") {
            Some(pos) => pos + 4,
            None => return res,
        };
        let version = &path[suffix_start..];
        let version_end = version.find('.').unwrap_or(version.len());
        let version = &version[..version_end];

        res.push(arena, '_');
        res.push_str(arena, version);
        res
    }
}

#[cfg(edit_icu_renaming_auto_detect)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn icu_add_renaming_suffix<'a, 'b, 'r>(
    arena: &'a Arena,
    name: *const c_char,
    suffix: &str,
) -> *const c_char
where
    'a: 'r,
    'b: 'r,
{
    if suffix.is_empty() {
        name
    } else {
        // SAFETY: In this particular case we know that the string
        // is valid UTF-8, because it comes from icu.rs.
        let name = unsafe { std::ffi::CStr::from_ptr(name) };
        let name = unsafe { name.to_str().unwrap_unchecked() };

        let mut res = BString::empty();
        res.reserve(arena, name.len() + suffix.len() + 1);
        res.push_str(arena, name);
        res.push_str(arena, suffix);
        res.push(arena, '\0');
        res.as_ptr() as *const c_char
    }
}

#[inline]
#[cold]
fn last_os_error() -> io::Error {
    io::Error::last_os_error()
}

#[inline]
#[cold]
fn from_raw_os_error(code: c_int) -> io::Error {
    io::Error::from_raw_os_error(code)
}

fn check_int_return(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 { Err(last_os_error()) } else { Ok(ret) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_write_resumes_where_it_stopped() {
        let mut out = Vec::new();
        let mut calls = 0;
        write_all(b"\x1b]52;c;aGVsbG8=\x1b\\", |w| {
            calls += 1;
            if calls == 2 {
                return Err(libc::EINTR);
            }
            let n = w.len().min(3);
            out.extend_from_slice(&w[..n]);
            Ok(n)
        });
        assert_eq!(out, b"\x1b]52;c;aGVsbG8=\x1b\\");
    }

    #[test]
    fn a_write_that_makes_no_progress_gives_up() {
        let mut calls = 0;
        write_all(b"frame", |_| {
            calls += 1;
            assert!(calls < 100, "spinning on a zero-byte write");
            Ok(0)
        });
    }
}
