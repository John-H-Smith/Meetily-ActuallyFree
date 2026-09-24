use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait};
use log::warn;
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use crate::audio::devices::configuration::{AudioDevice, DeviceType};

fn list_pactl_monitor_sources() -> Result<Vec<String>> {
    let output = Command::new("pactl")
        .args(["list", "short", "sources"])
        .output()
        .map_err(|e| anyhow::anyhow!("Failed to execute pactl: {}", e))?;

    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "pactl list short sources failed with status {}",
            output.status
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut monitors = Vec::new();

    for line in stdout.lines() {
        let mut cols = line.split_whitespace();
        let _idx = cols.next();
        let name = match cols.next() {
            Some(v) => v,
            None => continue,
        };

        if name.to_lowercase().contains(".monitor") {
            monitors.push(name.to_string());
        }
    }

    Ok(monitors)
}

fn get_pactl_default_sink() -> Result<String> {
    let output = Command::new("pactl")
        .arg("get-default-sink")
        .output()
        .map_err(|e| anyhow::anyhow!("Failed to execute pactl: {}", e))?;

    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "pactl get-default-sink failed with status {}",
            output.status
        ));
    }

    let sink = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sink.is_empty() {
        return Err(anyhow::anyhow!("pactl returned empty default sink"));
    }

    Ok(sink)
}

fn source_restore_slot() -> &'static Mutex<Option<String>> {
    static SLOT: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

pub fn get_pactl_default_source() -> Result<String> {
    let output = Command::new("pactl")
        .arg("get-default-source")
        .output()
        .map_err(|e| anyhow::anyhow!("Failed to execute pactl: {}", e))?;

    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "pactl get-default-source failed with status {}",
            output.status
        ));
    }

    let source = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if source.is_empty() {
        return Err(anyhow::anyhow!("pactl returned empty default source"));
    }

    Ok(source)
}

pub fn set_pactl_default_source(source_name: &str) -> Result<()> {
    let status = Command::new("pactl")
        .args(["set-default-source", source_name])
        .status()
        .map_err(|e| anyhow::anyhow!("Failed to execute pactl: {}", e))?;

    if !status.success() {
        return Err(anyhow::anyhow!(
            "pactl set-default-source failed with status {}",
            status
        ));
    }

    Ok(())
}

/// Temporarily route default source to `target_source`, keeping the previous
/// default source so it can be restored after stream startup.
pub fn route_default_source_for_system_capture(target_source: &str) -> Result<()> {
    let previous = get_pactl_default_source()?;
    if previous == target_source {
        if let Ok(mut slot) = source_restore_slot().lock() {
            *slot = None;
        }
        return Ok(());
    }

    set_pactl_default_source(target_source)?;
    if let Ok(mut slot) = source_restore_slot().lock() {
        *slot = Some(previous);
    }
    Ok(())
}

/// Restore default source after system stream has been initialized.
pub fn restore_default_source_after_system_capture_setup() -> Result<()> {
    let previous = if let Ok(mut slot) = source_restore_slot().lock() {
        slot.take()
    } else {
        None
    };

    if let Some(source_name) = previous {
        set_pactl_default_source(&source_name)?;
    }

    Ok(())
}

/// Pick the best CPAL host for Linux system-audio monitor capture.
///
/// Preference order:
/// 1) PulseAudio host (when available in CPAL build)
/// 2) ALSA host fallback
pub fn preferred_linux_system_capture_host() -> Result<cpal::Host> {
    for host_id in cpal::available_hosts() {
        if host_id.name().to_lowercase().contains("pulse") {
            return cpal::host_from_id(host_id)
                .map_err(|e| anyhow::anyhow!("Failed to create Pulse host: {}", e));
        }
    }

    cpal::host_from_id(cpal::HostId::Alsa)
        .map_err(|e| anyhow::anyhow!("Failed to create ALSA host: {}", e))
}

/// Configure Linux audio devices using ALSA/PulseAudio
pub fn configure_linux_audio(host: &cpal::Host) -> Result<Vec<AudioDevice>> {
    let mut devices = Vec::new();

    // Add input devices
    for device in host.input_devices()? {
        if let Ok(name) = device.name() {
            devices.push(AudioDevice::new(name, DeviceType::Input));
        }
    }

    // Prefer monitor sources from pactl because CPAL ALSA enumeration often omits them.
    if let Ok(monitors) = list_pactl_monitor_sources() {
        for name in monitors {
            devices.push(AudioDevice::new(name, DeviceType::Output));
        }
    } else if let Ok(capture_host) = preferred_linux_system_capture_host() {
        for device in capture_host.input_devices()? {
            if let Ok(name) = device.name() {
                if name.to_lowercase().contains("monitor") {
                    devices.push(AudioDevice::new(name, DeviceType::Output));
                }
            }
        }
    } else {
        warn!("Failed to enumerate Linux monitor sources via pactl and ALSA host");
    }

    Ok(devices)
}

/// Resolve the active monitor source that mirrors current default playback output.
pub fn find_default_system_audio_monitor_name() -> Result<String> {
    // First choice: resolve default sink -> monitor directly via pactl.
    if let Ok(default_sink) = get_pactl_default_sink() {
        let default_monitor = format!("{}.monitor", default_sink);
        if let Ok(monitors) = list_pactl_monitor_sources() {
            if monitors.iter().any(|m| m == &default_monitor) {
                return Ok(default_monitor);
            }
        }
    }

    let default_output_name = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| anyhow::anyhow!("No default output device found"))?
        .name()?;

    let monitor_sources = if let Ok(monitors) = list_pactl_monitor_sources() {
        monitors
    } else {
        let capture_host = preferred_linux_system_capture_host()?;
        let mut monitors = Vec::new();
        for device in capture_host.input_devices()? {
            if let Ok(name) = device.name() {
                if name.to_lowercase().contains("monitor") {
                    monitors.push(name);
                }
            }
        }
        monitors
    };

    if monitor_sources.is_empty() {
        return Err(anyhow::anyhow!(
            "No Pulse/PipeWire monitor source found for system audio capture"
        ));
    }

    let default_output_lower = default_output_name.to_lowercase();
    if let Some(exact) = monitor_sources.iter().find(|name| {
        let lower = name.to_lowercase();
        lower == default_output_lower || lower.contains(&default_output_lower)
    }) {
        return Ok(exact.clone());
    }

    Ok(monitor_sources[0].clone())
}
