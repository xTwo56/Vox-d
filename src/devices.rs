mod capture;
mod config;
mod report;

use std::{
    ffi::OsString,
    io::{self, Write},
};

use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, DeviceId, Devices, Host, HostId, InputDevices};

use config::{CaptureConfig, Options, negotiate};
use report::{Identity, InputDevice, write_report};

const BACKEND: &str = "ALSA";

fn identity(device: &Device) -> Identity {
    Identity {
        name: device.description().ok().map(|desc| desc.name().into()),
        id: device.id().ok().map(|id| id.to_string()),
    }
}

fn open_host() -> Result<Host, String> {
    cpal::host_from_id(HostId::Alsa).map_err(|error| {
        format!("could not initialize {BACKEND}: {error}. Check your ALSA configuration.")
    })
}

fn input_devices(host: &Host) -> Result<InputDevices<Devices>, String> {
    host.input_devices().map_err(|error| {
        format!(
            "could not enumerate {BACKEND} inputs: {error}. Check your ALSA configuration and audio device permissions."
        )
    })
}

pub fn list() -> Result<(), String> {
    let host = open_host()?;
    let inputs: Vec<_> = input_devices(&host)?
        .map(|device| InputDevice {
            identity: identity(&device),
            default_config: device.default_input_config().ok().map(CaptureConfig::from),
        })
        .collect();
    let default = host.default_input_device().as_ref().map(identity);

    write_report(io::stdout().lock(), BACKEND, &inputs, default.as_ref())
        .map_err(|error| format!("could not write the input device list: {error}"))
}

fn select_input<T, I: Iterator<Item = T>>(
    requested: Option<&DeviceId>,
    default_input: impl FnOnce() -> Option<T>,
    inputs: impl FnOnce() -> Result<I, String>,
    id_of: impl Fn(&T) -> Option<DeviceId>,
) -> Result<T, String> {
    let Some(requested) = requested else {
        return default_input().ok_or_else(|| {
            "no system default input device. Run `voxd devices` and select an input with --device.".into()
        });
    };
    let mut matches = inputs()?.filter(|device| id_of(device).as_ref() == Some(requested));
    let device = matches.next().ok_or_else(|| {
        format!("no input device has ID {requested}. Use an ID from `voxd devices`.")
    })?;
    if matches.next().is_some() {
        return Err(format!(
            "multiple input devices have ID {requested}. Choose a unique ID from `voxd devices`."
        ));
    }
    Ok(device)
}

fn resolve(
    args: impl Iterator<Item = OsString>,
) -> Result<(Device, Identity, config::NegotiatedConfig), String> {
    let options = Options::parse(args)?;
    let host = open_host()?;
    let device = select_input(
        options.device.as_ref(),
        || host.default_input_device(),
        || input_devices(&host),
        |device| device.id().ok(),
    )?;
    let identity = identity(&device);
    let label = identity
        .id
        .as_deref()
        .or(identity.name.as_deref())
        .unwrap_or("selected input");
    let supported: Vec<_> = device.supported_input_configs().map_err(|error| {
        format!("could not query supported configurations for {label}: {error}. Check your ALSA inputs or choose an ID from `voxd devices`.")
    })?.collect();
    let selected = negotiate(
        &supported,
        || {
            device.default_input_config().map(CaptureConfig::from).map_err(|error| {
            format!("no usable default input configuration for {label}: {error}. Check your ALSA inputs or choose an ID from `voxd devices`.")
        })
        },
        &options.overrides,
    )?;

    Ok((device, identity, selected))
}

pub fn show_config(args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let (_, identity, selected) = resolve(args)?;
    let mut output = io::stdout().lock();
    let yes_no = |value| if value { "yes" } else { "no" };
    writeln!(output, "Selected input: {identity}\nCapture configuration: {}\nFallback to device default: {}\nDownstream conversion required: {}",
        selected.effective, yes_no(selected.fell_back), yes_no(selected.requires_conversion()))
    .map_err(|error| format!("could not write the capture configuration: {error}"))
}

pub fn capture(args: impl Iterator<Item = OsString>) -> Result<(), String> {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    let (device, identity, selected) = resolve(args)?;
    let stopped = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&stopped);
    let monitor = std::thread::current();
    ctrlc::set_handler(move || {
        signal.store(true, Ordering::Relaxed);
        monitor.unpark();
    })
    .map_err(|error| format!("could not install Ctrl+C handler: {error}"))?;
    let capture::Capture {
        stream,
        counters,
        errors,
    } = capture::start(&device, selected.effective)?;
    let started = Instant::now();
    let print_stats = |label: &str| {
        let (callbacks, samples, frames) = counters.snapshot();
        let overflows = counters.overflows.load(Ordering::Relaxed);
        let elapsed = started.elapsed().as_secs_f64();
        writeln!(io::stdout().lock(), "{label}: elapsed={elapsed:.2}s callbacks={callbacks} samples={samples} frames={frames} input_overflows={overflows}")
            .map_err(|error| format!("could not write capture statistics: {error}"))
    };
    writeln!(
        io::stdout().lock(),
        "Selected input: {identity}\nCapture configuration: {}\nCapturing until Ctrl+C.",
        selected.effective
    )
    .map_err(|error| format!("could not write capture status: {error}"))?;
    let mut next = started + Duration::from_secs(1);
    let mut failure = None;
    while !stopped.load(Ordering::Relaxed) {
        if let Ok(error) = errors.try_recv() {
            failure = Some(error);
            break;
        }
        if Instant::now() >= next {
            print_stats("Capture")?;
            next = Instant::now() + Duration::from_secs(1);
        }
        std::thread::park_timeout(next.saturating_duration_since(Instant::now()));
    }
    drop(stream);
    print_stats("Final")?;
    match failure.or_else(|| errors.try_recv().ok()) {
        Some(error) => Err(format!("input stream failed: {error}")),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_requested_id_uses_the_system_default_without_enumeration() {
        let device = select_input(
            None,
            || Some("default"),
            || -> Result<std::iter::Empty<&str>, String> { panic!("enumeration isn't needed") },
            |_| None,
        )
        .unwrap();
        assert_eq!(device, "default");
    }

    #[test]
    fn missing_system_default_suggests_explicit_selection() {
        let error =
            select_input(None, || None, || Ok(std::iter::empty::<()>()), |_| None).unwrap_err();
        assert!(error.contains("no system default input device"));
        assert!(error.contains("--device"));
    }

    #[test]
    fn requested_id_selects_input_independently_of_name() {
        let requested = DeviceId(HostId::Alsa, "hw:2".into());
        let inputs = [("USB Microphone", "hw:1"), ("USB Microphone", "hw:2")];
        let selected = select_input(
            Some(&requested),
            || panic!("default isn't needed"),
            || Ok(inputs.into_iter()),
            |&(_, id)| Some(DeviceId(HostId::Alsa, id.into())),
        )
        .unwrap();
        assert_eq!(selected, inputs[1]);
    }

    #[test]
    fn missing_or_ambiguous_id_is_rejected() {
        let requested = DeviceId(HostId::Alsa, "hw:2".into());
        for (ids, expected) in [
            (["hw:0", "hw:1"], "no input device"),
            (["hw:2", "hw:2"], "multiple input devices"),
        ] {
            let error = select_input(
                Some(&requested),
                || None,
                || Ok(ids.into_iter()),
                |&id| Some(DeviceId(HostId::Alsa, id.into())),
            )
            .unwrap_err();
            assert!(error.contains(expected));
            assert!(error.contains("alsa:hw:2"));
        }
    }
}
