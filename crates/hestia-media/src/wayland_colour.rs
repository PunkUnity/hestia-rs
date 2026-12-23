//! What the Wayland compositor offers for HDR video (Linux).
//!
//! HDR video on Linux reaches the screen through a surface whose colour the
//! compositor is told: `wp_color_management_v1` describes it as PQ-encoded
//! BT.2020, and the compositor maps it to each output. This only asks: which
//! transfer functions, primaries and description features the compositor
//! takes, and what each output currently reports (an output with HDR on in
//! the compositor's display settings reports PQ, or a peak brightness above
//! SDR's). Nothing is shown and no surface is made, so it runs once, on any
//! thread, on a connection of its own.

use std::fmt::Write as _;

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_output_v1::{self, WpColorManagementOutputV1},
    wp_color_manager_v1::{self, Feature, Primaries, RenderIntent, TransferFunction, WpColorManagerV1},
    wp_image_description_info_v1::{self, WpImageDescriptionInfoV1},
    wp_image_description_v1::{self, WpImageDescriptionV1},
};

/// The compositor's answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColourManagement {
    /// `wp_color_manager_v1`'s version, `None` when the compositor has none.
    pub version: Option<u32>,
    pub features: Vec<Feature>,
    pub transfer_functions: Vec<TransferFunction>,
    pub primaries: Vec<Primaries>,
    pub intents: Vec<RenderIntent>,
    pub outputs: Vec<OutputColour>,
}

/// What one output reports as its current image description.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputColour {
    pub name: String,
    pub transfer_function: Option<TransferFunction>,
    pub primaries: Option<Primaries>,
    /// Minimum (0.0001 cd/m² units), maximum and reference luminance
    /// (cd/m²) of the description's transfer function.
    pub luminances: Option<(u32, u32, u32)>,
    /// The output's own minimum (0.0001 cd/m²) and maximum (cd/m²).
    pub target_luminance: Option<(u32, u32)>,
    /// Why the output gave no description.
    pub failed: Option<String>,
}

impl OutputColour {
    /// The output's description is PQ: the compositor treats it as HDR now.
    /// (Its peak brightness is reported beside this, not guessed from.)
    pub fn hdr(&self) -> bool {
        self.transfer_function == Some(TransferFunction::St2084Pq)
    }
}

