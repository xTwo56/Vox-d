//! Foreground audio commands. The daemon uses its existing diagnostic sink.
use crate::{
    config::Asr,
    output::{Level, Output},
};
use std::{
    io::{self, IsTerminal, Write},
    path::Path,
    sync::mpsc::{SyncSender, sync_channel},
    thread,
    time::{Duration, Instant},
};
use voxd::asr::{Transcript, worker::TranscriptSink};

fn clock(time: Duration) -> String {
    let seconds = time.as_secs();
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

pub struct Listen {
    timestamps: bool,
}

impl Listen {
    pub fn new(output: Output) -> Self {
        Self::for_stream(output, output.stdout().is_terminal())
    }

    fn for_stream(output: Output, terminal: bool) -> Self {
        Self {
            timestamps: output.enabled(Level::Normal) && terminal,
        }
    }

    pub fn line(&self, start: Duration, text: &str) -> io::Result<()> {
        self.write(io::stdout().lock(), start, text)
    }

    fn write(&self, mut out: impl Write, start: Duration, text: &str) -> io::Result<()> {
        if self.timestamps {
            write!(out, "[{}.{:03}] ", clock(start), start.subsec_millis())?;
        }
        writeln!(out, "{text}")?;
        out.flush()
    }
}

impl TranscriptSink for Listen {
    fn deliver(&mut self, _: u64, t: &Transcript) -> io::Result<()> {
        // Serialize complete terminal records with stderr diagnostics. A pipe
        // can apply backpressure without ever holding the diagnostics lock.
        let _guard = (self.timestamps && io::stderr().is_terminal()).then(|| io::stderr().lock());
        self.line(t.start, &t.text)
    }
}

pub fn summary(input: &Path, asr: &Asr, t: &Transcript, debug: bool) -> String {
    use std::fmt::Write;
    let duration = t.end.saturating_sub(t.start).as_secs_f64();
    let inference = if t.language.is_none() {
        "skipped (digital silence)".into()
    } else {
        format!("{:.3} s", t.inference.as_secs_f64())
    };
    let mut message = format!(
        "Input      {}\nModel      {}\nLanguage   {}\nDuration   {duration:.3} s\nInference  {inference}",
        input.display(),
        asr.model.display(),
        t.language.unwrap_or("unavailable")
    );
    if debug {
        let _ = write!(
            message,
            "\nDecoder    {}\nAudio      {} Hz mono",
            asr.decoding,
            voxd::SAMPLE_RATE
        );
        if duration > 0.0 && t.language.is_some() {
            let _ = write!(
                message,
                "\nReal-time factor  {:.3}",
                t.inference.as_secs_f64() / duration
            );
        }
    }
    message
}

pub const REFRESH: Duration = Duration::from_millis(200);

pub struct Reading {
    pub elapsed: Duration,
    pub speech: bool,
    pub rms: Option<f64>,
    pub queued: u64,
    pub dropped: u64,
    pub gaps: u64,
    pub discontinuities: u64,
    pub chunks: u64,
    pub pts: Option<Duration>,
}

pub fn meter(rms: Option<f64>) -> String {
    let Some(value) = rms.filter(|v| v.is_finite() && *v >= 0.0) else {
        return "RMS unavailable".into();
    };
    if value == 0.0 {
        return "[----------] -inf dBFS".into();
    }
    let db = 20.0 * value.log10();
    let bars = ((db + 60.0) / 6.0).round().clamp(0.0, 10.0) as usize;
    format!(
        "[{}{}] {db:.1} dBFS",
        "#".repeat(bars),
        "-".repeat(10 - bars)
    )
}

impl Reading {
    fn line(&self, output: Output) -> String {
        use std::fmt::Write;
        let activity = if self.speech { "speech" } else { "no speech" };
        let mut line = format!("{}  {activity:<9}", clock(self.elapsed));
        if output.enabled(Level::Verbose) {
            let _ = write!(line, "  {}", meter(self.rms));
        }
        if output.enabled(Level::Debug) {
            let pts = self
                .pts
                .map_or("n/a".into(), |pts| format!("{}ms", pts.as_millis()));
            let _ = write!(
                line,
                "  q={} drop={} gap={} discont={} chunks={} pts={pts}",
                self.queued, self.dropped, self.gaps, self.discontinuities, self.chunks
            );
        }
        line
    }
}

// Only ASCII status text is drawn. Leave the last cell free to avoid wrapping.
fn columns() -> usize {
    use nix::libc;
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ fills the supplied writable winsize synchronously.
    unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut size) };
    if size.ws_col == 0 {
        80
    } else {
        size.ws_col.into()
    }
}

struct Line<W: Write> {
    writer: W,
    width: usize,
    last: Option<Instant>,
}

impl<W: Write> Line<W> {
    fn draw(&mut self, now: Instant, text: &str, columns: usize) -> io::Result<()> {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < REFRESH)
        {
            return Ok(());
        }
        let available = columns.saturating_sub(1);
        let text = &text[..text.len().min(available)];
        self.width = self.width.max(text.len()).min(available);
        write!(self.writer, "\r{text:<width$}", width = self.width)?;
        self.writer.flush()?;
        self.last = Some(now);
        Ok(())
    }
}

impl<W: Write> Drop for Line<W> {
    fn drop(&mut self) {
        if self.width > 0 {
            let _ = write!(self.writer, "\r{:width$}\r", "", width = self.width);
            let _ = self.writer.flush();
        }
    }
}

