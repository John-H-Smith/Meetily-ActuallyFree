use anyhow::{anyhow, Result};
use lazy_static::lazy_static;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::atomic::AtomicU64;

lazy_static! {
    pub static ref LAST_AUDIO_CAPTURE: AtomicU64 = AtomicU64::new(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    );
}

#[derive(Clone, Debug, PartialEq)]
pub enum AudioTranscriptionEngine {
    Deepgram,
    WhisperTiny,
    WhisperDistilLargeV3,
    WhisperLargeV3Turbo,
    WhisperLargeV3,
}

impl fmt::Display for AudioTranscriptionEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AudioTranscriptionEngine::Deepgram => write!(f, "Deepgram"),
            AudioTranscriptionEngine::WhisperTiny => write!(f, "WhisperTiny"),
            AudioTranscriptionEngine::WhisperDistilLargeV3 => write!(f, "WhisperLarge"),
            AudioTranscriptionEngine::WhisperLargeV3Turbo => write!(f, "WhisperLargeV3Turbo"),
            AudioTranscriptionEngine::WhisperLargeV3 => write!(f, "WhisperLargeV3"),
        }
    }
}

impl Default for AudioTranscriptionEngine {
    fn default() -> Self {
        AudioTranscriptionEngine::WhisperLargeV3Turbo
    }
}

#[derive(Clone, Debug)]
pub struct DeviceControl {
    pub is_running: bool,
    pub is_paused: bool,
}

#[derive(Clone, Eq, PartialEq, Hash, Serialize, Debug, Deserialize)]
pub enum DeviceType {
    Input,
    Output,
}

#[derive(Clone, Eq, PartialEq, Hash, Serialize, Debug)]
pub struct AudioDevice {
    pub name: String,
    pub device_type: DeviceType,
}

impl AudioDevice {
    pub fn new(name: String, device_type: DeviceType) -> Self {
        AudioDevice { name, device_type }
    }

    pub fn from_name(name: &str) -> Result<Self> {
        if name.trim().is_empty() {
            return Err(anyhow!("Device name cannot be empty"));
        }

        let (name, device_type) = if name.to_lowercase().ends_with("(input)") {
            (
                name.trim_end_matches("(input)").trim().to_string(),
                DeviceType::Input,
            )
        } else if name.to_lowercase().ends_with("(output)") {
            (
                name.trim_end_matches("(output)").trim().to_string(),
                DeviceType::Output,
            )
        } else {
            return Err(anyhow!(
                "Device type (input/output) not specified in the name"
            ));
        };

        Ok(AudioDevice::new(name, device_type))
    }
}

impl fmt::Display for AudioDevice {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{} ({})",
            self.name,
            match self.device_type {
                DeviceType::Input => "input",
                DeviceType::Output => "output",
            }
        )
    }
}

/// Parse audio device from string name
pub fn parse_audio_device(name: &str) -> Result<AudioDevice> {
    AudioDevice::from_name(name)
}

#[cfg(target_os = "linux")]
fn normalize_linux_system_audio_name(name: &str) -> String {
    name.trim_end_matches(" (System Audio)").trim().to_string()
}

