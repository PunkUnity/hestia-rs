//! Game controllers on desktop Linux, read straight from evdev
//! (`/dev/input/event*`, the nodes logind opens to the logged-in user, as
//! SDL and Steam read them): no libudev or SDL. Each controller takes a
//! slot like on Android and reaches the host only while streaming; hot
//! plugging is picked up every couple of seconds. Rumble goes through the
//! kernel's force feedback (`FF_RUMBLE`).

mod motion;
pub(crate) mod tester;

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use hestia_core::settings::GamepadSource as Source;
use hestia_core::stream::input::{GamepadInfo, buttons, capabilities};
use log::{debug, info};

use self::motion::Motion;
pub use crate::navigation::Navigation;
use crate::padmap::{self, Layout, PadState, Range};
use crate::platform;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const EV_FF: u16 = 0x15;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const FF_RUMBLE: u16 = 0x50;

const RESCAN: Duration = Duration::from_secs(2);
/// The motion sensors' device can appear, or become readable, a little after
/// the gamepad's.
const MOTION_WAIT: Duration = Duration::from_secs(5);
const POLL_MS: i32 = 50;

// <linux/ioctl.h> request numbers for the 'E' (evdev) family.
fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | (u64::from(b'E') << 8) | nr
}
const IOC_WRITE: u64 = 1;
const IOC_READ: u64 = 2;

/// `struct ff_effect` for FF_RUMBLE: the union (whose largest member holds
/// a pointer) as four u64s, the rumble magnitudes in its first eight bytes.
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)] // read by the kernel
struct FfEffect {
    kind: u16,
    id: i16,
    direction: u16,
    trigger_button: u16,
    trigger_interval: u16,
    replay_length: u16,
    replay_delay: u16,
    u: [u64; 4],
}

struct Pad {
    file: File,
    path: PathBuf,
    name: String,
    identity: Option<libc::input_id>,
    /// Slot key in the shared controller table.
    id: i32,
    info: GamepadInfo,
    layout: Layout,
    ranges: [Option<Range>; 0x20],
    state: PadState,
    sync_lost: bool,
    sent: Option<(u32, (i16, i16), (i16, i16), (u8, u8))>,
    rumble: Option<i16>,
    can_rumble: bool,
    menu: crate::navigation::MenuInput,
    /// Another window has the controller: it counts as let go here.
    away: bool,
    grabbed: bool,
    grab_error: Option<io::ErrorKind>,
    motion: Option<Motion>,
    /// Until when to look for the motion sensors.
    motion_deadline: Option<Instant>,
}

/// Rumble requests from the stream, applied by the controller thread.
struct RumbleQueue {
    requests: Mutex<Vec<(i32, u16, u16)>>,
    /// An eventfd, readable while requests wait, to end the thread's poll.
    /// Without it they wait for the poll's timeout.
    wake: Option<File>,
}

static RUMBLE: LazyLock<RumbleQueue> = LazyLock::new(RumbleQueue::new);
static STREAM_SERIAL: AtomicUsize = AtomicUsize::new(0);
static WINDOW_FOCUSED: AtomicBool = AtomicBool::new(false);
/// The window was in front, and another one is now. Not the same as the
/// above: a seat without a keyboard never gives a window the focus. One that
/// loses its last keyboard takes the focus away, which looks the same as
/// another window here. It is rare: a power button counts as a keyboard.
static WINDOW_LEFT: AtomicBool = AtomicBool::new(false);

/// Only direct mode requests exclusive evdev access, and only
/// while this window is in front. The reader owns all device descriptors.
pub fn set_window_focused(focused: bool) {
    let was = WINDOW_FOCUSED.swap(focused, Ordering::AcqRel);
    if was != focused {
        WINDOW_LEFT.store(!focused, Ordering::Release);
    }
}

/// Another program has the controllers while its window is in front. evdev
/// gives them to everyone, so without this they would go on playing here too.
fn follow_window(pads: &mut [Pad], left: bool) {
    for pad in pads.iter_mut().filter(|pad| pad.away != left) {
        pad.away = left;
        pad.report();
    }
}

pub fn stream_started() {
    tester::controller_tester_active(false);
    STREAM_SERIAL.fetch_add(1, Ordering::Release);
}

/// The host asked controller `device` to rumble (-1: every controller).
pub fn rumble(device: i32, low: u16, high: u16) {
    RUMBLE.push((device, low, high));
}

/// Whether a rumble request for `device` is for controller `pad`. Only -1
/// means every controller: the on-screen one's key is negative too.
fn rumble_is_for(device: i32, pad: i32) -> bool {
    device == -1 || device == pad
}

