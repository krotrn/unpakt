//! The only place that writes to standard output and standard error.
//!
//! `println!` and `eprintln!` panic when the reader is gone (`unpakt list |
//! head -1`), which must never stop an install half-way. Here a failed write is
//! remembered instead: the command finishes its work, a closed pipe stays
//! silent, and `main` reports any other failure, such as a full disk.

use std::fmt::Arguments;
use std::io::{self, ErrorKind, Write};
use std::sync::OnceLock;

/// Why standard output stopped taking text, once it has.
static STDOUT_FAILURE: OnceLock<io::Error> = OnceLock::new();

/// Prints a line to standard output, like `println!`.
macro_rules! say {
    ($($arg:tt)*) => { $crate::console::out(format_args!("{}\n", format_args!($($arg)*))) };
}

/// Prints a line to standard error, like `eprintln!`.
macro_rules! note {
    ($($arg:tt)*) => { $crate::console::err(format_args!("{}\n", format_args!($($arg)*))) };
}

pub(crate) use {note, say};

/// Writes `text` to standard output, unless an earlier write failed.
pub fn out(text: Arguments) {
    if stdout_lost() {
        return;
    }
    let mut stdout = io::stdout().lock();
    if let Err(e) = stdout.write_fmt(text).and_then(|()| stdout.flush()) {
        let _ = STDOUT_FAILURE.set(e);
    }
}

/// Writes `text` to standard error. There is nowhere left to report a failure.
pub fn err(text: Arguments) {
    let _ = ask(text);
}

/// Writes a question to standard error. After an error it was not seen, so no
/// answer to it may be read.
pub fn ask(question: Arguments) -> io::Result<()> {
    io::stderr().lock().write_fmt(question)
}

/// Whether some of the output so far could not be written.
pub fn stdout_lost() -> bool {
    STDOUT_FAILURE.get().is_some()
}

/// The failure to report for standard output. A reader that closed the pipe
/// has seen all it wanted, so that is none.
pub fn stdout_error() -> Option<&'static io::Error> {
    STDOUT_FAILURE
        .get()
        .filter(|e| e.kind() != ErrorKind::BrokenPipe)
}
