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
                    // CPAL may not expose Pulse/PipeWire monitor names, so we route
                    // Pulse default source to the requested monitor and capture through
                    // a generic CPAL input endpoint.
                    if requested_name.to_lowercase().contains(".monitor") {
                        if let Err(e) = super::platform::linux::route_default_source_for_system_capture(&requested_name) {
                            log::warn!(
                                "Failed to route default source to monitor '{}': {}",
                                requested_name,
                                e
                            );
                        } else {
                            log::info!(
                                "Linux system-audio fallback: routed default source to '{}' (temporary)",
                                requested_name
                            );
                        }

                        let mut pipewire_candidate: Option<cpal::Device> = None;
                        let mut default_candidate: Option<cpal::Device> = None;

                        for device in capture_host.input_devices()? {
                            let Ok(name) = device.name() else {
                                continue;
                            };
                            let lower = name.to_lowercase();

                            if pipewire_candidate.is_none() && lower.contains("pipewire") {
                                pipewire_candidate = Some(device);
                                continue;
                            }

                            if default_candidate.is_none() && lower == "default" {
                                default_candidate = Some(device);
                            }
                        }

                        if let Some(device) = pipewire_candidate.or(default_candidate) {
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
