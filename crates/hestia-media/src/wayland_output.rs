//! The mode each screen is in, asked of the Wayland compositor (Linux).
//!
//! The kernel's connector list has no refresh rates, and an EDID only says
//! what the screen prefers. `wl_output` says what each screen runs at now, and
//! the compositor tells of every screen plugged in, unplugged or set to
//! another mode.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};

/// A compositor answers in a few milliseconds. One that hangs costs this.
const TIMEOUT: Duration = Duration::from_millis(500);

/// One screen's current mode.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputMode {
    /// The connector ("DSI-1"), empty when the compositor doesn't name it.
    pub name: String,
    /// The panel's own pixels, before the compositor's rotation and scale.
    pub width: u32,
    pub height: u32,
    /// Hz, rounded (119.88 is 120); 0 when the compositor doesn't know it.
    pub refresh: u32,
}

/// Whether two names mean the same connector: GNOME calls the kernel's
/// "HDMI-A-1" "HDMI-1".
pub fn same_connector(a: &str, b: &str) -> bool {
    let plain = |name: &str| name.replacen("HDMI-A-", "HDMI-", 1);
    plain(a) == plain(b)
}

/// Every screen's current mode, kept up to date by the compositor.
pub struct Screens(Arc<Known>);

#[derive(Default)]
struct Known {
    /// `None` until the compositor answered.
    modes: Mutex<Option<Result<Vec<OutputMode>, String>>>,
    answered: Condvar,
}

impl Screens {
    /// Watches the compositor of `WAYLAND_DISPLAY`. `changed` runs on the
    /// watching thread after each change, not for the first answer.
    pub fn watch(changed: impl Fn() + Send + 'static) -> Self {
        Self::watch_on(
            || Connection::connect_to_env().map_err(|e| format!("no Wayland session ({e})")),
            changed,
        )
    }

    /// On a thread of its own: Wayland's calls wait for as long as the
    /// compositor takes, so a hung one keeps that thread and nothing else.
    fn watch_on(
        connect: impl FnOnce() -> Result<Connection, String> + Send + 'static,
        changed: impl Fn() + Send + 'static,
    ) -> Self {
        let known = Arc::new(Known::default());
        let watched = known.clone();
        let spawned = std::thread::Builder::new()
            .name("hestia-screens".into())
            .spawn(move || {
                let result = connect().and_then(|conn| {
                    follow(&conn, |modes| {
                        if watched.set(Ok(modes)) {
                            changed();
                        }
                    })
                });
                if let Err(e) = result {
                    watched.set(Err(e));
                }
            });
        if let Err(e) = spawned {
            known.set(Err(format!("could not watch the screens ({e})")));
        }
        Self(known)
    }

    /// The modes now. Waits only for the first answer, and not for long.
    /// `Err` without a compositor, or when it doesn't answer in time.
    pub fn modes(&self) -> Result<Vec<OutputMode>, String> {
        self.modes_within(TIMEOUT)
    }

    fn modes_within(&self, timeout: Duration) -> Result<Vec<OutputMode>, String> {
        let modes = self.0.modes.lock().unwrap_or_else(|p| p.into_inner());
        let (modes, _) = self
            .0
            .answered
            .wait_timeout_while(modes, timeout, |modes| modes.is_none())
            .unwrap_or_else(|p| p.into_inner());
        modes
            .clone()
            .unwrap_or_else(|| Err("the compositor didn't answer".into()))
    }
}

impl Known {
    /// Whether that changed an earlier answer.
    fn set(&self, modes: Result<Vec<OutputMode>, String>) -> bool {
        let mut known = self.modes.lock().unwrap_or_else(|p| p.into_inner());
        let changed = known.as_ref().is_some_and(|old| *old != modes);
        *known = Some(modes);
        self.answered.notify_all();
        changed
    }
}

/// Hands `tell` the screens' modes, now and after each event, for as long as
/// the compositor is there.
fn follow(conn: &Connection, mut tell: impl FnMut(Vec<OutputMode>)) -> Result<(), String> {
    let (globals, mut queue) =
        registry_queue_init::<Outputs>(conn).map_err(|e| format!("reading the Wayland registry: {e}"))?;
    let qh = queue.handle();
    let mut outputs = Outputs::default();
    globals.contents().with_list(|list| {
        for global in list
            .iter()
            .filter(|g| g.interface == wl_output::WlOutput::interface().name)
        {
            outputs.add(globals.registry(), global.name, global.version, &qh);
        }
    });
    queue
        .roundtrip(&mut outputs)
        .map_err(|e| format!("talking to the compositor: {e}"))?;
    loop {
        tell(outputs.modes());
        queue
            .blocking_dispatch(&mut outputs)
            .map_err(|e| format!("the compositor is gone: {e}"))?;
    }
}

/// The screens by their global's name, oldest first.
#[derive(Default)]
struct Outputs(BTreeMap<u32, Output>);

