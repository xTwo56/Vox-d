mod report;

use std::io;

use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, HostId};

use report::{Identity, InputConfig, InputDevice, write_report};

const BACKEND: &str = "ALSA";

fn identity(device: &Device) -> Identity {
    Identity {
        name: device.description().ok().map(|desc| desc.name().into()),
        id: device.id().ok().map(|id| id.to_string()),
    }
}

pub fn list() -> Result<(), String> {
    let host = cpal::host_from_id(HostId::Alsa).map_err(|error| {
        format!("could not initialize {BACKEND}: {error}. Check your ALSA configuration.")
    })?;
    let inputs: Vec<_> = host
        .input_devices()
        .map_err(|error| {
            format!(
                "could not enumerate {BACKEND} inputs: {error}. Check your ALSA configuration and audio device permissions."
            )
        })?
        .map(|device| InputDevice {
            identity: identity(&device),
            default_config: device.default_input_config().ok().map(|config| InputConfig {
                channels: config.channels(),
                sample_rate: config.sample_rate(),
            }),
        })
        .collect();
    let default = host.default_input_device().as_ref().map(identity);

    write_report(io::stdout().lock(), BACKEND, &inputs, default.as_ref())
        .map_err(|error| format!("could not write the input device list: {error}"))
}
