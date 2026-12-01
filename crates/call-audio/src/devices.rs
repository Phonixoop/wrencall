//! cpal device enumeration and lookup by name.

use cpal::traits::{DeviceTrait, HostTrait};

/// Which side of the audio graph a device belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Input,
    Output,
}

/// All usable device names for a side, default device first.
pub fn device_names(side: Side) -> Vec<String> {
    let host = cpal::default_host();
    let mut names = vec!["System default".to_string()];
    let devices = match side {
        Side::Input => host.input_devices(),
        Side::Output => host.output_devices(),
    };
    if let Ok(devices) = devices {
        for device in devices.flatten() {
            if let Ok(name) = device.name() {
                names.push(name);
            }
        }
    }
    names
}

/// Resolve a name (as produced by [`device_names`]) to a cpal device.
/// `None` or "System default" selects the host default.
pub fn find_device(side: Side, name: Option<&str>) -> Option<cpal::Device> {
    let host = cpal::default_host();
    let default = match side {
        Side::Input => host.default_input_device(),
        Side::Output => host.default_output_device(),
    };
    let Some(name) = name else { return default };
    if name == "System default" {
        return default;
    }
    let devices = match side {
        Side::Input => host.input_devices(),
        Side::Output => host.output_devices(),
    };
    devices
        .ok()?
        .flatten()
        .find(|d| d.name().ok().as_deref() == Some(name))
}