struct Output {
    proxy: wl_output::WlOutput,
    /// What the compositor said since its last "done".
    pending: OutputMode,
    current: OutputMode,
}

impl Outputs {
    fn add(&mut self, registry: &wl_registry::WlRegistry, name: u32, version: u32, qh: &QueueHandle<Self>) {
        // Version 4 names the output.
        let output = Output {
            proxy: registry.bind(name, version.min(4), qh, name),
            pending: OutputMode::default(),
            current: OutputMode::default(),
        };
        self.0.insert(name, output);
    }

    fn modes(&self) -> Vec<OutputMode> {
        let on = |mode: &&OutputMode| mode.width > 0 && mode.height > 0;
        self.0.values().map(|o| &o.current).filter(on).cloned().collect()
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Outputs {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == wl_output::WlOutput::interface().name => state.add(registry, name, version, qh),
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(output) = state.0.remove(&name)
                    && output.proxy.version() >= 3
                {
                    output.proxy.release();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Outputs {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.0.get_mut(name) else { return };
        match event {
            wl_output::Event::Name { name } => output.pending.name = name,
            // Older compositors also list the modes the screen is not in.
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                refresh,
            } if flags.contains(wl_output::Mode::Current) => {
                output.pending.width = width.max(0) as u32;
                output.pending.height = height.max(0) as u32;
                output.pending.refresh = (refresh.max(0) as u32 + 500) / 1000; // from mHz
            }
            wl_output::Event::Done => output.current = output.pending.clone(),
            _ => {}
        }
        // Version 1 has no "done".
        if proxy.version() < 2 {
            output.current = output.pending.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::{RecvTimeoutError, Sender, channel};

    use wayland_server::backend::ClientData;
    use wayland_server::protocol::wl_output::{self, Mode, WlOutput};
    use wayland_server::{Client, DataInit, Display, DisplayHandle, GlobalDispatch, New, Resource};

    use super::*;

    /// An output's version, name and `(current, width, height, mHz)` modes.
    type Screen = (u32, &'static str, Vec<(bool, i32, i32, i32)>);

    /// Keeps what clients bound, to tell them of another mode.
    #[derive(Default)]
    struct Server(Vec<(&'static str, WlOutput)>);
    struct NoData;
    impl ClientData for NoData {}

    fn send(output: &WlOutput, name: &str, modes: &[(bool, i32, i32, i32)]) {
        for &(current, w, h, mhz) in modes {
            let flags = if current { Mode::Current } else { Mode::Preferred };
            output.mode(flags, w, h, mhz);
        }
        if output.version() >= 4 && !name.is_empty() {
            output.name(name.into());
        }
        if output.version() >= 2 {
            output.done();
        }
    }

    impl GlobalDispatch<WlOutput, Screen> for Server {
        fn bind(
            state: &mut Self,
            _: &DisplayHandle,
            _: &Client,
            resource: New<WlOutput>,
            (_, name, modes): &Screen,
            data_init: &mut DataInit<'_, Self>,
        ) {
            let output = data_init.init(resource, ());
            send(&output, name, modes);
            state.0.push((name, output));
        }
    }

    impl wayland_server::Dispatch<WlOutput, ()> for Server {
        fn request(
            _: &mut Self,
            _: &Client,
            _: &WlOutput,
            _: wl_output::Request,
            _: &(),
            _: &DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
        }
    }

    enum Do {
        Plug(Screen),
        Unplug(&'static str),
        SetMode(&'static str, (i32, i32, i32)),
        Quit,
    }

    /// A compositor with `screens`, and what to have it do next.
    fn compositor(screens: Vec<Screen>) -> (UnixStream, Sender<Do>, std::thread::JoinHandle<()>) {
        let (server, client) = UnixStream::pair().unwrap();
        let (tx, todo) = channel();
        let thread = std::thread::spawn(move || {
            let mut display = Display::<Server>::new().unwrap();
            let handle = display.handle();
            let mut state = Server::default();
            let mut globals = Vec::new();
            let mut plug = |screen: Screen| {
                globals.push((
                    screen.1,
                    handle.create_global::<Server, WlOutput, Screen>(screen.0, screen.clone()),
                ));
                globals.clone()
            };
            let mut known = Vec::new();
            for screen in screens {
                known = plug(screen);
            }
            display.handle().insert_client(server, Arc::new(NoData)).unwrap();
            loop {
                display.dispatch_clients(&mut state).unwrap();
                let _ = display.flush_clients();
                match todo.recv_timeout(Duration::from_millis(1)) {
                    Ok(Do::Plug(screen)) => known = plug(screen),
                    Ok(Do::Unplug(name)) => {
                        let (_, id) = known.iter().find(|(n, _)| *n == name).unwrap();
                        display.handle().disable_global::<Server>(id.clone());
                    }
                    Ok(Do::SetMode(name, (w, h, mhz))) => {
                        let (_, output) = state.0.iter().find(|(n, _)| *n == name).unwrap();
                        send(output, "", &[(true, w, h, mhz)]);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Ok(Do::Quit) | Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        });
        (client, tx, thread)
    }

    fn watch(client: UnixStream, changed: impl Fn() + Send + 'static) -> Screens {
        Screens::watch_on(|| Connection::from_socket(client).map_err(|e| e.to_string()), changed)
    }

    const LONG: Duration = Duration::from_secs(10);

    fn modes_of(screens: Vec<Screen>) -> Vec<OutputMode> {
        let (client, todo, thread) = compositor(screens);
        let modes = watch(client, || {}).modes_within(LONG);
        todo.send(Do::Quit).unwrap();
        thread.join().unwrap();
        modes.unwrap()
    }

    fn mode(name: &str, width: u32, height: u32, refresh: u32) -> OutputMode {
        OutputMode {
            name: name.into(),
            width,
            height,
            refresh,
        }
    }

    #[test]
    fn reads_the_current_mode_of_each_screen() {
        let modes = modes_of(vec![
            (4, "DSI-1", vec![(true, 1752, 2800, 120_000)]),
            // Lists modes it is not in, on both sides of the one it is in.
            (
                3,
                "",
                vec![
                    (false, 3840, 2160, 30_000),
                    (true, 1920, 1080, 119_880),
                    (false, 1280, 720, 60_000),
                ],
            ),
            (4, "HDMI-A-1", vec![(true, 1920, 1080, 59_940)]),
            (4, "WL-1", vec![(true, 1280, 720, 0)]),
            // Off: no mode at all.
            (4, "DP-2", vec![]),
        ]);
        assert_eq!(
            modes,
            [
                mode("DSI-1", 1752, 2800, 120),
                mode("", 1920, 1080, 120),
                mode("HDMI-A-1", 1920, 1080, 60),
                mode("WL-1", 1280, 720, 0),
            ]
        );
    }

    #[test]
    fn tells_of_a_screen_plugged_in_unplugged_or_set_to_another_mode() {
        let laptop = || mode("eDP-1", 1920, 1080, 60);
        let (client, todo, thread) = compositor(vec![(4, "eDP-1", vec![(true, 1920, 1080, 60_000)])]);
        let (tx, changed) = channel();
        let screens = watch(client, move || tx.send(()).unwrap());
        assert_eq!(screens.modes_within(LONG), Ok(vec![laptop()]));
        let after = |what| {
            todo.send(what).unwrap();
            changed.recv_timeout(LONG).unwrap();
            screens.modes().unwrap()
        };
        let tv = (4, "HDMI-A-1", vec![(true, 3840, 2160, 60_000)]);
        assert_eq!(after(Do::Plug(tv)), [laptop(), mode("HDMI-A-1", 3840, 2160, 60)]);
        assert_eq!(
            after(Do::SetMode("HDMI-A-1", (2560, 1440, 119_880))),
            [laptop(), mode("HDMI-A-1", 2560, 1440, 120)]
        );
        assert_eq!(after(Do::Unplug("eDP-1")), [mode("HDMI-A-1", 2560, 1440, 120)]);
        // One change each.
        assert!(changed.try_recv().is_err());
        todo.send(Do::Quit).unwrap();
        thread.join().unwrap();
        // The compositor is gone, and with it what it said.
        let _ = changed.recv_timeout(Duration::from_millis(200));
        let gone = std::time::Instant::now();
        while screens.modes().is_ok() && gone.elapsed() < LONG {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(screens.modes().is_err());
    }

    #[test]
    fn an_old_compositor_without_done_is_understood() {
        let modes = modes_of(vec![(1, "", vec![(true, 1280, 1024, 75_000)])]);
        assert_eq!(modes, [mode("", 1280, 1024, 75)]);
    }

    #[test]
    fn a_compositor_that_never_answers_is_given_up_on() {
        // Connected, but nobody reads the other end.
        let (_server, client) = UnixStream::pair().unwrap();
        let screens = watch(client, || {});
        let asked = std::time::Instant::now();
        let modes = screens.modes_within(Duration::from_millis(50));
        assert_eq!(modes, Err("the compositor didn't answer".into()));
        assert!(asked.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn no_compositor_is_an_error() {
        let screens = Screens::watch_on(|| Err("no Wayland session".into()), || {});
        assert_eq!(screens.modes_within(LONG), Err("no Wayland session".into()));
    }

    #[test]
    fn gnome_and_the_kernel_name_the_same_connector() {
        for name in ["HDMI-1", "HDMI-A-1"] {
            assert!(same_connector("HDMI-A-1", name));
        }
        for name in ["HDMI-2", "HDMI-B-1", "DP-1", ""] {
            assert!(!same_connector("HDMI-A-1", name));
        }
        assert!(same_connector("eDP-1", "eDP-1"));
        assert!(!same_connector("eDP-1", "DP-1"));
    }
}
