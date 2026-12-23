//! The mode each screen is in, asked of the Wayland compositor (Linux).
//!
//! The kernel's connector list has no refresh rates, and an EDID only says
//! what the screen prefers. `wl_output` says what each screen runs at now.

use std::time::Duration;

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};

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

/// Every screen's current mode, from the compositor of `WAYLAND_DISPLAY`.
/// `Err` without one, or when it doesn't answer in time.
pub fn current_modes() -> Result<Vec<OutputMode>, String> {
    ask(TIMEOUT, || {
        Connection::connect_to_env().map_err(|e| format!("no Wayland session ({e})"))
    })
}

/// Asks on a thread of its own: Wayland's calls wait for as long as the
/// compositor takes, so a hung one keeps that thread and nothing else.
fn ask(
    timeout: Duration,
    connect: impl FnOnce() -> Result<Connection, String> + Send + 'static,
) -> Result<Vec<OutputMode>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("hestia-outputs".into())
        .spawn(move || {
            let _ = tx.send(connect().and_then(|conn| query(&conn)));
        })
        .map_err(|e| format!("could not ask the compositor ({e})"))?;
    rx.recv_timeout(timeout)
        .map_err(|_| "the compositor didn't answer".to_owned())?
}

fn query(conn: &Connection) -> Result<Vec<OutputMode>, String> {
    let (globals, mut queue) =
        registry_queue_init::<Outputs>(conn).map_err(|e| format!("reading the Wayland registry: {e}"))?;
    let qh = queue.handle();
    let found: Vec<(u32, u32)> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == "wl_output")
            .map(|g| (g.name, g.version))
            .collect()
    });
    let mut outputs = Outputs(vec![OutputMode::default(); found.len()]);
    for (index, (name, version)) in found.into_iter().enumerate() {
        // Version 4 names the output.
        let _: wl_output::WlOutput = globals.registry().bind(name, version.min(4), &qh, index);
    }
    queue
        .roundtrip(&mut outputs)
        .map_err(|e| format!("talking to the compositor: {e}"))?;
    outputs.0.retain(|o| o.width > 0 && o.height > 0);
    Ok(outputs.0)
}

struct Outputs(Vec<OutputMode>);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Outputs {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, usize> for Outputs {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.0.get_mut(*index) else { return };
        match event {
            wl_output::Event::Name { name } => output.name = name,
            // Older compositors also list the modes the screen is not in.
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                refresh,
            } if flags.contains(wl_output::Mode::Current) => {
                output.width = width.max(0) as u32;
                output.height = height.max(0) as u32;
                output.refresh = (refresh.max(0) as u32 + 500) / 1000; // from mHz
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use wayland_server::backend::ClientData;
    use wayland_server::protocol::wl_output::{self, Mode, WlOutput};
    use wayland_server::{Client, DataInit, Display, DisplayHandle, GlobalDispatch, New, Resource};

    use super::*;

    /// An output's version, name and `(current, width, height, mHz)` modes.
    type Screen = (u32, &'static str, Vec<(bool, i32, i32, i32)>);

    struct Server;
    struct NoData;
    impl ClientData for NoData {}

    impl GlobalDispatch<WlOutput, Screen> for Server {
        fn bind(
            _: &mut Self,
            _: &DisplayHandle,
            _: &Client,
            resource: New<WlOutput>,
            (_, name, modes): &Screen,
            data_init: &mut DataInit<'_, Self>,
        ) {
            let output = data_init.init(resource, ());
            for &(current, w, h, mhz) in modes {
                let flags = if current { Mode::Current } else { Mode::Preferred };
                output.mode(flags, w, h, mhz);
            }
            if output.version() >= 4 {
                output.name((*name).into());
            }
            output.done();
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

    fn modes_of(screens: Vec<Screen>) -> Vec<OutputMode> {
        let (server, client) = UnixStream::pair().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut display = Display::<Server>::new().unwrap();
            let mut handle = display.handle();
            for screen in screens {
                handle.create_global::<Server, WlOutput, Screen>(screen.0, screen);
            }
            handle.insert_client(server, Arc::new(NoData)).unwrap();
            while !stopped.load(Ordering::Relaxed) {
                display.dispatch_clients(&mut Server).unwrap();
                display.flush_clients().unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let modes = ask(Duration::from_secs(10), || {
            Connection::from_socket(client).map_err(|e| e.to_string())
        });
        stop.store(true, Ordering::Relaxed);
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
    fn a_compositor_that_never_answers_is_given_up_on() {
        // Connected, but nobody reads the other end.
        let (_server, client) = UnixStream::pair().unwrap();
        let asked = std::time::Instant::now();
        let modes = ask(Duration::from_millis(50), || {
            Connection::from_socket(client).map_err(|e| e.to_string())
        });
        assert_eq!(modes, Err("the compositor didn't answer".into()));
        assert!(asked.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn no_compositor_is_an_error() {
        let modes = ask(Duration::from_secs(10), || Err("no Wayland session".into()));
        assert_eq!(modes, Err("no Wayland session".into()));
    }
}
