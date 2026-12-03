mod pulse;

use crate::Service;
use crate::services::worker;

use pulse::{Device, DeviceState};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    pub name: String,
    pub description: String,
    pub port: Option<String>,
}

#[derive(Default, PartialEq, Eq)]
pub struct Audio {
    output: DeviceState,
    input: DeviceState,
}

// event-driven, the sound server announces every volume change
impl Service for Audio {
    fn new() -> Self {
        Self::snapshot()
    }

    fn update(&mut self) -> bool {
        let next = Self::snapshot();
        let changed = *self != next;
        *self = next;
        changed
    }

    // the sound server also announces changes to devices nothing shows
    fn listen() {
        pulse::watch(|| {
            let next = Self::snapshot();
            let mut audio = Self::write();
            if *audio == next {
                audio.quiet();
            } else {
                *audio = next;
            }
        });
    }
}

impl Audio {
    fn snapshot() -> Self {
        let (output, input) = pulse::snapshot();
        Self { output, input }
    }

    pub fn volume(&self) -> u8 {
        self.output.level.volume
    }

    pub fn muted(&self) -> bool {
        self.output.level.muted
    }

    pub fn microphone_volume(&self) -> u8 {
        self.input.level.volume
    }

    pub fn microphone_muted(&self) -> bool {
        self.input.level.muted
    }

    pub fn outputs(&self) -> &[AudioDevice] {
        &self.output.devices
    }

    /// Available input devices, excluding playback monitors.
    pub fn inputs(&self) -> &[AudioDevice] {
        &self.input.devices
    }

    pub fn default_output(&self) -> Option<&str> {
        self.output.selected.as_deref()
    }

    pub fn default_input(&self) -> Option<&str> {
        self.input.selected.as_deref()
    }

    pub fn set_default_output(name: String) {
        worker::run(move || pulse::set_default(Device::Output, &name));
    }

    pub fn set_default_input(name: String) {
        worker::run(move || pulse::set_default(Device::Input, &name));
    }

    // anything above 100 is treated as 100
    pub fn set_volume(volume: u8) {
        worker::run(move || pulse::set_volume(Device::Output, volume.min(100)));
    }

    /// Change playback gain, with an upper limit of 150%.
    pub fn set_boosted_volume(volume: u8) {
        worker::run(move || pulse::set_volume(Device::Output, volume.min(150)));
    }

    /// Lower the default output to 100% if it is currently boosted.
    pub fn clear_volume_boost() {
        worker::run(|| pulse::clear_volume_boost(Device::Output));
    }

    pub fn toggle_mute() {
        worker::run(|| pulse::toggle_mute(Device::Output));
    }

    // anything above 100 is treated as 100
    pub fn set_microphone_volume(volume: u8) {
        worker::run(move || pulse::set_volume(Device::Input, volume.min(100)));
    }

    /// Change the default microphone gain, with an upper limit of 150%.
    pub fn set_boosted_microphone_volume(volume: u8) {
        worker::run(move || pulse::set_volume(Device::Input, volume.min(150)));
    }

    /// Lower the default microphone to 100% if it is currently boosted.
    pub fn clear_microphone_boost() {
        worker::run(|| pulse::clear_volume_boost(Device::Input));
    }

    pub fn toggle_microphone_mute() {
        worker::run(|| pulse::toggle_mute(Device::Input));
    }
}
