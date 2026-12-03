use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::thread;
use std::time::Duration;

use libpulse_binding::callbacks::ListResult;
use libpulse_binding::context::subscribe::InterestMaskSet;
use libpulse_binding::context::{Context, FlagSet, State};
use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};
use libpulse_binding::operation::{self, Operation};
use libpulse_binding::volume::{ChannelVolumes, Volume};

use super::AudioDevice;

#[derive(Clone, Copy)]
pub enum Device {
    // speakers or headphones
    Output,

    // the microphone
    Input,
}

impl Device {
    // pulse resolves these to whatever device is the default right now
    fn name(self) -> &'static str {
        match self {
            Device::Output => "@DEFAULT_SINK@",
            Device::Input => "@DEFAULT_SOURCE@",
        }
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub struct Level {
    // Percent relative to PulseAudio's normal level, which can exceed 100.
    pub volume: u8,

    pub muted: bool,
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct DeviceState {
    pub devices: Vec<AudioDevice>,
    pub selected: Option<String>,
    pub level: Level,
}

impl DeviceState {
    fn observe(
        &mut self,
        name: Option<&str>,
        description: Option<&str>,
        port: Option<&str>,
        level: Level,
        selectable: bool,
    ) {
        let Some(name) = name else {
            return;
        };
        if self.selected.as_deref() == Some(name) {
            self.level = level;
        }
        if selectable {
            self.devices.push(AudioDevice {
                name: name.into(),
                description: description
                    .filter(|text| !text.is_empty())
                    .unwrap_or(name)
                    .into(),
                port: port.filter(|text| !text.is_empty()).map(str::to_owned),
            });
        }
    }
}

// what pulse reports for a default device, before converting to percent
#[derive(Clone, Copy)]
struct Levels {
    index: u32,
    volumes: ChannelVolumes,
    muted: bool,
}

// how long to wait before trying the sound server again while it is down
const RETRY: Duration = Duration::from_secs(5);

thread_local! {
    // pulse objects can't move between threads, so each thread opens its own
    static CONNECTION: RefCell<Option<Connection>> = const { RefCell::new(None) };
}

/*
 * runs work on this thread's connection, opened again when the sound server
 * went away, like when it restarts; with no sound server work gets the default
 */
fn with_connection<T: Default>(work: impl FnOnce(&mut Connection) -> T) -> T {
    CONNECTION.with_borrow_mut(|slot| {
        let alive = slot.as_ref().is_some_and(Connection::ready);

        if !alive {
            *slot = Connection::open();
        }

        let Some(connection) = slot else {
            return T::default();
        };

        work(connection)
    })
}

pub(super) fn snapshot() -> (DeviceState, DeviceState) {
    with_connection(Connection::snapshot)
}

pub fn set_volume(device: Device, volume: u8) {
    with_connection(|connection| {
        if let Some(current) = connection.levels(device) {
            connection.set_volume(device, current, volume);
        }
    });
}

pub fn clear_volume_boost(device: Device) {
    with_connection(|connection| {
        if let Some(current) = connection.levels(device)
            && current.volumes.avg() > Volume::NORMAL
        {
            connection.set_volume(device, current, 100);
        }
    });
}

pub fn toggle_mute(device: Device) {
    with_connection(|connection| {
        let Some(current) = connection.levels(device) else {
            return;
        };
        let mut introspect = connection.context.introspect();

        let operation = match device {
            Device::Output => {
                introspect.set_sink_mute_by_index(current.index, !current.muted, None)
            }
            Device::Input => {
                introspect.set_source_mute_by_index(current.index, !current.muted, None)
            }
        };

        connection.wait(operation);
    });
}

pub fn set_default(device: Device, name: &str) {
    if name.is_empty() || name.contains('\0') {
        return;
    }
    with_connection(|connection| {
        let operation = match device {
            Device::Output => connection.context.set_default_sink(name, |_| {}),
            Device::Input => connection.context.set_default_source(name, |_| {}),
        };
        connection.wait(operation);
    });
}

/*
 * calls changed after every change to an output, an input or the
 * default choice, and never returns; it keeps its own
 * connection, so changed can still query the device state
 */
pub fn watch(mut changed: impl FnMut()) {
    loop {
        if let Some(connection) = Connection::open() {
            follow(connection, &mut changed);
            changed();
        }

        // the sound server is down or restarting, so it is tried again after a pause
        thread::sleep(RETRY);
    }
}

// returns once the connection breaks
fn follow(mut connection: Connection, changed: &mut impl FnMut()) {
    let dirty = Rc::new(Cell::new(false));
    let marked = Rc::clone(&dirty);

    /*
     * pulse can't answer questions from inside its own callback,
     * so the callback only marks the change and the loop reacts
     */
    connection
        .context
        .set_subscribe_callback(Some(Box::new(move |_, _, _| marked.set(true))));

    let interests = InterestMaskSet::SINK | InterestMaskSet::SOURCE | InterestMaskSet::SERVER;

    connection.context.subscribe(interests, |_| {});

    // a new connection may come after a restart that changed the levels
    changed();

    while connection.iterate() {
        if dirty.replace(false) {
            changed();
        }
    }
}

struct Connection {
    mainloop: Mainloop,
    context: Context,
}

impl Connection {
    // none when the sound server can't be reached
    fn open() -> Option<Self> {
        let mainloop = Mainloop::new()?;

        let mut context = Context::new(&mainloop, "amane")?;

        context.connect(None, FlagSet::NOFLAGS, None).ok()?;

        let mut connection = Self { mainloop, context };

        loop {
            if !connection.iterate() {
                return None;
            }

            match connection.context.get_state() {
                State::Ready => return Some(connection),
                State::Failed | State::Terminated => return None,
                _ => {}
            }
        }
    }

    fn snapshot(&mut self) -> (DeviceState, DeviceState) {
        let output = Rc::new(RefCell::new(DeviceState::default()));
        let input = Rc::new(RefCell::new(DeviceState::default()));
        let introspect = self.context.introspect();

        let sink = Rc::clone(&output);
        let source = Rc::clone(&input);
        self.wait(introspect.get_server_info(move |info| {
            sink.borrow_mut().selected = info.default_sink_name.as_deref().map(str::to_owned);
            source.borrow_mut().selected = info.default_source_name.as_deref().map(str::to_owned);
        }));

        let sink = Rc::clone(&output);
        self.wait(introspect.get_sink_info_list(move |result| {
            if let ListResult::Item(info) = result {
                sink.borrow_mut().observe(
                    info.name.as_deref(),
                    info.description.as_deref(),
                    info.active_port
                        .as_ref()
                        .and_then(|port| port.description.as_deref()),
                    Level {
                        volume: percent(info.volume.avg()),
                        muted: info.mute,
                    },
                    true,
                );
            }
        }));

        let source = Rc::clone(&input);
        self.wait(introspect.get_source_info_list(move |result| {
            if let ListResult::Item(info) = result {
                source.borrow_mut().observe(
                    info.name.as_deref(),
                    info.description.as_deref(),
                    info.active_port
                        .as_ref()
                        .and_then(|port| port.description.as_deref()),
                    Level {
                        volume: percent(info.volume.avg()),
                        muted: info.mute,
                    },
                    info.monitor_of_sink.is_none(),
                );
            }
        }));

        (output.take(), input.take())
    }

    // none when there is no such device at all
    fn levels(&mut self, device: Device) -> Option<Levels> {
        let found = Rc::new(Cell::new(None));
        let slot = Rc::clone(&found);

        let introspect = self.context.introspect();

        // outputs and inputs come back as different types, so each gets its own callback
        match device {
            Device::Output => {
                let operation = introspect.get_sink_info_by_name(device.name(), move |result| {
                    let ListResult::Item(sink) = result else {
                        return;
                    };

                    slot.set(Some(Levels {
                        index: sink.index,
                        volumes: sink.volume,
                        muted: sink.mute,
                    }));
                });

                self.wait(operation);
            }

            Device::Input => {
                let operation = introspect.get_source_info_by_name(device.name(), move |result| {
                    let ListResult::Item(source) = result else {
                        return;
                    };

                    slot.set(Some(Levels {
                        index: source.index,
                        volumes: source.volume,
                        muted: source.mute,
                    }));
                });

                self.wait(operation);
            }
        }

        found.take()
    }

    fn set_volume(&mut self, device: Device, current: Levels, volume: u8) {
        let mut volumes = current.volumes;
        volumes.set(volumes.len(), level(volume));
        let mut introspect = self.context.introspect();
        let operation = match device {
            Device::Output => introspect.set_sink_volume_by_index(current.index, &volumes, None),
            Device::Input => introspect.set_source_volume_by_index(current.index, &volumes, None),
        };
        self.wait(operation);
    }

    // blocks until pulse has answered
    fn wait<F: ?Sized>(&mut self, operation: Operation<F>) {
        while operation.get_state() == operation::State::Running {
            if !self.iterate() {
                return;
            }
        }
    }

    fn ready(&self) -> bool {
        self.context.get_state() == State::Ready
    }

    // false once the connection to the sound server is broken
    fn iterate(&mut self) -> bool {
        let result = self.mainloop.iterate(true);

        matches!(result, IterateResult::Success(_))
    }
}

// pulse counts volume with 100% at Volume::NORMAL
fn percent(volume: Volume) -> u8 {
    let level = u64::from(volume.0);
    let normal = u64::from(Volume::NORMAL.0);

    let rounded = (level * 100 + normal / 2) / normal;

    rounded.min(u64::from(u8::MAX)) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulse_levels_report_gain_above_normal() {
        for value in [0, 21, 100, 125, 150, 200] {
            assert_eq!(percent(level(value)), value);
        }
    }

    #[test]
    fn default_monitor_stays_readable_but_is_not_a_microphone_choice() {
        let mut input = DeviceState {
            selected: Some("monitor".into()),
            ..DeviceState::default()
        };
        let level = Level {
            volume: 30,
            muted: true,
        };
        input.observe(Some("monitor"), None, None, level, false);
        input.observe(
            Some("mic"),
            Some("USB microphone"),
            None,
            Level::default(),
            true,
        );

        assert_eq!(input.level.volume, 30);
        assert!(input.level.muted);
        assert_eq!(input.devices.len(), 1);
        assert_eq!(input.devices[0].name, "mic");
    }
}

fn level(percent: u8) -> Volume {
    let normal = Volume::NORMAL.0;

    Volume(u32::from(percent) * normal / 100)
}
