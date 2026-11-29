use cpal::traits::{DeviceTrait, HostTrait};

use crate::error::AudioError;
use crate::types::DeviceInfo;

/// Enumerate all available audio input devices.
/// The default input device is marked with `is_default: true`.
pub fn enumerate_devices() -> Result<Vec<DeviceInfo>, AudioError> {
    let host = cpal::default_host();

    let default_device = host.default_input_device();

    let input_devices = host
        .input_devices()
        .map_err(|e| AudioError::StreamError(format!("Failed to enumerate input devices: {e}")))?;

    let mut devices = Vec::new();

    for device in input_devices {
        let description = device.description();
        let name = description
            .as_ref()
            .map_or("Unknown Device", |description| description.name());

        let default_config = device.default_input_config().map_err(|e| {
            AudioError::StreamError(format!(
                "Failed to get default config for device '{name}': {e}"
            ))
        })?;

        let is_default = default_device.as_ref() == Some(&device);

        // Names repeat when two identical interfaces are connected, so the
        // selection uses the host's stable device ID where it has one.
        let id = device
            .id()
            .map_or_else(|_| name.to_owned(), |id| id.to_string());
        devices.push(DeviceInfo {
            id,
            name: name.to_owned(),
            sample_rate: default_config.sample_rate(),
            channels: default_config.channels(),
            is_default,
        });
    }

    if devices.is_empty() {
        return Err(AudioError::NoInputDevices);
    }

    Ok(devices)
}

/// How a saved input selection matched the connected devices.
pub(crate) enum SavedInput<D> {
    Found(D),
    Missing,
    Ambiguous,
}

/// Finds the saved input by device ID, or by name for selections saved
/// before IDs existed. A name matches only when exactly one device has it.
pub(crate) fn find_saved_input<D>(
    saved: &str,
    devices: impl IntoIterator<Item = (Option<String>, String, D)>,
) -> SavedInput<D> {
    let mut by_name = Vec::new();
    for (id, name, device) in devices {
        if id.as_deref() == Some(saved) {
            return SavedInput::Found(device);
        }
        if name == saved {
            by_name.push(device);
        }
    }
    match by_name.len() {
        0 => SavedInput::Missing,
        1 => by_name.pop().map_or(SavedInput::Missing, SavedInput::Found),
        _ => SavedInput::Ambiguous,
    }
}

#[cfg(test)]
mod tests {
    use super::{find_saved_input, SavedInput};

    fn devices() -> Vec<(Option<String>, String, u8)> {
        vec![
            (Some("coreaudio:a".into()), "USB Audio".into(), 1),
            (Some("coreaudio:b".into()), "USB Audio".into(), 2),
            (Some("coreaudio:c".into()), "Built-in".into(), 3),
        ]
    }

    #[test]
    fn same_name_inputs_resolve_by_id() {
        assert!(matches!(
            find_saved_input("coreaudio:b", devices()),
            SavedInput::Found(2)
        ));
    }

    #[test]
    fn a_legacy_name_resolves_only_when_unique() {
        assert!(matches!(
            find_saved_input("Built-in", devices()),
            SavedInput::Found(3)
        ));
        assert!(matches!(
            find_saved_input("USB Audio", devices()),
            SavedInput::Ambiguous
        ));
        assert!(matches!(
            find_saved_input("Gone", devices()),
            SavedInput::Missing
        ));
    }
}