impl RumbleQueue {
    fn new() -> Self {
        // SAFETY: eventfd takes no pointers.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        Self {
            requests: Mutex::new(Vec::new()),
            // SAFETY: the new descriptor has no other owner.
            wake: (fd >= 0).then(|| unsafe { File::from_raw_fd(fd) }),
        }
    }

    fn push(&self, request: (i32, u16, u16)) {
        self.requests.lock().unwrap_or_else(|p| p.into_inner()).push(request);
        if let Some(mut wake) = self.wake.as_ref() {
            let _ = wake.write(&1u64.to_ne_bytes());
        }
    }

    fn take(&self) -> Vec<(i32, u16, u16)> {
        // Cleared first: a request that arrives in between ends the next poll.
        if let Some(mut wake) = self.wake.as_ref() {
            let _ = wake.read(&mut [0; 8]);
        }
        std::mem::take(&mut *self.requests.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// For the poll list, which skips a descriptor of -1.
    fn wake_fd(&self) -> RawFd {
        self.wake.as_ref().map_or(-1, File::as_raw_fd)
    }
}

fn has_bit(bits: &[u8], n: usize) -> bool {
    bits.get(n / 8).is_some_and(|b| b & (1 << (n % 8)) != 0)
}

/// Virtual input devices (uinput tools such as ydotool, remote-desktop
/// helpers) can advertise every key code, BTN_SOUTH and pointer axes
/// included. No gamepad has letter keys. A gamepad also needs sticks, a hat
/// or a digital d-pad to be playable.
fn gamepad_capabilities(keys: &[u8], axes: &[u8]) -> bool {
    let key = |code: u16| has_bit(keys, usize::from(code));
    let axis = |code: u16| has_bit(axes, usize::from(code));
    const KEY_A: u16 = 30;
    key(padmap::BTN_SOUTH)
        && !key(KEY_A)
        && ((axis(padmap::ABS_X) && axis(padmap::ABS_Y))
            || (axis(padmap::ABS_HAT0X) && axis(padmap::ABS_HAT0Y))
            || has_dpad_buttons(keys))
}

fn has_dpad_buttons(keys: &[u8]) -> bool {
    (padmap::BTN_DPAD_UP..=padmap::BTN_DPAD_RIGHT).all(|code| has_bit(keys, usize::from(code)))
}

fn abs_info(fd: RawFd, axis: u16) -> io::Result<libc::input_absinfo> {
    // SAFETY: EVIOCGABS writes one input_absinfo to the provided buffer.
    let mut info: libc::input_absinfo = unsafe { std::mem::zeroed() };
    let request = ioc(IOC_READ, 0x40 + u64::from(axis), std::mem::size_of_val(&info));
    if unsafe { libc::ioctl(fd, request as _, &mut info) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

enum Skip {
    NoSouthButton,
    Incompatible,
    Io(io::Error),
}

impl From<io::Error> for Skip {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Steam Input may name its evdev output "Microsoft X-Box 360 pad 0".
/// Match Valve's virtual product, never a generic Xbox name, the entire
/// Valve vendor, or the sysfs virtual tree (which includes Bluetooth HID).
fn steam_virtual(identity: Option<&libc::input_id>, name: &str) -> bool {
    identity.is_some_and(|id| (id.vendor, id.product) == (0x28de, 0x11ff))
        || name.to_ascii_lowercase().starts_with("steam virtual gamepad")
}

/// 8BitDo's controllers with Xbox buttons, as the kernel's generic driver
/// shows them. They number the buttons by name. So do 8BitDo's
/// Nintendo-style ones, but there X is the top button. Taken from SDL's and
/// the community's controller lists.
const EIGHTBITDO_XBOX_STYLE: [u16; 10] = [
    0x3011, 0x3012, 0x3013, // Ultimate
    0x3015, 0x3016, 0x3017, // Ultimate C
    0x301b, 0x301d, // Ultimate 2C
    0x6012, // Ultimate 2
    0x901b, // Ultimate 3
];

/// Whether the controller names X and Y instead of placing them, see
/// [`Layout::xy_by_name`]. Xbox and Valve drivers do, Steam's virtual
/// controller and any other brand on the Xbox driver (`xpad`) included.
/// Sony's and Nintendo's go by position.
fn xy_by_name(identity: Option<&libc::input_id>, name: &str, driver: Option<&str>) -> bool {
    steam_virtual(identity, name)
        || driver == Some("xpad")
        || identity.is_some_and(|id| match (id.vendor, id.product) {
            // The first Bluetooth Xbox One controller has an order of its own.
            (0x045e, 0x02e0) => false,
            (0x2dc8, product) => EIGHTBITDO_XBOX_STYLE.contains(&product),
            (vendor, _) => vendor == 0x045e || vendor == 0x28de,
        })
}

/// The kernel driver behind an evdev node. Virtual controllers have none.
fn driver(node: &Path) -> Option<String> {
    let link = Path::new("/sys/class/input")
        .join(node.file_name()?)
        .join("device/device/driver");
    Some(
        std::fs::read_link(link)
            .ok()?
            .file_name()?
            .to_string_lossy()
            .into_owned(),
    )
}

static SAVED_SOURCE: Mutex<Source> = Mutex::new(Source::Direct);

/// Applied by the reader thread at its next poll, after a successful save.
pub(crate) fn set_source(source: Source) {
    *SAVED_SOURCE.lock().unwrap_or_else(|p| p.into_inner()) = source;
}

/// Home's offer to switch to Steam Input, made at most once per run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SteamOffer {
    Off,
    /// The saved source is Direct: watching for a controller only Steam has.
    Waiting,
    Open,
}

static STEAM_OFFER: Mutex<SteamOffer> = Mutex::new(SteamOffer::Off);

fn steam_offer() -> SteamOffer {
    *STEAM_OFFER.lock().unwrap_or_else(|p| p.into_inner())
}

fn set_steam_offer(offer: SteamOffer) {
    *STEAM_OFFER.lock().unwrap_or_else(|p| p.into_inner()) = offer;
}

/// Call once the saved source is known: until then Direct is only a default.
pub(crate) fn watch_for_steam_only() {
    if source_override().is_none() {
        set_steam_offer(SteamOffer::Waiting);
    }
}

/// On the UI thread, for [`Navigation::OfferSteam`]. `show` returns false
/// while the UI has something else up, and the next scan asks again.
pub fn show_steam_offer(show: impl FnOnce() -> bool) {
    if steam_offer() == SteamOffer::Waiting && show() {
        info!("Direct found no controller but Steam Input has one, offering to switch");
        set_steam_offer(SteamOffer::Open);
    }
}

pub(crate) fn close_steam_offer() {
    set_steam_offer(SteamOffer::Off);
}

/// The controller that Direct ignores has to be able to answer the offer.
fn source_during(offer: SteamOffer, source: Source) -> Source {
    if offer == SteamOffer::Open && source == Source::Direct {
        Source::Steam
    } else {
        source
    }
}

/// `ignored`: Steam controllers the last scan left out. A direct controller
/// another process holds exclusively (InputPlumber) never reports anything.
fn steam_only(source: Source, ignored: usize, pads: &[Pad]) -> bool {
    source == Source::Direct
        && ignored > 0
        && pads
            .iter()
            .all(|pad| pad.grab_error == Some(io::ErrorKind::ResourceBusy))
}

/// An explicit process override never changes the saved preference.
pub fn source_override() -> Option<Source> {
    static OVERRIDE: OnceLock<Option<Source>> = OnceLock::new();
    *OVERRIDE.get_or_init(|| match std::env::var("HESTIA_GAMEPAD_SOURCE").as_deref() {
        Ok("direct") => Some(Source::Direct),
        Ok("steam") => Some(Source::Steam),
        Ok("all") => Some(Source::All),
        Ok("auto") => Some(Source::Auto),
        Err(_) => None,
        Ok(other) => {
            log::warn!("unknown HESTIA_GAMEPAD_SOURCE={other:?}, using device settings");
            None
        }
    })
}

/// Choose from the complete set of readable gamepads, before assigning
/// any host slots. Remove old slots first when switching sources.
fn select_source(source: Source, pads: &mut Vec<Pad>, mut release: impl FnMut(&mut Pad)) -> usize {
    let direct = pads.iter().any(|pad| !pad.is_steam());
    let found = pads.len();
    pads.retain_mut(|pad| {
        let keep = match source {
            Source::Auto => !direct || !pad.is_steam(),
            Source::Direct => !pad.is_steam(),
            Source::Steam => pad.is_steam(),
            Source::All => true,
        };
        if !keep && pad.sent.is_some() {
            release(pad);
        }
        keep
    });
    found - pads.len()
}

impl Pad {
    fn is_steam(&self) -> bool {
        steam_virtual(self.identity.as_ref(), &self.name)
    }

    fn set_grab(&mut self, exclusive: bool) -> io::Result<()> {
        if exclusive == self.grabbed {
            return Ok(());
        }
        let request = ioc(IOC_WRITE, 0x90, std::mem::size_of::<libc::c_int>());
        // SAFETY: EVIOCGRAB takes a scalar flag, not an address.
        if unsafe { libc::ioctl(self.file.as_raw_fd(), request as _, libc::c_int::from(exclusive)) } < 0 {
            return Err(io::Error::last_os_error());
        }
        self.grabbed = exclusive;
        self.grab_error = None;
        info!(
            "controller exclusive access: {} ({})",
            if exclusive { "acquired" } else { "released" },
            self.path.display()
        );
        Ok(())
    }

    fn disconnect(&mut self) {
        self.set_rumble(0, 0);
        tester::record(self, tester::Event::Disconnected);
        platform::gamepad_gone(self.id);
    }

    /// Looks for the motion sensors while they may still be on their way.
    fn find_motion(&mut self) {
        let Some(deadline) = self.motion_deadline else { return };
        let last = Instant::now() >= deadline;
        match Motion::find(&self.path, self.identity.map(|id| id.vendor)) {
            Ok(Some(motion)) => {
                info!("controller {} has motion sensors", self.name);
                self.info.capabilities |= motion.capabilities();
                self.motion = Some(motion);
                self.motion_deadline = None;
                // The host chose a virtual controller without them. Connect
                // again, so that it can choose another.
                if self.sent.take().is_some() {
                    platform::gamepad_gone(self.id);
                }
            }
            Ok(None) if last => self.motion_deadline = None,
            Err(e) if last => {
                log::warn!("cannot read the motion sensors of {}: {e}", self.name);
                self.motion_deadline = None;
            }
            Ok(None) | Err(_) => {}
        }
    }

    fn read_motion(&mut self) {
        let id = self.id;
        if let Some(motion) = &mut self.motion {
            motion.read(platform::motion_rates(id), |sensor, value| {
                platform::gamepad_motion(id, sensor, value);
            });
        }
    }

    /// Opens `path` if it is a game controller.
    fn open(path: PathBuf) -> Result<Self, Skip> {
        let open = |write| {
            OpenOptions::new()
                .read(true)
                .write(write)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&path)
        };
        let (file, can_write) = match open(true) {
            Ok(f) => (f, true),
            Err(_) => (open(false)?, false),
        };
        let fd = file.as_raw_fd();
        let mut keys = [0u8; 0x300 / 8];
        // SAFETY: EVIOCGBIT fills at most `keys.len()` bytes.
        let n = unsafe {
            libc::ioctl(
                fd,
                ioc(IOC_READ, 0x20 + u64::from(EV_KEY), keys.len()) as _,
                keys.as_mut_ptr(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error().into());
        }
        if !has_bit(&keys, usize::from(padmap::BTN_SOUTH)) {
            return Err(Skip::NoSouthButton);
        }
        let mut name = [0u8; 128];
        // SAFETY: EVIOCGNAME writes a NUL-terminated name within the buffer.
        unsafe { libc::ioctl(fd, ioc(IOC_READ, 0x06, name.len()) as _, name.as_mut_ptr()) };
        let name = String::from_utf8_lossy(name.split(|&b| b == 0).next().unwrap_or_default()).into_owned();

        let mut abs = [0u8; 0x40 / 8];
        // SAFETY: as above, for the absolute axes.
        let n = unsafe {
            libc::ioctl(
                fd,
                ioc(IOC_READ, 0x20 + u64::from(EV_ABS), abs.len()) as _,
                abs.as_mut_ptr(),
            )
        };
        if !gamepad_capabilities(&keys, &abs) {
            if n < 0 {
                return Err(io::Error::last_os_error().into());
            }
            return Err(Skip::Incompatible);
        }
        let mut identity = libc::input_id {
            bustype: 0,
            vendor: 0,
            product: 0,
            version: 0,
        };
        let request = ioc(IOC_READ, 0x02, std::mem::size_of_val(&identity));
        // SAFETY: EVIOCGID writes one input_id into the provided buffer.
        let identity = (unsafe { libc::ioctl(fd, request as _, &mut identity) } >= 0).then_some(identity);

        let mut ranges = [None; 0x20];
        for axis in padmap::AXES {
            if !has_bit(&abs, usize::from(axis)) {
                continue;
            }
            if let Ok(info) = abs_info(fd, axis) {
                ranges[usize::from(axis)] = Some((info.minimum, info.maximum));
            }
        }
        let layout = Layout {
            xy_by_name: xy_by_name(identity.as_ref(), &name, driver(&path).as_deref()),
            hat_dpad: padmap::hat_is_dpad(ranges[usize::from(padmap::ABS_HAT0X)], has_dpad_buttons(&keys)),
            ..Layout::detect(|axis| ranges.get(usize::from(axis)).is_some_and(Option::is_some))
        };

        let mut ff = [0u8; 0x80 / 8];
        // SAFETY: as above, for force-feedback capabilities.
        unsafe {
            libc::ioctl(
                fd,
                ioc(IOC_READ, 0x20 + u64::from(EV_FF), ff.len()) as _,
                ff.as_mut_ptr(),
            )
        };
        let can_rumble = can_write && has_bit(&ff, usize::from(FF_RUMBLE));
        let mut info = identity.map_or_else(GamepadInfo::default, |id| GamepadInfo::from_usb(id.vendor, id.product));
        if layout.triggers.is_some() {
            info.capabilities |= capabilities::ANALOG_TRIGGERS;
        }
        if can_rumble {
            info.capabilities |= capabilities::RUMBLE;
        }
        for key in 0..(keys.len() * 8) {
            if has_bit(&keys, key) {
                info.supported_buttons |= layout.button(key as u16).unwrap_or(0);
            }
        }
        if has_bit(&abs, usize::from(padmap::ABS_HAT0X)) {
            info.supported_buttons |= buttons::LEFT | buttons::RIGHT;
        }
        if has_bit(&abs, usize::from(padmap::ABS_HAT0Y)) {
            info.supported_buttons |= buttons::UP | buttons::DOWN;
        }
        let mut pad = Self {
            info,
            file,
            path,
            name,
            identity,
            id: 0, // Assigned after source selection.
            layout,
            ranges,
            state: PadState::default(),
            sync_lost: false,
            sent: None,
            rumble: None,
            can_rumble,
            menu: Default::default(),
            away: false,
            grabbed: false,
            grab_error: None,
            motion: None,
            motion_deadline: Some(Instant::now() + MOTION_WAIT),
        };
        pad.sync_state()?;
        Ok(pad)
    }

    /// EVIOCGKEY and EVIOCGABS report the current state, including releases
    /// that may have been lost when the evdev queue overflowed.
    fn sync_state(&mut self) -> io::Result<()> {
        let fd = self.file.as_raw_fd();
        let mut keys = [0u8; 0x300 / 8];
        // SAFETY: EVIOCGKEY writes up to keys.len() bytes.
        if unsafe { libc::ioctl(fd, ioc(IOC_READ, 0x18, keys.len()) as _, keys.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut state = PadState::default();
        for code in padmap::BTN_SOUTH..=padmap::BTN_DPAD_RIGHT {
            if has_bit(&keys, usize::from(code)) {
                state.key(&self.layout, code, true);
            }
        }
        for axis in padmap::AXES {
            if let Some(range) = self.ranges[usize::from(axis)] {
                state.axis(&self.layout, axis, abs_info(fd, axis)?.value, range);
            }
        }
        self.state = state;
        Ok(())
    }

    /// Reads what's pending; false once the device is gone.
    fn read(&mut self, navigate: &impl Fn(Navigation)) -> bool {
        // SAFETY: input_event is plain old data.
        let mut events: [libc::input_event; 64] = unsafe { std::mem::zeroed() };
        'read: loop {
            // SAFETY: reads whole input_event structs into the buffer.
            let n = unsafe {
                libc::read(
                    self.file.as_raw_fd(),
                    events.as_mut_ptr().cast(),
                    std::mem::size_of_val(&events),
                )
            };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                return e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::Interrupted;
            }
            if n == 0 {
                return false;
            }
            let count = n as usize / std::mem::size_of::<libc::input_event>();
            for e in &events[..count] {
                if self.sync_lost {
                    if e.type_ == EV_SYN && e.code == SYN_REPORT {
                        match self.sync_state() {
                            Ok(()) => {
                                self.sync_lost = false;
                                tester::record(self, tester::Event::Resync);
                                self.report();
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                            Err(e) => {
                                debug!("controller resync failed on {}: {e}", self.path.display());
                                return false;
                            }
                        }
                        // The snapshot supersedes events already read in this batch.
                        continue 'read;
                    }
                    continue;
                }
                match e.type_ {
                    EV_KEY => {
                        self.state.key(&self.layout, e.code, e.value != 0);
                        if e.value != 2 {
                            tester::record(self, tester::Event::Key(e.code, e.value != 0));
                        }
                    }
                    EV_ABS => {
                        tester::record(self, tester::Event::Axis(e.code, e.value));
                        if let Some(Some(range)) = self.ranges.get(usize::from(e.code)) {
                            self.state.axis(&self.layout, e.code, e.value, *range);
                        }
                    }
                    EV_SYN if e.code == SYN_DROPPED => {
                        self.sync_lost = true;
                        self.menu = Default::default();
                    }
                    EV_SYN if e.code == SYN_REPORT => {
                        tester::record(self, tester::Event::Report);
                        let pressed = self.report();
                        if !platform::streaming()
                            && WINDOW_FOCUSED.load(Ordering::Acquire)
                            && let Some((buttons, stick, ..)) = self.sent
                            && let Some(action) =
                                self.menu
                                    .update(buttons, pressed, stick, tester::enabled(), Instant::now())
                        {
                            debug!("controller {} menu {action:?}", self.id);
                            navigate(action);
                        }
                    }
                    _ => {}
                }
            }
            if count < events.len() {
                return true;
            }
        }
    }

    /// Only live reports drive navigation. Initial and resync snapshots
    /// update the held buttons without turning them into menu actions.
    fn report(&mut self) -> u32 {
        let now = if self.away {
            Default::default()
        } else {
            self.state.snapshot()
        };
        if self.sent == Some(now) {
            return 0;
        }
        let previous = self.sent.replace(now);
        let (buttons, left, right, triggers) = now;
        platform::gamepad_state_with_info(self.id, self.info, buttons, left, right, triggers);
        previous.map_or(0, |(held, ..)| buttons & !held)
    }

    /// Starts, changes or stops the rumble (strong = low frequency motor).
    fn set_rumble(&mut self, low: u16, high: u16) {
        if !self.can_rumble {
            return;
        }
        let fd = self.file.as_raw_fd();
        if low == 0 && high == 0 {
            if let Some(id) = self.rumble {
                self.play(id, false);
            }
            return;
        }
        let mut effect = FfEffect {
            kind: FF_RUMBLE,
            id: self.rumble.unwrap_or(-1),
            // 0: plays until stopped or changed.
            replay_length: 0,
            ..FfEffect::default()
        };
        effect.u[0] = u64::from(low) | (u64::from(high) << 16);
        // SAFETY: EVIOCSFF reads (and updates the id of) a struct ff_effect.
        let request = ioc(IOC_WRITE, 0x80, std::mem::size_of::<FfEffect>());
        if unsafe { libc::ioctl(fd, request as _, &mut effect) } < 0 {
            debug!(
                "rumble upload failed on {}: {}",
                self.name,
                std::io::Error::last_os_error()
            );
            self.can_rumble = false;
            return;
        }
        self.rumble = Some(effect.id);
        self.play(effect.id, true);
    }

    fn play(&self, id: i16, on: bool) {
        // SAFETY: input_event is plain old data.
        let mut event: libc::input_event = unsafe { std::mem::zeroed() };
        event.type_ = EV_FF;
        event.code = id as u16;
        event.value = i32::from(on);
        // SAFETY: writes one whole input_event.
        unsafe {
            libc::write(
                self.file.as_raw_fd(),
                (&event as *const libc::input_event).cast(),
                std::mem::size_of::<libc::input_event>(),
            )
        };
    }
}

/// Watches for controllers on a thread of its own.
pub fn start() {
    start_with_navigation(|_| {});
}

/// The UI receives menu actions outside a stream.
pub fn start_with_navigation(navigate: impl Fn(Navigation) + Send + 'static) {
    let spawned = std::thread::Builder::new()
        .name("hestia-gamepads".into())
        .spawn(move || run(navigate));
    if let Err(e) = spawned {
        log::warn!("controller support unavailable: {e}");
    }
}

/// Why a scan did not keep a node it could open.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LeftOut {
    NoSouthButton,
    Incompatible,
    Source,
}

/// Inode and change time: a new device under the same name or new
/// permissions change them.
type Stamp = (u64, i64, i64);

fn stamp(node: &Path) -> Option<Stamp> {
    let node = std::fs::metadata(node).ok()?;
    Some((node.ino(), node.ctime(), node.ctime_nsec()))
}

/// The summary for the log, and how many gamepads `source` leaves out.
/// `known` remembers the nodes left out: closing one can take the kernel
/// many milliseconds, and no controller is read meanwhile.
fn scan(
    dir: &Path,
    pads: &mut Vec<Pad>,
    next_id: &mut i32,
    source: Source,
    known: &mut HashMap<PathBuf, (Stamp, LeftOut)>,
    open: impl Fn(PathBuf) -> Result<Pad, Skip>,
) -> (String, usize) {
    let dir = match std::fs::read_dir(dir) {
        Ok(dir) => dir,
        Err(e) => return (format!("cannot scan /dev/input ({e})"), 0),
    };
    // Unreadable nodes can also be keyboards or mice. Report counts only,
    // without identifying those devices or implying they are gamepads.
    let mut denied = 0;
    let mut failed = 0;
    let mut other = 0;
    let mut filtered = 0;
    let mut ignored = 0;
    let mut opened = Vec::new();
    // Auto needs the Steam controllers again once the last direct one is gone.
    let reconsider = source == Source::Auto && pads.iter().all(Pad::is_steam);
    for entry in dir {
        let Ok(entry) = entry else {
            failed += 1;
            continue;
        };
        let path = entry.path();
        let is_event = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("event"));
        if !is_event || pads.iter().any(|p| p.path == path) {
            continue;
        }
        let stamp = stamp(&path);
        let left_out = match known.remove(&path) {
            Some((at, why)) if Some(at) == stamp && !(reconsider && why == LeftOut::Source) => why,
            _ => match open(path.clone()) {
                Ok(pad) => {
                    pads.push(pad);
                    opened.push((path, stamp));
                    continue;
                }
                // Not remembered: a failed open costs nothing.
                Err(Skip::Io(e)) => {
                    if e.kind() == io::ErrorKind::PermissionDenied {
                        denied += 1;
                    } else {
                        failed += 1;
                    }
                    continue;
                }
                Err(Skip::NoSouthButton) => LeftOut::NoSouthButton,
                Err(Skip::Incompatible) => LeftOut::Incompatible,
            },
        };
        match left_out {
            LeftOut::NoSouthButton => other += 1,
            LeftOut::Incompatible => filtered += 1,
            LeftOut::Source => ignored += 1,
        }
        known.extend(stamp.map(|at| (path, (at, left_out))));
    }
    ignored += select_source(source, pads, Pad::disconnect);
    for (path, stamp) in opened {
        if !pads.iter().any(|p| p.path == path) {
            known.extend(stamp.map(|at| (path, (at, LeftOut::Source))));
        }
    }
    let steam = pads.iter().filter(|p| p.is_steam()).count();
    let skipped = if source == Source::Steam {
        "direct"
    } else {
        "Steam Input"
    };
    for pad in pads.iter_mut().filter(|p| p.sent.is_none()) {
        pad.id = *next_id;
        *next_id += 1;
        info!(
            "controller connected: {} ({}){}{}",
            pad.name,
            pad.path.display(),
            if pad.is_steam() { ", Steam Input" } else { "" },
            if pad.can_rumble { ", rumble" } else { "" },
        );
    }
    let summary = format!(
        "/dev/input scan found {} gamepads ({steam} Steam Input), source {source:?}, {ignored} {skipped} ignored, \
         {denied} nodes denied, {failed} I/O errors, {other} without BTN_SOUTH, {filtered} rejected by capability checks",
        pads.len()
    );
    (summary, ignored)
}

fn run(navigate: impl Fn(Navigation)) {
    hestia_core::stream::thread_priority::raise_current(
        "hestia-gamepads",
        hestia_core::stream::thread_priority::Role::Interactive,
    );
    let mut source = Source::default();
    let mut pads: Vec<Pad> = Vec::new();
    let mut known = HashMap::new();
    let mut next_id = 1;
    let mut scanned: Option<Instant> = None;
    let mut summary = String::new();
    let mut stream_serial = STREAM_SERIAL.load(Ordering::Acquire);
    let mut focused = false;
    loop {
        let current_serial = STREAM_SERIAL.load(Ordering::Acquire);
        let started = current_serial != stream_serial;
        stream_serial = current_serial;
        let offer = steam_offer();
        let requested = source_during(
            offer,
            source_override().unwrap_or_else(|| *SAVED_SOURCE.lock().unwrap_or_else(|p| p.into_inner())),
        );
        let changed = requested != source;
        source = requested;
        let rescan = changed || started || scanned.is_none_or(|at| at.elapsed() >= RESCAN);
        let mut ignored = 0;
        if rescan {
            if changed {
                known.clear();
            }
            let latest;
            (latest, ignored) = scan(
                Path::new("/dev/input"),
                &mut pads,
                &mut next_id,
                source,
                &mut known,
                Pad::open,
            );
            for pad in &mut pads {
                if started || changed {
                    pad.menu = Default::default();
                }
                if started {
                    pad.sent = None;
                }
                pad.find_motion();
                if pad.sent.is_none() {
                    pad.report();
                }
            }
            if latest != summary || started {
                info!("controller detection: {latest}");
                summary = latest;
            }
            scanned = Some(Instant::now());
        }
        let has_focus = WINDOW_FOCUSED.load(Ordering::Acquire);
        if has_focus != focused {
            // A held menu direction must not repeat across a window switch.
            for pad in &mut pads {
                pad.menu = Default::default();
            }
        }
        if rescan || has_focus != focused {
            // A direct device may survive the rescan into Auto or All.
            // Release its existing grab even when focus hasn't changed.
            let exclusive = source == Source::Direct && has_focus;
            pads.retain_mut(|pad| {
                if let Err(e) = pad.set_grab(exclusive) {
                    if !exclusive {
                        // Closing the fd also releases a kernel grab.
                        log::warn!("cannot release controller {}: {e}, closing it", pad.path.display());
                        pad.disconnect();
                        return false;
                    }
                    if !focused || pad.grab_error != Some(e.kind()) {
                        log::warn!(
                            "cannot acquire exclusive access to {}: {e}, continuing shared",
                            pad.path.display()
                        );
                    }
                    pad.grab_error = Some(e.kind());
                }
                true
            });
        }
        focused = has_focus;
        // After the grabs above, which tell whether a direct pad is usable.
        if offer == SteamOffer::Waiting && steam_only(source, ignored, &pads) {
            navigate(Navigation::OfferSteam);
        }
        tester::inventory(&pads, &summary);
        for (device, low, high) in RUMBLE.take() {
            for pad in pads.iter_mut().filter(|p| rumble_is_for(device, p.id)) {
                pad.set_rumble(low, high);
            }
        }
        if pads.is_empty() {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        for pad in &mut pads {
            if let Some(motion) = &mut pad.motion {
                motion.follow(platform::motion_rates(pad.id));
            }
        }
        // Every gamepad, then the motion sensors in use, then the wake for
        // rumble.
        let sensors: Vec<(usize, RawFd)> = pads
            .iter()
            .enumerate()
            .filter_map(|(i, pad)| Some((i, pad.motion.as_ref()?.fd()?)))
            .collect();
        let mut fds: Vec<libc::pollfd> = pads
            .iter()
            .map(|p| p.file.as_raw_fd())
            .chain(sensors.iter().map(|&(_, fd)| fd))
            .chain([RUMBLE.wake_fd()])
            .map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: `fds` is a valid array of pollfd for its length.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, POLL_MS) };
        if ready < 0 {
            continue;
        }
        // Before the events below: the window may have changed since.
        follow_window(&mut pads, WINDOW_LEFT.load(Ordering::Acquire));
        let (gamepad_fds, sensor_fds) = fds.split_at(pads.len());
        for (fd, &(i, _)) in sensor_fds.iter().zip(&sensors) {
            if fd.revents != 0 {
                pads[i].read_motion();
            }
        }
        let mut gone = Vec::new();
        for (i, fd) in gamepad_fds.iter().enumerate() {
            let broken = fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0;
            if broken || (fd.revents & libc::POLLIN != 0 && !pads[i].read(&navigate)) {
                gone.push(i);
            }
        }
        for i in gone.into_iter().rev() {
            let mut pad = pads.remove(i);
            info!("controller disconnected: {}", pad.name);
            pad.disconnect();
            // Reconsider a Steam-only fallback as soon as the last direct
            // pad goes away, without waiting for the periodic scan.
            scanned = None;
        }
        if focused && !platform::streaming() {
            let now = Instant::now();
            for pad in &mut pads {
                if let Some(action) = pad.menu.tick(now) {
                    debug!("controller {} menu {action:?}", pad.id);
                    navigate(action);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamepad::Controllers;
    use crate::padmap::{ABS_RX, ABS_RY, ABS_RZ, ABS_X, ABS_Y, ABS_Z};

    #[test]
    fn another_window_takes_the_controller() {
        use crate::padmap::{BTN_EAST, BTN_SOUTH};
        let mut pads = [pad(1, "pad")];
        let held = |pads: &[Pad; 1]| pads[0].sent.unwrap().0;
        let layout = pads[0].layout;
        pads[0].state.key(&layout, BTN_SOUTH, true);
        pads[0].report();
        assert_ne!(held(&pads), 0);
        follow_window(&mut pads, true);
        assert_eq!(held(&pads), 0, "let go");
        pads[0].state.key(&layout, BTN_EAST, true);
        assert_eq!(pads[0].report(), 0);
        assert_eq!(held(&pads), 0, "not for this window");
        // Back again: what is held now counts.
        pads[0].state.key(&layout, BTN_SOUTH, false);
        follow_window(&mut pads, false);
        let state = pads[0].state.snapshot();
        assert_eq!(pads[0].sent, Some(state));
        assert_ne!(state.0, 0);
    }

    #[test]
    fn only_a_window_that_had_the_focus_can_be_left() {
        // The only test that sets these.
        let left = || WINDOW_LEFT.load(Ordering::Acquire);
        set_window_focused(false);
        assert!(!left(), "no keyboard on this seat");
        set_window_focused(true);
        assert!(!left());
        set_window_focused(false);
        assert!(left());
        set_window_focused(true);
        assert!(!left());
    }

    pub(super) fn pad(id: i32, name: &str) -> Pad {
        let mut ranges = [None; 0x20];
        for axis in [ABS_X, ABS_Y, ABS_RX, ABS_RY] {
            ranges[axis as usize] = Some((-32768, 32767));
        }
        for axis in [ABS_Z, ABS_RZ] {
            ranges[axis as usize] = Some((0, 1023));
        }
        Pad {
            motion: None,
            motion_deadline: None,
            info: GamepadInfo::default(),
            file: std::fs::File::open("/dev/null").unwrap(),
            path: format!("/dev/input/event{id}").into(),
            name: name.into(),
            identity: None,
            id,
            layout: Layout::detect(|axis| ranges[axis as usize].is_some()),
            ranges,
            state: Default::default(),
            sync_lost: false,
            sent: None,
            rumble: None,
            can_rumble: false,
            menu: Default::default(),
            away: false,
            grabbed: false,
            grab_error: None,
        }
    }

    fn steam(id: i32) -> Pad {
        let mut pad = pad(id, "Microsoft X-Box 360 pad 0");
        pad.identity = Some(libc::input_id {
            bustype: 3,
            vendor: 0x28de,
            product: 0x11ff,
            version: 1,
        });
        pad
    }

    #[test]
    fn steam_virtual_product_does_not_hide_real_xbox_or_valve_hardware() {
        let mut p = steam(1);
        assert!(p.is_steam());
        let id = p.identity.as_mut().unwrap();
        id.vendor = 0x045e;
        id.product = 0x028e;
        assert!(!p.is_steam());
        let id = p.identity.as_mut().unwrap();
        id.vendor = 0x28de;
        id.product = 0x1205;
        p.name = "Steam Deck".into();
        assert!(!p.is_steam());
        assert!(pad(1, "Steam Virtual Gamepad (2)").is_steam());
        assert!(!pad(2, "Wireless Controller").is_steam());
    }

    #[test]
    fn xbox_and_steam_controllers_name_x_and_y() {
        let id = |vendor, product| {
            Some(libc::input_id {
                bustype: 3,
                vendor,
                product,
                version: 1,
            })
        };
        for (identity, name, driver, by_name) in [
            (id(0x28de, 0x11ff), "Microsoft X-Box 360 pad 0", None, true),
            (None, "Steam Virtual Gamepad", None, true),
            (id(0x28de, 0x1205), "Steam Deck", Some("hid-steam"), true),
            (id(0x045e, 0x028e), "Microsoft X-Box 360 pad", Some("xpad"), true),
            (id(0x045e, 0x0b13), "Xbox Wireless Controller", Some("microsoft"), true),
            (id(0x2dc8, 0x3106), "8BitDo Ultimate", Some("xpad"), true),
            (
                id(0x2dc8, 0x301b),
                "8BitDo Ultimate 2C Wireless",
                Some("hid-generic"),
                true,
            ),
            (id(0x2dc8, 0x6006), "8BitDo Pro 2", Some("hid-generic"), false),
            (id(0x045e, 0x02e0), "Xbox Wireless Controller", Some("microsoft"), false),
            (id(0x054c, 0x09cc), "Wireless Controller", Some("playstation"), false),
            (
                id(0x057e, 0x2009),
                "Nintendo Switch Pro Controller",
                Some("nintendo"),
                false,
            ),
            (None, "Generic gamepad", None, false),
        ] {
            assert_eq!(
                xy_by_name(identity.as_ref(), name, driver),
                by_name,
                "{name} {driver:?}"
            );
        }
    }

    #[test]
    fn auto_selects_all_direct_pads_before_any_reports_in_either_scan_order() {
        for reversed in [false, true] {
            let mut pads = vec![
                steam(1),
                pad(2, "Wireless Controller"),
                pad(3, "Wireless Controller"),
                steam(4),
            ];
            if reversed {
                pads.reverse();
            }
            assert_eq!(select_source(Source::Auto, &mut pads, |_| panic!("unused slot")), 2);
            assert_eq!(pads.len(), 2);
            assert!(pads.iter().all(|p| p.id == 2 || p.id == 3));
        }
    }

    #[test]
    fn hotplug_releases_the_steam_slot_before_assigning_the_direct_pad() {
        let mut slots = Controllers::new();
        let mut pads = vec![steam(1)];
        assert_eq!(select_source(Source::Auto, &mut pads, |_| panic!()), 0);
        pads[0].sent = Some(pads[0].state.snapshot());
        slots.set(1, 1, (0, 0), (0, 0), (0, 0)).unwrap();
        pads.push(pad(2, "Wireless Controller"));
        let mut released = Vec::new();
        select_source(Source::Auto, &mut pads, |old| {
            released.push(slots.remove(old.id).unwrap())
        });
        assert_eq!(released.len(), 1);
        assert_eq!((released[0].buttons, released[0].active_mask), (0, 0));
        let state = slots.set(pads[0].id, 0, (0, 0), (0, 0), (0, 0)).unwrap();
        assert_eq!((state.index, state.active_mask), (0, 1));
        assert_eq!(slots.device_of(0), Some(2));
        pads[0].sent = Some(pads[0].state.snapshot());
        pads.push(steam(3));
        assert_eq!(
            select_source(Source::Auto, &mut pads, |_| panic!("direct pad must stay connected")),
            1
        );
        assert_eq!(pads[0].id, 2);
    }

    #[test]
    fn steam_only_and_mixed_setups_can_keep_their_selected_inputs() {
        let mut virtual_only = vec![steam(1), steam(2)];
        assert_eq!(select_source(Source::Auto, &mut virtual_only, |_| panic!()), 0);
        assert_eq!(select_source(Source::Direct, &mut virtual_only, |_| panic!()), 2);
        let mut mixed = vec![pad(1, "Xbox"), steam(2)];
        assert_eq!(select_source(Source::All, &mut mixed, |_| panic!()), 0);
        assert_eq!(select_source(Source::Steam, &mut mixed, |_| panic!()), 1);
        assert_eq!(mixed[0].id, 2);
    }

    #[test]
    fn steam_is_offered_only_when_direct_has_nothing_usable() {
        let ignored = |pads: &mut Vec<Pad>| select_source(Source::Direct, pads, |_| panic!("unused slot"));
        let mut pads = vec![steam(1)];
        let left_out = ignored(&mut pads);
        assert!(steam_only(Source::Direct, left_out, &pads));
        assert!(!steam_only(Source::Auto, left_out, &pads));
        assert!(!steam_only(Source::Direct, 0, &[]));

        let mut pads = vec![steam(1), pad(2, "AYN Odin2 Gamepad")];
        let left_out = ignored(&mut pads);
        assert!(!steam_only(Source::Direct, left_out, &pads));
        // InputPlumber reads the physical pad exclusively.
        pads[0].grab_error = Some(io::ErrorKind::ResourceBusy);
        assert!(steam_only(Source::Direct, left_out, &pads));
    }

    /// A stand-in for /dev/input that counts how often each node is opened.
    struct Nodes {
        dir: PathBuf,
        opens: std::cell::RefCell<Vec<PathBuf>>,
        known: HashMap<PathBuf, (Stamp, LeftOut)>,
        pads: Vec<Pad>,
    }

    impl Nodes {
        fn new(test: &str, names: &[&str]) -> Self {
            let dir = std::env::temp_dir().join(format!("hestia-pads-{test}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            for name in names {
                std::fs::write(dir.join(name), "").unwrap();
            }
            Self {
                dir,
                opens: Default::default(),
                known: HashMap::new(),
                pads: Vec::new(),
            }
        }

        /// The nodes opened by one scan, and the gamepads left out.
        fn scan(&mut self, source: Source) -> (Vec<String>, usize, String) {
            let open = |path: PathBuf| {
                self.opens.borrow_mut().push(path.clone());
                let mut pad = match path.file_name().and_then(|n| n.to_str()).unwrap() {
                    "event0" => return Err(Skip::NoSouthButton),
                    "event1" => return Err(Skip::Incompatible),
                    "event2" => steam(0),
                    "event3" => pad(0, "Wireless Controller"),
                    _ => return Err(Skip::Io(io::ErrorKind::PermissionDenied.into())),
                };
                pad.path = path;
                Ok(pad)
            };
            let (summary, ignored) = scan(&self.dir, &mut self.pads, &mut 1, source, &mut self.known, open);
            let mut opened: Vec<_> = self
                .opens
                .take()
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect();
            opened.sort();
            (opened, ignored, summary)
        }
    }

    impl Drop for Nodes {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_node_left_out_is_opened_only_once() {
        let mut nodes = Nodes::new("once", &["event0", "event1", "event2", "event3", "event4"]);
        let (opened, ignored, first) = nodes.scan(Source::Direct);
        assert_eq!(opened, ["event0", "event1", "event2", "event3", "event4"]);
        assert_eq!(ignored, 1);
        // Only the denied node is tried again, and the counts stay the same.
        let (opened, ignored, second) = nodes.scan(Source::Direct);
        assert_eq!(opened, ["event4"]);
        assert_eq!(ignored, 1);
        assert_eq!(first, second);
    }

    #[test]
    fn a_replaced_node_or_new_permissions_are_noticed() {
        use std::os::unix::fs::PermissionsExt;
        // Longer than the file system's clock tick.
        let tick = || std::thread::sleep(Duration::from_millis(30));
        let mut nodes = Nodes::new("changed", &["event0", "event1", "event2"]);
        nodes.scan(Source::Direct);
        tick();
        let replaced = nodes.dir.join("event0");
        std::fs::remove_file(&replaced).unwrap();
        std::fs::write(&replaced, "").unwrap();
        assert_eq!(nodes.scan(Source::Direct).0, ["event0"]);
        tick();
        let node = nodes.dir.join("event1");
        std::fs::set_permissions(node, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(nodes.scan(Source::Direct).0, ["event1"]);
        assert!(nodes.scan(Source::Direct).0.is_empty());
    }

    #[test]
    fn auto_returns_to_the_steam_pad_it_left_out() {
        let mut nodes = Nodes::new("auto", &["event2", "event3"]);
        assert_eq!(nodes.scan(Source::Auto).1, 1);
        assert!(nodes.scan(Source::Auto).0.is_empty());
        nodes.pads.clear();
        std::fs::remove_file(nodes.dir.join("event3")).unwrap();
        assert_eq!(nodes.scan(Source::Auto).0, ["event2"]);
        assert!(nodes.pads[0].is_steam());
    }

    #[test]
    fn rumble_reaches_only_the_controller_it_is_for() {
        assert!(rumble_is_for(3, 3));
        assert!(!rumble_is_for(3, 4));
        assert!(!rumble_is_for(crate::gamepad::ON_SCREEN, 3));
        assert!(rumble_is_for(-1, 3) && rumble_is_for(-1, 4));
    }

    #[test]
    fn rumble_for_a_controller_that_went_away_is_dropped() {
        let _no_streams = platform::TEST_STREAMS.write().unwrap_or_else(|p| p.into_inner());
        let index = crate::gamepad::MAX_CONTROLLERS as u8 - 1;
        platform::rumble(index, 4321, 1234);
        assert!(!RUMBLE.take().iter().any(|&(_, low, high)| (low, high) == (4321, 1234)));
    }

    #[test]
    fn a_rumble_ends_the_poll_once() {
        let queue = RumbleQueue::new();
        let poll = |timeout| {
            let mut fd = libc::pollfd {
                fd: queue.wake_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            unsafe { libc::poll(&mut fd, 1, timeout) }
        };
        assert_eq!(poll(0), 0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                queue.push((7, 1, 2));
                queue.push((7, 0, 0));
            });
            assert_eq!(poll(5000), 1);
        });
        assert_eq!(queue.take(), [(7, 1, 2), (7, 0, 0)]);
        // Nothing left that would keep the thread spinning.
        assert_eq!(poll(0), 0);
    }

    #[test]
    fn steam_answers_the_offer_without_changing_other_sources() {
        use SteamOffer::{Off, Open, Waiting};
        assert_eq!(source_during(Open, Source::Direct), Source::Steam);
        assert_eq!(source_during(Open, Source::All), Source::All);
        assert_eq!(source_during(Waiting, Source::Direct), Source::Direct);
        assert_eq!(source_during(Off, Source::Direct), Source::Direct);
    }

    #[test]
    fn failure_to_grab_does_not_mark_the_pad_exclusive() {
        let mut p = pad(1, "Test controller");
        // The fixture uses /dev/null, so an ioctl must fail. A release
        // without a successful grab should never issue an ioctl.
        assert!(p.set_grab(true).is_err());
        assert!(!p.grabbed);
        assert!(p.set_grab(false).is_ok());
    }

    #[test]
    fn evdev_query_errors_are_distinct_from_incompatible_capabilities() {
        assert!(matches!(Pad::open("/dev/null".into()), Err(Skip::Io(_))));
    }

    #[test]
    fn distinguishes_gamepads_from_virtual_keyboards() {
        let mut keys = [0; 96];
        let set = |bits: &mut [u8], code: u16| bits[code as usize / 8] |= 1 << (code % 8);
        set(&mut keys, padmap::BTN_SOUTH);
        assert!(!gamepad_capabilities(&keys, &[]));
        assert!(gamepad_capabilities(&keys, &[3]));
        assert!(gamepad_capabilities(&keys, &[0, 0, 3]));
        for button in padmap::BTN_DPAD_UP..=padmap::BTN_DPAD_RIGHT {
            set(&mut keys, button);
        }
        assert!(gamepad_capabilities(&keys, &[]));
        // Every key code, with or without absolute pointer axes.
        assert!(!gamepad_capabilities(&[255; 96], &[]));
        assert!(!gamepad_capabilities(&[255; 96], &[3]));
        assert!(!gamepad_capabilities(&[255; 96], &[3, 0, 0, 0, 0, 0, 0, 0]));
    }
}
