//! Whether the Wayland compositor lets a program read the clipboard while
//! another window has the keyboard, and by which protocol (Linux). KWin,
//! Hyprland, Sway and niri do; GNOME doesn't.

use std::sync::mpsc::channel;
use std::time::Duration;

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, QueueHandle};

/// A protocol for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataControl {
    /// The one every clipboard tool knows, whether or not the standard one is
    /// offered too.
    Wlr,
    /// Only the standard one, as KWin since Plasma 6.5. Older tools don't
    /// know it.
    ExtOnly,
}

/// Asks the compositor of `WAYLAND_DISPLAY`. No answer counts as no protocol.
pub fn data_control() -> Option<DataControl> {
    let (tx, rx) = channel();
    // On a thread of its own: a compositor that hangs keeps that one only.
    let asked = std::thread::Builder::new()
        .name("hestia-data-control".into())
        .spawn(move || tx.send(Connection::connect_to_env().ok().and_then(|conn| offered_by(&conn))));
    asked.ok()?;
    rx.recv_timeout(Duration::from_millis(500)).ok()?
}

fn offered_by(conn: &Connection) -> Option<DataControl> {
    let (globals, _) = registry_queue_init::<Globals>(conn).ok()?;
    globals
        .contents()
        .with_list(|list| best_of(list.iter().map(|g| g.interface.as_str())))
}

fn best_of<'a>(interfaces: impl Iterator<Item = &'a str>) -> Option<DataControl> {
    let mut best = None;
    for interface in interfaces {
        match interface {
            "zwlr_data_control_manager_v1" => return Some(DataControl::Wlr),
            "ext_data_control_manager_v1" => best = Some(DataControl::ExtOnly),
            _ => {}
        }
    }
    best
}

struct Globals;

impl Dispatch<WlRegistry, GlobalListContents> for Globals {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    use wayland_protocols::ext::data_control::v1::server::ext_data_control_manager_v1::{
        self, ExtDataControlManagerV1,
    };
    use wayland_server::{Client, DataInit, Display, DisplayHandle, GlobalDispatch, New};

    use super::*;

    struct Server;

    impl GlobalDispatch<ExtDataControlManagerV1, ()> for Server {
        fn bind(
            _: &mut Self,
            _: &DisplayHandle,
            _: &Client,
            resource: New<ExtDataControlManagerV1>,
            _: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl wayland_server::Dispatch<ExtDataControlManagerV1, ()> for Server {
        fn request(
            _: &mut Self,
            _: &Client,
            _: &ExtDataControlManagerV1,
            _: ext_data_control_manager_v1::Request,
            _: &(),
            _: &DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
        }
    }

    fn ask(offers: bool) -> Option<DataControl> {
        let (server, client) = UnixStream::pair().unwrap();
        let (done, finished) = channel::<()>();
        let compositor = std::thread::spawn(move || {
            let mut display = Display::<Server>::new().unwrap();
            if offers {
                display
                    .handle()
                    .create_global::<Server, ExtDataControlManagerV1, _>(1, ());
            }
            display.handle().insert_client(server, Arc::new(())).unwrap();
            while finished.try_recv() == Err(std::sync::mpsc::TryRecvError::Empty) {
                display.dispatch_clients(&mut Server).unwrap();
                display.flush_clients().unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let answer = offered_by(&Connection::from_socket(client).unwrap());
        drop(done);
        compositor.join().unwrap();
        answer
    }

    #[test]
    fn tells_who_offers_it() {
        assert_eq!(ask(true), Some(DataControl::ExtOnly));
        assert_eq!(ask(false), None);
    }

    #[test]
    fn the_older_protocol_counts_when_both_are_offered() {
        const EXT: &str = "ext_data_control_manager_v1";
        const WLR: &str = "zwlr_data_control_manager_v1";
        for offered in [&["wl_seat", WLR][..], &[EXT, WLR], &[WLR, EXT]] {
            assert_eq!(best_of(offered.iter().copied()), Some(DataControl::Wlr));
        }
        assert_eq!(best_of([EXT, "wl_seat"].into_iter()), Some(DataControl::ExtOnly));
        assert_eq!(best_of(["wl_seat"].into_iter()), None);
    }
}
