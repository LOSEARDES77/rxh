//! `print!`, `println!` and `eprintln!` of this crate. Those of the standard
//! library panic when nobody reads the output any more, as in
//! `rxh status | head -1`. These drop what cannot be written, so the command
//! still finishes what it was doing.

use std::fmt::Arguments;
use std::io::{self, Write};
use std::sync::OnceLock;

/// Why standard output stopped taking data.
static FAILURE: OnceLock<io::Error> = OnceLock::new();

/// Writes to standard output, unless an earlier write failed.
pub(crate) fn write_stdout(text: Arguments<'_>) {
    if is_closed() {
        return;
    }
    let mut stdout = io::stdout().lock();
    if let Err(err) = stdout.write_fmt(text).and_then(|()| stdout.flush()) {
        let _ = FAILURE.set(err);
    }
}

/// Writes to standard error. There is nowhere to report a failure.
pub(crate) fn write_stderr(text: Arguments<'_>) {
    let _ = io::stderr().lock().write_fmt(text);
}

/// Whether standard output takes no more data: a command that prints until
/// interrupted ends then.
pub(crate) fn is_closed() -> bool {
    FAILURE.get().is_some()
}

/// Fails if part of the output is lost, other than to a reader that had
/// enough of it.
pub(crate) fn finish() -> Result<(), String> {
    match FAILURE.get() {
        Some(err) if err.kind() != io::ErrorKind::BrokenPipe => {
            Err(format!("cannot write the output: {err}"))
        }
        Some(_) | None => Ok(()),
    }
}

macro_rules! print {
    ($($arg:tt)*) => { $crate::output::write_stdout(format_args!($($arg)*)) };
}

macro_rules! println {
    () => { $crate::output::write_stdout(format_args!("\n")) };
    ($($arg:tt)*) => {
        $crate::output::write_stdout(format_args!("{}\n", format_args!($($arg)*)))
    };
}

macro_rules! eprintln {
    () => { $crate::output::write_stderr(format_args!("\n")) };
    ($($arg:tt)*) => {
        $crate::output::write_stderr(format_args!("{}\n", format_args!($($arg)*)))
    };
}
