pub const GLOBAL: &str = "Global options
  -v, --verbose       Show details. Repeat for debug output (-vv).
  -q, --quiet         Suppress optional diagnostics.
      --no-color      Disable terminal colour. Also respects NO_COLOR.
      --config PATH   Select a configuration file for an audio command.
  -h, --help          Show help.
      --version       Show the application version.";

pub const USAGE: &str = "Usage: voxd [GLOBAL OPTIONS] <COMMAND>

Commands
  devices       List microphones
  config        Inspect or generate configuration
  capture       Check microphone capture
  listen        Transcribe microphone speech
  daemon        Run as a foreground daemon
  subscribe     Stream completed daemon transcripts
  stats         Show daemon operational metrics
  status        Show daemon state, uptime and microphone activity
  pause         Release the daemon microphone
  resume        Resume daemon capture
  stop          Request graceful daemon shutdown
  transcribe    Transcribe a WAV file

Run `voxd <command> --help` for command options.";

const CAPTURE: &str = "Capture options
  --device ID            Select a Pulse input from `voxd devices -v`.
  --sample-rate HZ       Set the source sample rate.
  --channels COUNT       Set the source channel count.
  --sample-format FORMAT Set the source format (i16, i24, i32, u8, f32).";

const ASR: &str = "Recognition options
  --model PATH                  Use a local Whisper Tiny or Base model.
  --language auto|CODE          Detect or select the source language.
  --threads COUNT               Set the inference thread count.
  --translate | --no-translate  Enable or disable English translation.

VOXD_ASR_MODEL supplies the default model path.";

pub fn command(name: &str) -> Option<(&'static str, &'static str, &'static str)> {
    Some(match name {
        "subscribe" => (
            "",
            "Stream live daemon transcripts until Ctrl+C or disconnect.",
            "",
        ),
        "stats" => ("", "Show daemon operational metrics.", ""),
        "status" => ("", "Show daemon state, uptime and microphone activity.", ""),
        "pause" => ("", "Pause capture and release the microphone.", ""),
        "resume" => ("", "Resume capture and verify the microphone.", ""),
        "stop" => ("", "Request graceful shutdown of the daemon.", ""),
        "devices" => (
            "",
            "List microphones. Use -v for Pulse IDs and -vv for capabilities.",
            "",
        ),
        "config" => (
            "[OPTIONS]",
            "Configuration options
  --resolved       Show effective settings without opening a microphone.
  --init           Create a default configuration file.
  --print-default  Print the default TOML.

Without a mode flag, check the selected microphone configuration.",
            CAPTURE,
        ),
        "capture" => ("[OPTIONS]", CAPTURE, ""),
        "listen" | "daemon" => ("[OPTIONS]", CAPTURE, ASR),
        "transcribe" => ("[OPTIONS] <AUDIO.wav>", ASR, ""),
        _ => return None,
    })
}