impl ColourManagement {
    /// Asks the compositor of `WAYLAND_DISPLAY`. `Err` when there is no
    /// Wayland session or the connection fails.
    pub fn query() -> Result<Self, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("no Wayland session ({e})"))?;
        Self::query_on(&conn)
    }

    fn query_on(conn: &Connection) -> Result<Self, String> {
        let (globals, mut queue) =
            registry_queue_init::<Query>(conn).map_err(|e| format!("reading the Wayland registry: {e}"))?;
        let qh = queue.handle();
        let mut query = Query::default();
        let Ok(manager) = globals.bind::<WpColorManagerV1, _, _>(&qh, 1..=1, ()) else {
            return Ok(Self::default());
        };
        query.result.version = Some(manager.version());
        let outputs: Vec<(u32, u32)> = globals.contents().with_list(|list| {
            list.iter()
                .filter(|g| g.interface == "wl_output")
                .map(|g| (g.name, g.version))
                .collect()
        });
        let mut descriptions = Vec::new();
        for (index, (name, version)) in outputs.into_iter().enumerate() {
            let output: wl_output::WlOutput = globals.registry().bind(name, version.min(4), &qh, index);
            query.result.outputs.push(OutputColour {
                name: format!("output {}", index + 1),
                ..OutputColour::default()
            });
            let cm_output = manager.get_output(&output, &qh, index);
            descriptions.push((output, cm_output.get_image_description(&qh, index), cm_output));
        }
        let round = |queue: &mut wayland_client::EventQueue<Query>, query: &mut Query| {
            queue
                .roundtrip(query)
                .map(|_| ())
                .map_err(|e| format!("talking to the compositor: {e}"))
        };
        // The manager's capabilities, output names and descriptions' readiness.
        round(&mut queue, &mut query)?;
        let mut infos = Vec::new();
        for (index, (_, description, _)) in descriptions.iter().enumerate() {
            if query.ready.contains(&index) {
                infos.push(description.get_information(&qh, index));
            }
        }
        round(&mut queue, &mut query)?;
        for info in infos {
            drop(info);
        }
        for (output, description, cm_output) in descriptions {
            description.destroy();
            cm_output.destroy();
            if output.version() >= 3 {
                output.release();
            }
        }
        manager.destroy();
        let _ = conn.flush();
        Ok(query.result)
    }

    /// Everything the Linux HDR video path needs from the compositor: a
    /// description it can be told (parametric, or the one-call BT.2100), PQ,
    /// BT.2020 and the perceptual intent.
    pub fn takes_hdr_video(&self) -> bool {
        self.version.is_some()
            && (self.features.contains(&Feature::Parametric) || self.features.contains(&Feature::WindowsBt2100))
            && self.transfer_functions.contains(&TransferFunction::St2084Pq)
            && self.primaries.contains(&Primaries::Bt2020)
            && self.intents.contains(&RenderIntent::Perceptual)
    }

    /// One line for logs and reports.
    pub fn summary(&self) -> String {
        let Some(version) = self.version else {
            return "the compositor has no colour management (wp_color_manager_v1)".into();
        };
        let mut s = format!(
            "wp_color_manager_v1 v{version}; {}; features {:?}; transfer functions {:?}; primaries {:?}",
            if self.takes_hdr_video() {
                "takes PQ BT.2020 video"
            } else {
                "does not take PQ BT.2020 video"
            },
            self.features,
            self.transfer_functions,
            self.primaries,
        );
        for o in &self.outputs {
            let _ = write!(s, "; {}: ", o.name);
            if let Some(why) = &o.failed {
                let _ = write!(s, "no description ({why})");
                continue;
            }
            let _ = write!(
                s,
                "{} ({:?}, {:?}",
                if o.hdr() { "HDR" } else { "SDR" },
                o.transfer_function,
                o.primaries
            );
            if let Some((_, max)) = o.target_luminance {
                let _ = write!(s, ", peak {max} cd/m²");
            }
            s.push(')');
        }
        s
    }
}

/// Whether HDR video can be shown now: the compositor takes PQ BT.2020
/// video and a screen is in HDR mode. `Err` says what is missing, for the
/// log and report.
pub fn hdr_screen() -> Result<(), String> {
    ColourManagement::query()?.hdr_screen()
}

impl ColourManagement {
    /// See [`hdr_screen`].
    pub fn hdr_screen(&self) -> Result<(), String> {
        if self.version.is_none() {
            return Err("HDR needs colour management, which this compositor doesn't offer".into());
        }
        if !self.takes_hdr_video() {
            return Err(format!(
                "the compositor doesn't take PQ BT.2020 video ({})",
                self.summary()
            ));
        }
        if !self.outputs.iter().any(OutputColour::hdr) {
            return Err("no screen is in HDR mode (turn HDR on in the display settings)".into());
        }
        Ok(())
    }
}

static CHECKED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
static STARTED: std::sync::Once = std::sync::Once::new();

/// Asks the compositor once, on a thread of its own, and logs the answer;
/// [`checked`] has it afterwards. Later calls do nothing.
pub fn check_in_background() {
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("hestia-hdr-probe".into()).spawn(|| {
            let summary = match ColourManagement::query() {
                Ok(c) => c.summary(),
                Err(e) => e,
            };
            log::info!("HDR video: compositor: {summary}");
            let _ = CHECKED.set(summary);
        });
        if let Err(e) = spawned {
            log::warn!("HDR video: could not ask the compositor ({e})");
        }
    });
}

/// The compositor's answer from [`check_in_background`], once it came.
pub fn checked() -> Option<&'static str> {
    CHECKED.get().map(String::as_str)
}

#[derive(Default)]
struct Query {
    result: ColourManagement,
    /// Outputs whose description is ready to be read.
    ready: Vec<usize>,
}

impl Query {
    fn output(&mut self, index: usize) -> Option<&mut OutputColour> {
        self.result.outputs.get_mut(index)
    }
}

