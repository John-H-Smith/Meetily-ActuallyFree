use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait};
use log::warn;
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use crate::audio::devices::configuration::{AudioDevice, DeviceType};

fn list_pactl_sources() -> Result<Vec<String>> {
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
    Ok(stdout
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1).map(str::to_string))
        .collect())
}

fn list_pactl_monitor_sources() -> Result<Vec<String>> {
    Ok(list_pactl_sources()?
        .into_iter()
        .filter(|name| name.to_lowercase().contains(".monitor"))
        .collect())
}

/// Real capture sources (microphones) known to PipeWire, by node name.
pub fn list_pactl_input_sources() -> Result<Vec<String>> {
    Ok(list_pactl_sources()?
        .into_iter()
        .filter(|name| !name.to_lowercase().contains(".monitor"))
        .collect())
}

/// Current PipeWire/Pulse default source (the user's chosen microphone).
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

fn normalize_for_match(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .split('_')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

/// Map a requested microphone name to a PipeWire source node name.
///
/// Accepts exact node names (`alsa_input.…`) and legacy card names saved by
/// older builds (e.g. "beyerdynamic LL Adapter"), which CPAL's ALSA host can
/// no longer open because PipeWire holds the card.
pub fn resolve_pipewire_input_source(requested: &str) -> Option<String> {
    let sources = list_pactl_input_sources().ok()?;
    if let Some(exact) = sources.iter().find(|s| s.as_str() == requested) {
        return Some(exact.clone());
    }

    let wanted = normalize_for_match(requested);
    if wanted.len() < 4 {
        return None;
    }
    let matches: Vec<&String> = sources
        .iter()
        .filter(|s| normalize_for_match(s).contains(&wanted))
        .collect();
    if matches.is_empty() {
        return None;
    }

    // Prefer the default source if several nodes belong to the same card.
    if let Ok(default_source) = get_pactl_default_source() {
        if let Some(m) = matches.iter().find(|m| m.as_str() == default_source) {
            return Some((*m).clone());
        }
    }
    Some(matches[0].clone())
}

/// Open the generic ALSA `pipewire` (or `default`) PCM, which the PipeWire ALSA
/// plugin routes according to a preceding [`pin_capture_target`] call.
pub fn open_pinned_pipewire_input(host: &cpal::Host) -> Result<cpal::Device> {
    let mut pipewire_candidate: Option<cpal::Device> = None;
    let mut default_candidate: Option<cpal::Device> = None;

    for device in host.input_devices()? {
        let Ok(name) = device.name() else {
            continue;
        };
        let lower = name.to_lowercase();
        if pipewire_candidate.is_none() && lower == "pipewire" {
            pipewire_candidate = Some(device);
        } else if default_candidate.is_none() && lower == "default" {
            default_candidate = Some(device);
        }
    }

    pipewire_candidate
        .or(default_candidate)
        .ok_or_else(|| anyhow::anyhow!("No ALSA 'pipewire'/'default' PCM available"))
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

/// Environment variable read by the PipeWire ALSA plugin
/// (`libasound_module_pcm_pipewire`) when a `pipewire`/`default` PCM is opened.
/// Its value is a SPA-JSON object of extra stream properties.
const PIPEWIRE_ALSA_ENV: &str = "PIPEWIRE_ALSA";

fn system_capture_env_slot() -> &'static Mutex<Option<Option<String>>> {
    // Outer Option: whether we changed the env; inner Option: previous value.
    static SLOT: OnceLock<Mutex<Option<Option<String>>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Map a Pulse-style monitor source name (`<sink>.monitor`) to the PipeWire
/// sink node it mirrors. PipeWire has no node called `<sink>.monitor`; monitor
/// capture is a stream targeting the sink with `stream.capture.sink = true`.
pub fn monitor_source_to_sink_name(monitor_name: &str) -> String {
    monitor_name
        .strip_suffix(".monitor")
        .unwrap_or(monitor_name)
        .to_string()
}

/// Pin the next ALSA `pipewire`/`default` PCM opened by this process to the
/// monitor of `sink_name`.
///
/// Previously this fallback temporarily changed the global default source and
/// restored it right after stream start. WirePlumber moves streams without an
/// explicit target whenever the default source changes, so the "system" stream
/// was silently re-linked to the microphone and the remote side of a call was
/// never captured. An explicit `target.object` is not moved by WirePlumber.
///
/// CPAL's ALSA host opens PCM handles during device enumeration, so this must
/// be called before `input_devices()` and kept until the stream is playing;
/// call [`clear_system_capture_target`] afterwards.
pub fn pin_system_capture_target(sink_name: &str) {
    pin_capture_target(sink_name, true, "meetily-system-audio");
}

/// Pin the next ALSA `pipewire`/`default` PCM to a PipeWire node.
/// `capture_sink = true` records the monitor of a sink; otherwise `target`
/// must be a source (microphone) node name.
pub fn pin_capture_target(target: &str, capture_sink: bool, node_name: &str) {
    let props = format!(
        "{{ target.object = \"{}\" stream.capture.sink = {} node.name = \"{}\" }}",
        target.replace('"', ""),
        capture_sink,
        node_name
    );

    if let Ok(mut slot) = system_capture_env_slot().lock() {
        if slot.is_none() {
            *slot = Some(std::env::var(PIPEWIRE_ALSA_ENV).ok());
        }
        std::env::set_var(PIPEWIRE_ALSA_ENV, &props);
    }
}

/// Undo [`pin_capture_target`] so later ALSA streams are not routed to the
/// same node as well.
pub fn clear_system_capture_target() {
    if let Ok(mut slot) = system_capture_env_slot().lock() {
        if let Some(previous) = slot.take() {
            match previous {
                Some(value) => std::env::set_var(PIPEWIRE_ALSA_ENV, value),
                None => std::env::remove_var(PIPEWIRE_ALSA_ENV),
            }
        }
    }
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

    // Microphones: PipeWire sources first. CPAL's ALSA host cannot open cards
    // that PipeWire holds (e.g. USB headsets), so they would be missing.
    if let Ok(sources) = list_pactl_input_sources() {
        for name in sources {
            devices.push(AudioDevice::new(name, DeviceType::Input));
        }
    }
    for device in host.input_devices()? {
        if let Ok(name) = device.name() {
            if !devices.iter().any(|d| d.name == name && d.device_type == DeviceType::Input) {
                devices.push(AudioDevice::new(name, DeviceType::Input));
            }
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