pub struct Status {
    sender: Option<SyncSender<Reading>>,
    renderer: Option<thread::JoinHandle<()>>,
}

impl Status {
    fn enabled(output: Output, terminal: bool, dumb: bool) -> bool {
        output.enabled(Level::Normal) && terminal && !dumb
    }

    pub fn start(output: Output) -> Result<Option<Self>, String> {
        if !Self::enabled(
            output,
            io::stderr().is_terminal(),
            std::env::var_os("TERM").is_some_and(|v| v == "dumb"),
        ) {
            return Ok(None);
        }
        let (sender, receiver) = sync_channel::<Reading>(1);
        let renderer = thread::Builder::new()
            .name("voxd-status".into())
            .spawn(move || {
                let mut line = Line {
                    writer: io::stderr(),
                    width: 0,
                    last: None,
                };
                for reading in receiver {
                    if line
                        .draw(Instant::now(), &reading.line(output), columns())
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|err| format!("start capture status: {err}"))?;
        Ok(Some(Self {
            sender: Some(sender),
            renderer: Some(renderer),
        }))
    }

    pub fn update(&self, reading: Reading) {
        if let Some(sender) = &self.sender {
            let _ = sender.try_send(reading);
        }
    }
}

impl Drop for Status {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(renderer) = self.renderer.take() {
            let _ = renderer.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(flags: &[&str]) -> Output {
        let (output, args) = Output::parse(flags.iter().map(Into::into));
        assert!(args.unwrap().is_empty());
        output
    }

    fn transcript() -> Transcript {
        Transcript {
            text: "東京 [id=1]  café".into(),
            language: Some("ja"),
            start: Duration::from_millis(3_723_045),
            end: Duration::from_millis(3_725_045),
            start_pts: None,
            inference: Duration::from_millis(250),
        }
    }

    #[test]
    fn transcript_uses_audio_time_only_on_nonquiet_terminals() {
        let t = transcript();
        for flags in [vec![], vec!["-q"], vec!["-v"], vec!["-vv", "--no-color"]] {
            for terminal in [true, false] {
                let sink = Listen::for_stream(output(&flags), terminal);
                let mut bytes = Vec::new();
                sink.write(&mut bytes, t.start, &t.text).unwrap();
                sink.write(&mut bytes, t.start, &t.text).unwrap();
                let prefix = if terminal && !flags.contains(&"-q") {
                    "[01:02:03.045] "
                } else {
                    ""
                };
                assert_eq!(
                    String::from_utf8(bytes).unwrap(),
                    format!("{prefix}{}\n", t.text).repeat(2)
                );
            }
        }
    }

    #[test]
    fn status_is_terminal_only_with_measured_levels_and_optional_counters() {
        let normal = output(&[]);
        assert!(!Status::enabled(normal, false, false));
        assert!(!Status::enabled(normal, true, true));
        assert!(!Status::enabled(output(&["-q"]), true, false));
        assert!(Status::enabled(output(&["--no-color"]), true, false));
        let mut sample = Reading {
            elapsed: Duration::from_secs(65),
            speech: true,
            rms: Some(0.5),
            queued: 3,
            dropped: 7,
            gaps: 1,
            discontinuities: 2,
            chunks: 10,
            pts: None,
        };
        assert_eq!(sample.line(normal).trim_end(), "00:01:05  speech");
        let verbose = sample.line(output(&["-v"]));
        assert!(verbose.ends_with("-6.0 dBFS"));
        assert!(!verbose.contains("drop="));
        sample.speech = false;
        let debug = sample.line(output(&["-vv"]));
        assert!(debug.contains("no speech"));
        assert!(debug.ends_with("q=3 drop=7 gap=1 discont=2 chunks=10 pts=n/a"));
        assert_eq!(meter(None), "RMS unavailable");
        assert_eq!(meter(Some(0.0)), "[----------] -inf dBFS");
        assert_eq!(meter(Some(1.0)), "[##########] 0.0 dBFS");
    }

    #[test]
    fn refresh_is_bounded_and_line_is_cleared_on_early_return() {
        let mut bytes = Vec::new();
        let start = Instant::now();
        let result: io::Result<()> = (|| {
            let mut line = Line {
                writer: &mut bytes,
                width: 0,
                last: None,
            };
            line.draw(start, "abcdef", 5)?;
            line.draw(start + Duration::from_millis(199), "skip", 5)?;
            line.draw(start + Duration::from_millis(200), "xy", 5)?;
            Err(io::Error::other("interrupted"))
        })();
        assert!(result.is_err());
        assert_eq!(bytes, b"\rabcd\rxy  \r    \r");
    }

    #[test]
    fn summary_reports_measured_inference_and_skipped_silence() {
        let asr = Asr {
            model: "tiny.bin".into(),
            decoding: Default::default(),
        };
        let path = Path::new("sample.wav");
        let mut t = transcript();
        let basic = summary(path, &asr, &t, false);
        assert_eq!(
            basic,
            "Input      sample.wav\nModel      tiny.bin\nLanguage   ja\nDuration   2.000 s\nInference  0.250 s"
        );
        let details = summary(path, &asr, &t, true);
        assert!(details.contains("Real-time factor  0.125"));
        assert!(!details.contains(&t.text));
        t.language = None;
        t.inference = Duration::ZERO;
        let silence = summary(path, &asr, &t, true);
        assert!(silence.contains("skipped (digital silence)"));
        assert!(!silence.contains("Real-time factor"));
    }
}