fn known<T>(value: WEnum<T>) -> Option<T> {
    match value {
        WEnum::Value(v) => Some(v),
        WEnum::Unknown(_) => None,
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Query {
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

impl Dispatch<WpColorManagerV1, ()> for Query {
    fn event(
        state: &mut Self,
        _: &WpColorManagerV1,
        event: wp_color_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let r = &mut state.result;
        match event {
            wp_color_manager_v1::Event::SupportedIntent { render_intent } => r.intents.extend(known(render_intent)),
            wp_color_manager_v1::Event::SupportedFeature { feature } => r.features.extend(known(feature)),
            wp_color_manager_v1::Event::SupportedTfNamed { tf } => r.transfer_functions.extend(known(tf)),
            wp_color_manager_v1::Event::SupportedPrimariesNamed { primaries } => r.primaries.extend(known(primaries)),
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for Query {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(o) = state.output(*index)
        {
            o.name = name;
        }
    }
}

impl Dispatch<WpColorManagementOutputV1, usize> for Query {
    fn event(
        _: &mut Self,
        _: &WpColorManagementOutputV1,
        _: wp_color_management_output_v1::Event,
        _: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpImageDescriptionV1, usize> for Query {
    fn event(
        state: &mut Self,
        _: &WpImageDescriptionV1,
        event: wp_image_description_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_image_description_v1::Event::Ready { .. } | wp_image_description_v1::Event::Ready2 { .. } => {
                state.ready.push(*index);
            }
            wp_image_description_v1::Event::Failed { msg, .. } => {
                if let Some(o) = state.output(*index) {
                    o.failed = Some(msg);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionInfoV1, usize> for Query {
    fn event(
        state: &mut Self,
        _: &WpImageDescriptionInfoV1,
        event: wp_image_description_info_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = state.output(*index) else { return };
        match event {
            wp_image_description_info_v1::Event::TfNamed { tf } => o.transfer_function = known(tf),
            wp_image_description_info_v1::Event::PrimariesNamed { primaries } => o.primaries = known(primaries),
            wp_image_description_info_v1::Event::Luminances {
                min_lum,
                max_lum,
                reference_lum,
            } => o.luminances = Some((min_lum, max_lum, reference_lum)),
            wp_image_description_info_v1::Event::TargetLuminance { min_lum, max_lum } => {
                o.target_luminance = Some((min_lum, max_lum));
            }
            // An ICC file arrives as a descriptor; dropping it closes it.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A compositor with colour management and one HDR output, in-process.
    mod compositor {
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::thread::JoinHandle;
        use std::time::Duration;

        use wayland_protocols::wp::color_management::v1::server::{
            wp_color_management_output_v1::{self as cm_output, WpColorManagementOutputV1},
            wp_color_manager_v1::{
                self as manager, Feature, Primaries, RenderIntent, TransferFunction, WpColorManagerV1,
            },
            wp_image_description_info_v1::WpImageDescriptionInfoV1,
            wp_image_description_v1::{self as description, WpImageDescriptionV1},
        };
        use wayland_server::backend::ClientData;
        use wayland_server::protocol::wl_output::{self, WlOutput};
        use wayland_server::{Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource};

        /// Information objects to answer once their request is handled
        /// (`done` destroys one, which a request handler may not do to the
        /// object it creates).
        #[derive(Default)]
        struct Server {
            pending: Vec<WpImageDescriptionInfoV1>,
        }
        struct NoData;
        impl ClientData for NoData {}

        impl GlobalDispatch<WpColorManagerV1, ()> for Server {
            fn bind(
                _: &mut Self,
                _: &DisplayHandle,
                _: &Client,
                resource: New<WpColorManagerV1>,
                _: &(),
                data_init: &mut DataInit<'_, Self>,
            ) {
                let m = data_init.init(resource, ());
                m.supported_intent(RenderIntent::Perceptual);
                m.supported_feature(Feature::Parametric);
                m.supported_feature(Feature::SetMasteringDisplayPrimaries);
                m.supported_tf_named(TransferFunction::Srgb);
                m.supported_tf_named(TransferFunction::St2084Pq);
                m.supported_primaries_named(Primaries::Srgb);
                m.supported_primaries_named(Primaries::Bt2020);
                m.done();
            }
        }

        impl Dispatch<WpColorManagerV1, ()> for Server {
            fn request(
                _: &mut Self,
                _: &Client,
                _: &WpColorManagerV1,
                request: manager::Request,
                _: &(),
                _: &DisplayHandle,
                data_init: &mut DataInit<'_, Self>,
            ) {
                if let manager::Request::GetOutput { id, .. } = request {
                    data_init.init(id, ());
                }
            }
        }

        impl Dispatch<WpColorManagementOutputV1, ()> for Server {
            fn request(
                _: &mut Self,
                _: &Client,
                _: &WpColorManagementOutputV1,
                request: cm_output::Request,
                _: &(),
                _: &DisplayHandle,
                data_init: &mut DataInit<'_, Self>,
            ) {
                if let cm_output::Request::GetImageDescription { image_description } = request {
                    data_init.init(image_description, ()).ready(7);
                }
            }
        }

        impl Dispatch<WpImageDescriptionV1, ()> for Server {
            fn request(
                server: &mut Self,
                _: &Client,
                _: &WpImageDescriptionV1,
                request: description::Request,
                _: &(),
                _: &DisplayHandle,
                data_init: &mut DataInit<'_, Self>,
            ) {
                if let description::Request::GetInformation { information } = request {
                    server.pending.push(data_init.init(information, ()));
                }
            }
        }

        impl Dispatch<WpImageDescriptionInfoV1, ()> for Server {
            fn request(
                _: &mut Self,
                _: &Client,
                _: &WpImageDescriptionInfoV1,
                _: wayland_protocols::wp::color_management::v1::server::wp_image_description_info_v1::Request,
                _: &(),
                _: &DisplayHandle,
                _: &mut DataInit<'_, Self>,
            ) {
            }
        }

        impl GlobalDispatch<WlOutput, ()> for Server {
            fn bind(
                _: &mut Self,
                _: &DisplayHandle,
                _: &Client,
                resource: New<WlOutput>,
                _: &(),
                data_init: &mut DataInit<'_, Self>,
            ) {
                let output = data_init.init(resource, ());
                if output.version() >= 4 {
                    output.name("DP-1".into());
                }
                output.done();
            }
        }

        impl Dispatch<WlOutput, ()> for Server {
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

        /// Serves one client on `socket` until `stop`.
        pub fn serve(socket: UnixStream, colour: bool, stop: Arc<AtomicBool>) -> JoinHandle<()> {
            std::thread::spawn(move || {
                let mut display = Display::<Server>::new().unwrap();
                let mut handle = display.handle();
                if colour {
                    handle.create_global::<Server, WpColorManagerV1, ()>(1, ());
                }
                handle.create_global::<Server, WlOutput, ()>(4, ());
                handle.insert_client(socket, Arc::new(NoData)).unwrap();
                let mut server = Server::default();
                while !stop.load(Ordering::Relaxed) {
                    display.dispatch_clients(&mut server).unwrap();
                    for info in server.pending.drain(..) {
                        info.primaries_named(Primaries::Bt2020);
                        info.tf_named(TransferFunction::St2084Pq);
                        info.luminances(50, 10_000, 203);
                        info.target_luminance(5, 1000);
                        info.done();
                    }
                    display.flush_clients().unwrap();
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        }
    }

    fn query_compositor(colour: bool) -> ColourManagement {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = compositor::serve(server, colour, stop.clone());
        let conn = Connection::from_socket(client).unwrap();
        let result = ColourManagement::query_on(&conn).unwrap();
        stop.store(true, Ordering::Relaxed);
        thread.join().unwrap();
        result
    }

    #[test]
    fn reads_a_compositor_with_an_hdr_output() {
        let c = query_compositor(true);
        assert_eq!(c.version, Some(1));
        assert!(c.takes_hdr_video(), "{c:?}");
        assert_eq!(c.outputs.len(), 1);
        let o = &c.outputs[0];
        assert_eq!(o.name, "DP-1");
        assert_eq!(o.transfer_function, Some(TransferFunction::St2084Pq));
        assert_eq!(o.primaries, Some(Primaries::Bt2020));
        assert_eq!(o.luminances, Some((50, 10_000, 203)));
        assert_eq!(o.target_luminance, Some((5, 1000)));
        assert!(o.hdr());
        assert!(c.summary().contains("DP-1: HDR"), "{}", c.summary());
    }

    #[test]
    fn reads_a_compositor_without_colour_management() {
        let c = query_compositor(false);
        assert_eq!(c, ColourManagement::default());
    }

    fn hdr_compositor() -> ColourManagement {
        ColourManagement {
            version: Some(1),
            features: vec![Feature::Parametric, Feature::SetMasteringDisplayPrimaries],
            transfer_functions: vec![TransferFunction::Srgb, TransferFunction::St2084Pq],
            primaries: vec![Primaries::Srgb, Primaries::Bt2020],
            intents: vec![RenderIntent::Perceptual],
            outputs: vec![],
        }
    }

    #[test]
    fn hdr_video_needs_every_piece() {
        assert!(hdr_compositor().takes_hdr_video());
        assert!(!ColourManagement::default().takes_hdr_video());
        let mut no_pq = hdr_compositor();
        no_pq.transfer_functions.retain(|tf| *tf != TransferFunction::St2084Pq);
        assert!(!no_pq.takes_hdr_video());
        let mut bt2100_only = hdr_compositor();
        bt2100_only.features = vec![Feature::WindowsBt2100];
        assert!(bt2100_only.takes_hdr_video());
        let mut no_description = hdr_compositor();
        no_description.features = vec![Feature::SetLuminances];
        assert!(!no_description.takes_hdr_video());
    }

    #[test]
    fn hdr_screen_needs_a_screen_in_hdr_mode() {
        let missing = ColourManagement::default().hdr_screen().unwrap_err();
        assert!(missing.contains("colour management"), "{missing}");
        let mut no_pq = hdr_compositor();
        no_pq.transfer_functions.retain(|tf| *tf != TransferFunction::St2084Pq);
        assert!(no_pq.hdr_screen().unwrap_err().contains("PQ BT.2020"));
        let mut sdr_screens = hdr_compositor();
        sdr_screens.outputs = vec![OutputColour {
            transfer_function: Some(TransferFunction::Gamma22),
            ..OutputColour::default()
        }];
        assert!(sdr_screens.hdr_screen().unwrap_err().contains("HDR mode"));
        let mut one_hdr = sdr_screens.clone();
        one_hdr.outputs.push(OutputColour {
            transfer_function: Some(TransferFunction::St2084Pq),
            ..OutputColour::default()
        });
        assert_eq!(one_hdr.hdr_screen(), Ok(()));
    }

    #[test]
    fn outputs_report_hdr_by_pq() {
        let sdr = OutputColour {
            transfer_function: Some(TransferFunction::Gamma22),
            target_luminance: Some((2000, 1000)),
            ..OutputColour::default()
        };
        assert!(!sdr.hdr());
        let pq = OutputColour {
            transfer_function: Some(TransferFunction::St2084Pq),
            ..OutputColour::default()
        };
        assert!(pq.hdr());
    }

    #[test]
    fn summary_names_the_missing_protocol_and_each_output() {
        assert!(ColourManagement::default().summary().contains("no colour management"));
        let mut c = hdr_compositor();
        c.outputs.push(OutputColour {
            name: "DP-1".into(),
            transfer_function: Some(TransferFunction::St2084Pq),
            primaries: Some(Primaries::Bt2020),
            target_luminance: Some((5, 1000)),
            ..OutputColour::default()
        });
        c.outputs.push(OutputColour {
            name: "HDMI-A-1".into(),
            failed: Some("no output".into()),
            ..OutputColour::default()
        });
        let s = c.summary();
        assert!(s.contains("takes PQ BT.2020 video"), "{s}");
        assert!(s.contains("DP-1: HDR"), "{s}");
        assert!(s.contains("peak 1000 cd/m²"), "{s}");
        assert!(s.contains("HDMI-A-1: no description (no output)"), "{s}");
    }
}