/// Get device and config for audio operations
pub async fn get_device_and_config(
    audio_device: &AudioDevice,
) -> Result<(cpal::Device, cpal::SupportedStreamConfig)> {
    #[cfg(target_os = "windows")]
    {
        return super::platform::get_windows_device(audio_device);
    }

    #[cfg(not(target_os = "windows"))]
    {
        use cpal::traits::{DeviceTrait, HostTrait};

        let host = cpal::default_host();

        match audio_device.device_type {
            DeviceType::Input => {
                // Linux/PipeWire: capture microphones as PipeWire sources through the
                // ALSA `pipewire` PCM pinned to the source node. CPAL's ALSA host cannot
                // open cards that PipeWire holds (USB headsets), so direct card capture
                // silently fell back to an unrelated device.
                #[cfg(target_os = "linux")]
                {
                    let lower = audio_device.name.to_lowercase();
                    let pipewire_source = if matches!(lower.as_str(), "default" | "pipewire" | "pulse" | "sysdefault") {
                        super::platform::linux::get_pactl_default_source()
                            .ok()
                            .filter(|s| !s.to_lowercase().contains(".monitor"))
                    } else {
                        super::platform::linux::resolve_pipewire_input_source(&audio_device.name)
                    };

                    if let Some(source) = pipewire_source {
                        // Cleared by AudioStream::create / the availability probes.
                        super::platform::linux::pin_capture_target(&source, false, "meetily-microphone");
                        match super::platform::linux::open_pinned_pipewire_input(&host) {
                            Ok(device) => {
                                log::info!(
                                    "Linux microphone '{}' -> PipeWire source '{}'",
                                    audio_device.name,
                                    source
                                );
                                let default_config = device
                                    .default_input_config()
                                    .map_err(|e| anyhow!("Failed to get default input config: {}", e))?;
                                return Ok((device, default_config));
                            }
                            Err(e) => {
                                super::platform::linux::clear_system_capture_target();
                                log::warn!(
                                    "PipeWire capture for source '{}' unavailable ({}); trying ALSA devices",
                                    source,
                                    e
                                );
                            }
                        }
                    }
                }

                #[cfg(target_os = "linux")]
                let requested_input_name = {
                    match super::microphone::resolve_linux_microphone_name_if_generic(&audio_device.name) {
                        Ok(Some(concrete_name)) => {
                            log::info!(
                                "Linux microphone alias '{}' resolved to concrete input '{}'",
                                audio_device.name,
                                concrete_name
                            );
                            concrete_name
                        }
                        Ok(None) => audio_device.name.clone(),
                        Err(e) => {
                            log::warn!(
                                "Failed to resolve Linux microphone alias '{}': {}",
                                audio_device.name,
                                e
                            );
                            audio_device.name.clone()
                        }
                    }
                };

                #[cfg(not(target_os = "linux"))]
                let requested_input_name = audio_device.name.clone();

                for device in host.input_devices()? {
                    if let Ok(name) = device.name() {
                        if name == requested_input_name {
                            let default_config = device
                                .default_input_config()
                                .map_err(|e| anyhow!("Failed to get default input config: {}", e))?;
                            return Ok((device, default_config));
                        }
                    }
                }
            }
            DeviceType::Output => {
                #[cfg(target_os = "macos")]
                {
                    // Use default host for all macOS output devices
                    // Core Audio backend uses direct cidre API for system capture, not cpal
                    for device in host.output_devices()? {
                        if let Ok(name) = device.name() {
                            if name == audio_device.name {
                                let default_config = device
                                    .default_output_config()
                                    .map_err(|e| anyhow!("Failed to get output config: {}", e))?;
                                return Ok((device, default_config));
                            }
                        }
                    }
                }

                #[cfg(target_os = "linux")]
                {
                    // Linux system audio must capture a monitor source (PipeWire/Pulse),
                    // not a generic output or microphone capture endpoint.
                    let requested_name = normalize_linux_system_audio_name(&audio_device.name);

                    let capture_host = super::platform::linux::preferred_linux_system_capture_host()
                        .map_err(|e| anyhow!("Failed to create Linux audio host: {}", e))?;

                    let default_monitor_name =
                        super::platform::linux::find_default_system_audio_monitor_name().ok();

                    let mut fallback_match: Option<(u8, cpal::Device)> = None;

                    for device in capture_host.input_devices()? {
                        let Ok(name) = device.name() else {
                            continue;
                        };

                        let name_lower = name.to_lowercase();
                        if !name_lower.contains("monitor") {
                            continue;
                        }

                        if name == requested_name {
                            let default_config = device
                                .default_input_config()
                                .map_err(|e| anyhow!("Failed to get default input config: {}", e))?;
                            return Ok((device, default_config));
                        }

                        let mut score = 0u8;
                        if let Some(default_name) = &default_monitor_name {
                            if &name == default_name {
                                score = 2;
                            }
                        }
                        if score < 1 && name_lower.contains(&requested_name.to_lowercase()) {
                            score = 1;
                        }

                        let replace = match &fallback_match {
                            Some((best_score, _)) => score > *best_score,
                            None => true,
                        };

                        if replace {
                            fallback_match = Some((score, device));
                        }
                    }

                    if let Some((_, device)) = fallback_match {
                        let default_config = device
                            .default_input_config()
                            .map_err(|e| anyhow!("Failed to get default input config: {}", e))?;
                        return Ok((device, default_config));
                    }

                    // Fallback path for ALSA-only CPAL setups:
                    // CPAL does not expose Pulse/PipeWire monitor sources, so we capture
                    // through the generic `pipewire`/`default` ALSA PCM and pin that
                    // stream to the sink's monitor via PIPEWIRE_ALSA stream properties.
                    // The global default source is left untouched (re-routing it made
                    // WirePlumber move the stream back to the microphone).
                    // Must be set before enumeration: CPAL opens PCM handles there.
                    // Cleared by AudioStream::create once the stream is playing.
                    if requested_name.to_lowercase().contains(".monitor") {
                        let sink_name = super::platform::linux::monitor_source_to_sink_name(&requested_name);
                        super::platform::linux::pin_system_capture_target(&sink_name);
                        log::info!(
                            "Linux system-audio fallback: pinning ALSA pipewire capture to monitor of sink '{}'",
                            sink_name
                        );

                        if let Ok(device) = super::platform::linux::open_pinned_pipewire_input(&capture_host) {
                            let default_config = device
                                .default_input_config()
                                .map_err(|e| anyhow!("Failed to get default input config: {}", e))?;
                            return Ok((device, default_config));
                        }
                    }
                }
            }
        }

        Err(anyhow!("Device not found: {}", audio_device.name))
    }
}
