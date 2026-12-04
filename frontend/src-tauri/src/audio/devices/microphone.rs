use anyhow::{anyhow, Result};
use cpal::traits::{HostTrait, DeviceTrait};
use log::{info, warn};

use super::configuration::{AudioDevice, DeviceType};

#[cfg(target_os = "linux")]
fn is_linux_generic_input_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower == "default"
        || lower == "pipewire"
        || lower == "pulse"
        || lower == "jack"
        || lower == "oss"
        || lower == "sysdefault"
        || lower.contains(".monitor")
}

#[cfg(target_os = "linux")]
fn best_linux_concrete_input_device(host: &cpal::Host) -> Result<Option<(cpal::Device, String)>> {
    let mut best: Option<(u8, cpal::Device, String)> = None;

    for device in host.input_devices()? {
        let Ok(name) = device.name() else {
            continue;
        };

        if is_linux_generic_input_name(&name) {
            continue;
        }

        if device.default_input_config().is_err() {
            continue;
        }

        let lower = name.to_lowercase();
        let mut score = 1u8;
        if lower.contains("alsa_input") {
            score += 3;
        }
        if lower.contains("usb") || lower.contains("analog") || lower.contains("mic") {
            score += 2;
        }
        if lower.contains("hdmi") || lower.contains("surround") {
            score = 0;
        }

        let replace = match &best {
            Some((best_score, _, _)) => score > *best_score,
            None => true,
        };
        if replace {
            best = Some((score, device, name));
        }
    }

    Ok(best.map(|(_, device, name)| (device, name)))
}

#[cfg(target_os = "linux")]
pub fn resolve_linux_microphone_name_if_generic(name: &str) -> Result<Option<String>> {
    if !is_linux_generic_input_name(name) {
        return Ok(None);
    }

    let host = cpal::default_host();
    if let Some((_, concrete_name)) = best_linux_concrete_input_device(&host)? {
        return Ok(Some(concrete_name));
    }

    Ok(None)
}

/// Get the default input (microphone) device for the system
pub fn default_input_device() -> Result<AudioDevice> {
    let host = cpal::default_host();

    #[cfg(target_os = "linux")]
    {
        // The PipeWire default source is the microphone the user actually chose
        // (Plasma/pavucontrol). Prefer it over guessing a concrete ALSA card.
        if let Ok(source) = super::platform::linux::get_pactl_default_source() {
            if !source.to_lowercase().contains(".monitor") {
                return Ok(AudioDevice::new(source, DeviceType::Input));
            }
        }

        if let Some(default_dev) = host.default_input_device() {
            let default_name = default_dev.name()?;

            if !is_linux_generic_input_name(&default_name) {
                return Ok(AudioDevice::new(default_name, DeviceType::Input));
            }

            if let Some((_, concrete_name)) = best_linux_concrete_input_device(&host)? {
                warn!(
                    "Linux default input '{}' is generic; using concrete microphone '{}' instead",
                    default_name,
                    concrete_name
                );
                return Ok(AudioDevice::new(concrete_name, DeviceType::Input));
            }

            return Ok(AudioDevice::new(default_name, DeviceType::Input));
        }

        return Err(anyhow!("No default input device found"));
    }

    #[cfg(not(target_os = "linux"))]
    {
    let device = host
        .default_input_device()
        .ok_or_else(|| anyhow!("No default input device found"))?;
    Ok(AudioDevice::new(device.name()?, DeviceType::Input))
    }
}

/// Find the built-in microphone device (wired, stable, consistent sample rate)
///
/// Searches for MacBook/built-in microphone patterns to find the hardware
/// microphone instead of Bluetooth devices. This is useful for:
/// - Avoiding Bluetooth variable sample rate issues
/// - Getting stable wired audio for recording
/// - Fallback when Bluetooth device is default but unreliable
///
/// Returns None if no built-in microphone found
pub fn find_builtin_input_device() -> Result<Option<AudioDevice>> {
    let host = cpal::default_host();

    // Built-in microphone name patterns (platform-specific)
    let builtin_patterns = [
        // macOS patterns
        "macbook",
        "built-in microphone",
        "internal microphone",
        // Windows patterns
        "microphone array",
        "realtek",
        "conexant",
        // Linux patterns
        "hda intel",
        "built-in audio",
    ];

    // Search all input devices for built-in pattern matches
    for device in host.input_devices()? {
        if let Ok(name) = device.name() {
            let name_lower = name.to_lowercase();

            // Check if this is a built-in device
            for pattern in &builtin_patterns {
                if name_lower.contains(pattern) {
                    // Additional filter: exclude Bluetooth/wireless devices
                    if name_lower.contains("bluetooth") ||
                       name_lower.contains("airpods") ||
                       name_lower.contains("wireless") {
                        continue; // Skip Bluetooth devices
                    }

                    info!("🎤 Found built-in microphone: '{}'", name);
                    return Ok(Some(AudioDevice::new(name, DeviceType::Input)));
                }
            }
        }
    }

    warn!("⚠️ No built-in microphone found (searched {} patterns)", builtin_patterns.len());
    Ok(None)
}
