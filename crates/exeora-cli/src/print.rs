//! Lines of a program that runs for long.
//!
//! `println!` ends the program when it cannot write, and the terminal of a
//! `connect` can be gone while it still has commands to end. Whatever prints
//! while it runs prints with these, and a line that nobody can see is lost.

use std::{fmt, io::Write};

pub(crate) fn line(mut to: impl Write, line: fmt::Arguments<'_>) {
    let _ = writeln!(to, "{line}");
}

/// Like `println!`, for as long as somebody can see it.
macro_rules! out {
    ($($line:tt)*) => {
        $crate::print::line(std::io::stdout(), format_args!($($line)*))
    };
}

/// Like `eprintln!`, for as long as somebody can see it.
macro_rules! err {
    ($($line:tt)*) => {
        $crate::print::line(std::io::stderr(), format_args!($($line)*))
    };
}

pub(crate) use {err, out};

#[cfg(test)]
mod tests {
    use std::io::{Error, Result, Write};

    struct Gone;
    impl Write for Gone {
        fn write(&mut self, _: &[u8]) -> Result<usize> {
            Err(Error::other("the terminal is gone"))
        }
        fn flush(&mut self) -> Result<()> {
            Err(Error::other("the terminal is gone"))
        }
    }

    #[test]
    fn a_line_that_nobody_can_see_is_lost_and_nothing_else() {
        super::line(Gone, format_args!("{}", 1));
        let mut seen = Vec::new();
        super::line(&mut seen, format_args!("{} {}", "a", 1));
        assert_eq!(seen, b"a 1\n");
    }
}
