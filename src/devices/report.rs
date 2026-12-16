use std::io::{self, Write};

const UNAVAILABLE: &str = "unavailable";

pub(super) struct Identity {
    pub(super) name: Option<String>,
    pub(super) id: Option<String>,
}

pub(super) struct InputConfig {
    pub(super) channels: u16,
    pub(super) sample_rate: u32,
}

pub(super) struct InputDevice {
    pub(super) identity: Identity,
    pub(super) default_config: Option<InputConfig>,
}

pub(super) fn write_report(
    mut output: impl Write,
    backend: &str,
    inputs: &[InputDevice],
    default: Option<&Identity>,
) -> io::Result<()> {
    let default_index = default.and_then(|device| {
        let id = device.id.as_ref()?;
        let mut matches = inputs
            .iter()
            .enumerate()
            .filter(|(_, input)| input.identity.id.as_ref() == Some(id));
        let (index, _) = matches.next()?;
        matches.next().is_none().then_some(index)
    });

    writeln!(output, "Audio backend: {backend}")?;
    if inputs.is_empty() {
        writeln!(output, "No input devices found.")?;
    }

    for (index, input) in inputs.iter().enumerate() {
        write!(output, "- ")?;
        write_identity(&mut output, &input.identity)?;
        if Some(index) == default_index {
            write!(output, " [default]")?;
        }
        match &input.default_config {
            Some(config) => writeln!(
                output,
                " | Channels: {} | Sample rate: {} Hz",
                config.channels, config.sample_rate,
            )?,
            None => writeln!(
                output,
                " | Channels: {UNAVAILABLE} | Sample rate: {UNAVAILABLE}"
            )?,
        }
    }

    if let Some(default) = default.filter(|_| default_index.is_none()) {
        write!(output, "Default input (no unique device ID match): ")?;
        write_identity(&mut output, default)?;
        writeln!(output)?;
    }
    Ok(())
}

fn write_identity(output: &mut impl Write, identity: &Identity) -> io::Result<()> {
    let name = identity.name.as_deref().unwrap_or(UNAVAILABLE);
    match &identity.id {
        Some(id) => write!(output, "{name} (ID: {id})"),
        None => write!(output, "{name} (ID: {UNAVAILABLE})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(inputs: &[InputDevice], default: Option<&Identity>) -> String {
        let mut output = Vec::new();
        write_report(&mut output, "ALSA", inputs, default).expect("write device report");
        String::from_utf8(output).expect("report is UTF-8")
    }

    fn microphone(id: &str) -> Identity {
        Identity {
            name: Some("USB Microphone".into()),
            id: Some(format!("alsa:{id}")),
        }
    }

    #[test]
    fn empty_list_reports_backend_and_no_devices() {
        assert_eq!(
            report(&[], None),
            "Audio backend: ALSA\nNo input devices found.\n"
        );
    }

    #[test]
    fn duplicate_names_are_matched_by_id() {
        let inputs = [
            InputDevice {
                identity: microphone("hw:First"),
                default_config: None,
            },
            InputDevice {
                identity: microphone("hw:Second"),
                default_config: Some(InputConfig {
                    channels: 2,
                    sample_rate: 48_000,
                }),
            },
        ];

        assert_eq!(
            report(&inputs, Some(&microphone("hw:Second"))),
            concat!(
                "Audio backend: ALSA\n",
                "- USB Microphone (ID: alsa:hw:First) | Channels: unavailable | Sample rate: unavailable\n",
                "- USB Microphone (ID: alsa:hw:Second) [default] | Channels: 2 | Sample rate: 48000 Hz\n",
            )
        );
    }

    #[test]
    fn missing_metadata_and_unmatched_default_are_reported() {
        let inputs = [InputDevice {
            identity: Identity {
                name: None,
                id: None,
            },
            default_config: None,
        }];

        assert_eq!(
            report(&inputs, Some(&microphone("default"))),
            concat!(
                "Audio backend: ALSA\n",
                "- unavailable (ID: unavailable) | Channels: unavailable | Sample rate: unavailable\n",
                "Default input (no unique device ID match): USB Microphone (ID: alsa:default)\n",
            )
        );
    }

    #[test]
    fn default_without_an_id_is_reported_separately() {
        let inputs = [InputDevice {
            identity: microphone("hw:First"),
            default_config: None,
        }];
        let default = Identity {
            name: Some("USB Microphone".into()),
            id: None,
        };

        let output = report(&inputs, Some(&default));
        assert!(!output.contains("[default]"));
        assert!(output.contains(
            "Default input (no unique device ID match): USB Microphone (ID: unavailable)"
        ));
    }

    #[test]
    fn ambiguous_id_does_not_mark_either_device_as_default() {
        let inputs = ["First microphone", "Second microphone"].map(|name| InputDevice {
            identity: Identity {
                name: Some(name.into()),
                id: Some("alsa:default".into()),
            },
            default_config: None,
        });

        let output = report(&inputs, Some(&microphone("default")));
        assert!(!output.contains("[default]"));
        assert!(output.contains(
            "Default input (no unique device ID match): USB Microphone (ID: alsa:default)"
        ));
    }
}
