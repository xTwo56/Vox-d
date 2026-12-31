//! CLI policy. Results are always plain, including when stdout is a terminal.
use std::{
    env,
    ffi::OsString,
    fmt,
    io::{self, IsTerminal, Write},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Quiet,
    Normal,
    Verbose,
    Debug,
}

#[derive(Clone, Copy)]
pub struct Output {
    level: Level,
    color: bool,
}

impl Output {
    pub fn parse(args: impl Iterator<Item = OsString>) -> (Self, Result<Vec<OsString>, String>) {
        Self::parse_with(
            args,
            io::stderr().is_terminal(),
            env::var_os("NO_COLOR").is_some(),
        )
    }

    fn parse_with(
        mut args: impl Iterator<Item = OsString>,
        terminal: bool,
        mut no_color: bool,
    ) -> (Self, Result<Vec<OsString>, String>) {
        let mut remaining = Vec::new();
        let mut verbose = 0usize;
        let mut quiet = false;
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("-v" | "--verbose") => verbose += 1,
                Some(s) if s.starts_with("-vv") && s[1..].bytes().all(|b| b == b'v') => {
                    verbose += s.len() - 1
                }
                Some("-q" | "--quiet") => quiet = true,
                Some("--no-color") => no_color = true,
                _ if crate::takes_value(&arg) => {
                    remaining.push(arg);
                    // A path may literally be "-v". The command parser also
                    // needs the original next token to diagnose missing values.
                    if let Some(value) = args.next() {
                        // Even a missing-value error should honour --no-color.
                        no_color |= value == "--no-color";
                        remaining.push(value);
                    }
                }
                _ => remaining.push(arg),
            }
        }
        let level = match (quiet, verbose) {
            (true, _) => Level::Quiet,
            (_, 0) => Level::Normal,
            (_, 1) => Level::Verbose,
            _ => Level::Debug,
        };
        let output = Self {
            level,
            color: !no_color && terminal,
        };
        let result = if quiet && verbose > 0 {
            Err("--quiet conflicts with --verbose".into())
        } else if verbose > 2 {
            Err("--verbose may be specified at most twice (-vv)".into())
        } else {
            Ok(remaining)
        };
        (output, result)
    }

    pub fn enabled(self, level: Level) -> bool {
        self.level >= level
    }

    pub fn stdout(self) -> io::Stdout {
        io::stdout()
    }

    pub fn result(self, message: fmt::Arguments<'_>) -> Result<(), String> {
        self.stdout()
            .lock()
            .write_fmt(message)
            .map_err(|err| err.to_string())
    }

    pub fn diagnostic(self, level: Level, message: fmt::Arguments<'_>) {
        let _ = self.try_diagnostic(level, message);
    }

    pub fn try_diagnostic(self, level: Level, message: fmt::Arguments<'_>) -> Result<(), String> {
        if self.enabled(level) {
            self.write_line(io::stderr().lock(), level, message)
                .map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    fn write_line(
        self,
        mut sink: impl Write,
        level: Level,
        message: fmt::Arguments<'_>,
    ) -> io::Result<()> {
        let style = match level {
            Level::Quiet => "31",
            Level::Normal => "33",
            Level::Verbose => "36",
            Level::Debug => "2",
        };
        if self.color {
            writeln!(sink, "\x1b[{style}m{message}\x1b[0m")
        } else {
            writeln!(sink, "{message}")
        }
    }

    pub fn error(self, message: fmt::Arguments<'_>) {
        self.diagnostic(Level::Quiet, format_args!("voxd: {message}"));
    }

    #[cfg(target_os = "linux")]
    pub fn error_detail(self, error: &dyn std::error::Error) {
        self.diagnostic(Level::Verbose, format_args!("Cause: {error}"));
        if self.enabled(Level::Debug) {
            let mut source = error.source();
            while let Some(cause) = source {
                self.diagnostic(Level::Debug, format_args!("Caused by: {cause}"));
                source = cause.source();
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub fn report(self, kind: voxd::Diagnostic, message: fmt::Arguments<'_>) {
        self.diagnostic(Self::threshold(kind), message);
    }

    #[cfg(target_os = "linux")]
    pub fn daemon_report(self, kind: voxd::Diagnostic, message: fmt::Arguments<'_>) {
        let level = match kind {
            voxd::Diagnostic::Statistics => Level::Verbose,
            _ => Self::threshold(kind),
        };
        self.diagnostic(level, message);
    }

    #[cfg(target_os = "linux")]
    fn threshold(kind: voxd::Diagnostic) -> Level {
        use voxd::Diagnostic;
        match kind {
            Diagnostic::Lifecycle
            | Diagnostic::Warning
            | Diagnostic::InferenceFailure(_)
            | Diagnostic::Statistics => Level::Normal,
            Diagnostic::Progress => Level::Verbose,
            Diagnostic::Debug => Level::Debug,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_value_error_respects_colour_opt_out() {
        let args = ["--config", "--no-color"].map(OsString::from);
        let (output, remaining) = Output::parse_with(args.clone().into_iter(), true, false);
        assert!(!output.color);
        assert_eq!(remaining.unwrap(), args);
    }

    #[test]
    fn terminal_colour_requires_all_three_conditions() {
        for terminal in [false, true] {
            for env_disabled in [false, true] {
                for flag in [false, true] {
                    let args = flag.then(|| OsString::from("--no-color")).into_iter();
                    let (output, remaining) = Output::parse_with(args, terminal, env_disabled);
                    assert!(remaining.unwrap().is_empty());
                    let mut line = Vec::new();
                    output
                        .write_line(&mut line, Level::Normal, format_args!("test"))
                        .unwrap();
                    if terminal && !env_disabled && !flag {
                        assert_eq!(line, b"\x1b[33mtest\x1b[0m\n");
                    } else {
                        assert_eq!(line, b"test\n");
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn event_thresholds_preserve_requested_stats_unless_quiet() {
        use voxd::Diagnostic::*;
        for (level, expected) in [
            (Level::Quiet, [false, false, false, false]),
            (Level::Normal, [true, true, false, false]),
            (Level::Verbose, [true, true, true, false]),
            (Level::Debug, [true, true, true, true]),
        ] {
            let out = Output {
                level,
                color: false,
            };
            assert_eq!(
                [Warning, Statistics, Progress, Debug]
                    .map(|kind| out.enabled(Output::threshold(kind))),
                expected
            );
            assert!(out.enabled(Level::Quiet));
        }
    }
}
