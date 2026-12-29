//! What the Wayland compositor offers for HDR video (Linux).
//!
//! HDR video on Linux reaches the screen through a surface whose colour the
//! compositor is told: `wp_color_management_v1` describes it as PQ-encoded
//! BT.2020, and the compositor maps it to each output. This only asks: which
//! transfer functions, primaries and description features the compositor
//! takes, and what each output currently reports (see [`OutputColour::hdr`]
//! for how one with HDR on in the display settings is told). Nothing is shown and no surface is made, so it runs once, on any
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

/// PQ video's reference white (cd/m²): the protocol's default, which the
/// video's description leaves as it is.
const PQ_REFERENCE_WHITE: u64 = 203;

/// Where PQ ends (cd/m²). As an output's peak it says nothing about it.
const PQ_LIMIT: u32 = 10_000;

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
    /// Red, green, blue and white as x and y in millionths. KWin names no
    /// primaries while Night Light moves the white point.
    pub chromaticities: Option<[(i32, i32); 4]>,
    /// Minimum (0.0001 cd/m² units), maximum and reference luminance
    /// (cd/m²) of the description's transfer function.
    pub luminances: Option<(u32, u32, u32)>,
    /// The output's own minimum (0.0001 cd/m²) and maximum (cd/m²).
    pub target_luminance: Option<(u32, u32)>,
    /// The maximum (cd/m²) in the monitor's EDID.
    pub edid_peak: Option<u32>,
    /// Why the output gave no description.
    pub failed: Option<String>,
}

impl OutputColour {
    /// The compositor treats the output as HDR now: its description is PQ,
    /// or KWin's for an HDR output. Since Plasma 6.6 KWin describes outputs by
    /// the space it blends in, which is Gamma 2.2 for HDR ones too; there HDR
    /// shows as BT.2020 with a peak above SDR's. Neither is enough alone: SDR
    /// monitors may announce 1000 cd/m², and one with only a wide gamut on is
    /// BT.2020 too, at KWin's 200 cd/m².
    pub fn hdr(&self) -> bool {
        match self.transfer_function {
            Some(TransferFunction::St2084Pq) => true,
            Some(TransferFunction::Gamma22) => {
                self.bt2020()
                    && self
                        .target_luminance
                        .is_some_and(|(_, peak)| f64::from(peak) * self.tint() > PQ_REFERENCE_WHITE as f64)
            }
            _ => false,
        }
    }

    /// BT.2020, whatever its white point.
    fn bt2020(&self) -> bool {
        const BT2020: [(i32, i32); 3] = [(708_000, 292_000), (170_000, 797_000), (131_000, 46_000)];
        self.primaries == Some(Primaries::Bt2020)
            || self.chromaticities.is_some_and(|given| {
                given.iter().zip(&BT2020).all(|(a, b)| {
                    // Room for rounding.
                    a.0.abs_diff(b.0) <= 1000 && a.1.abs_diff(b.1) <= 1000
                })
            })
    }

    /// How much brighter the output is without Night Light. KWin tints white by
    /// dimming sRGB's green and blue, and scales the peak by the luminance that
    /// leaves: this is the red of a white as bright as before.
    fn tint(&self) -> f64 {
        let Some([.., (x, y)]) = self.chromaticities.filter(|_| self.bt2020()) else {
            return 1.0;
        };
        if x <= 0 || y <= 0 {
            return 1.0;
        }
        let (x, y) = (f64::from(x) / 1e6, f64::from(y) / 1e6);
        let (x, z) = (x / y, (1.0 - x - y) / y);
        let red = 3.240_970 * x - 1.537_383 - 0.498_611 * z;
        let green = -0.969_244 * x + 1.875_968 + 0.041_555 * z;
        let blue = 0.055_630 * x - 0.203_977 + 1.056_972 * z;
        red.max(green).max(blue).max(1.0)
    }

    /// The output's peak (cd/m²): the compositor's figure, or the monitor's
    /// own where that is only PQ's limit. GNOME gives every HDR output that.
    fn peak(&self) -> Option<u32> {
        match self.target_luminance {
            Some((_, peak)) if peak < PQ_LIMIT => Some(peak),
            Some(_) => self.edid_peak,
            None => None,
        }
    }

    /// The brightest a PQ video may get before this HDR output has to
    /// compress it, in the video's own cd/m². This is not the output's peak:
    /// the compositor shows the video's reference white as bright as the
    /// output's (KDE's "SDR brightness"), and everything else in proportion.
    fn video_peak(&self) -> Option<u16> {
        if !self.hdr() {
            return None;
        }
        let peak = self.peak()?;
        let reference = self
            .luminances
            .map_or(PQ_REFERENCE_WHITE, |(_, _, reference)| reference.into());
        let peak = (u64::from(peak) * PQ_REFERENCE_WHITE).checked_div(reference)?;
        u16::try_from(peak.min(PQ_LIMIT.into())).ok().filter(|&peak| peak > 0)
    }
}

/// The peak in the EDID of the monitor on connector `name` ("DP-1"). Two
/// graphics cards may both have one of that name; the lower peak is safe.
fn monitor_peak(name: &str) -> Option<u32> {
    let connectors = std::fs::read_dir("/sys/class/drm").ok()?.flatten();
    connectors
        .filter(|c| c.file_name().to_str().is_some_and(|file| is_connector(file, name)))
        .filter_map(|c| edid_peak(&std::fs::read(c.path().join("edid")).ok()?))
        .min()
}

/// Whether `file` in /sys/class/drm ("card0-DP-1") is connector `name`.
fn is_connector(file: &str, name: &str) -> bool {
    file.split_once('-')
        .is_some_and(|(_, connector)| crate::wayland_output::same_connector(connector, name))
}

/// The desired maximum luminance (cd/m²) of CTA-861's HDR static metadata
/// data block, if the EDID has it.
fn edid_peak(edid: &[u8]) -> Option<u32> {
    // Extension blocks follow the base one; 2 is CTA-861's tag.
    for block in edid.as_chunks::<128>().0.iter().skip(1).filter(|b| b[0] == 2) {
        // Data blocks lie between byte 4 and the first detailed timing.
        let mut rest = block.get(4..usize::from(block[2]))?;
        while let [header, tail @ ..] = rest {
            let (data, next) = tail.split_at_checked(usize::from(header & 0x1f))?;
            // Extended tag 6: EOTFs, descriptor types, then the luminances.
            if let (7, [6, _, _, code, ..]) = (header >> 5, data)
                && *code > 0
            {
                return Some((50.0 * (f64::from(*code) / 32.0).exp2()).round() as u32);
            }
            rest = next;
        }
    }
    None
}

impl ColourManagement {
    /// Asks the compositor of `WAYLAND_DISPLAY`. `Err` when there is no
    /// Wayland session or the connection fails.
    pub fn query() -> Result<Self, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("no Wayland session ({e})"))?;
        let mut answer = Self::query_on(&conn)?;
        for output in &mut answer.outputs {
            output.edid_peak = monitor_peak(&output.name);
        }
        Ok(answer)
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
            if o.primaries.is_none() && o.bt2020() {
                s.push_str(", BT.2020 with a tinted white");
            }
            if let Some((_, max)) = o.target_luminance {
                let _ = write!(s, ", peak {max} cd/m²");
            }
            if let Some(peak) = o.edid_peak {
                let _ = write!(s, ", monitor's EDID {peak} cd/m²");
            }
            if let Some((_, _, reference)) = o.luminances {
                let _ = write!(s, ", reference white {reference} cd/m²");
            }
            if let Some(peak) = o.video_peak() {
                let _ = write!(s, ", video up to {peak} cd/m²");
            }
            s.push(')');
        }
        s
    }
}

/// How HDR video reaches the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdrShown {
    /// On an HDR surface, which the compositor maps to the screen.
    Hdr,
    /// Tone-mapped to SDR into the window.
    ToneMapped,
}

impl HdrShown {
    /// The same in a window for which the renderer found `surface`: what it
    /// has for an HDR surface, or why it can't have one. `None`: not known yet.
    pub fn in_window(self, surface: Option<&Result<String, String>>) -> Result<Self, String> {
        match (self, surface) {
            (Self::Hdr, Some(Err(why))) => Err(format!("the window can't have an HDR surface ({why})")),
            _ => Ok(self),
        }
    }
}

/// For testers: `HESTIA_HDR_OUTPUT` overrides whether HDR video is taken and
/// how it is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HdrOutput {
    /// HDR when a screen is in HDR mode, else no HDR video.
    #[default]
    Auto,
    /// HDR whatever mode the screens seem to be in.
    Hdr,
    /// HDR video tone-mapped to SDR, whatever the screens are.
    ToneMap,
}

impl HdrOutput {
    /// What the environment asks for, read (and logged unless automatic)
    /// once.
    pub fn current() -> Self {
        static CURRENT: std::sync::OnceLock<HdrOutput> = std::sync::OnceLock::new();
        *CURRENT.get_or_init(|| {
            let Some(value) = std::env::var_os("HESTIA_HDR_OUTPUT") else {
                return Self::Auto;
            };
            let output = Self::parse(&value.to_string_lossy()).unwrap_or_else(|| {
                log::warn!("unknown HESTIA_HDR_OUTPUT={value:?} (auto, hdr or tonemap), using auto");
                Self::Auto
            });
            if let Some(note) = output.note() {
                log::info!("HDR video: {note}");
            }
            output
        })
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "hdr" => Some(Self::Hdr),
            "tonemap" => Some(Self::ToneMap),
            _ => None,
        }
    }

    /// What an override does, for logs and reports; `None` without one.
    pub fn note(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Hdr => Some("HESTIA_HDR_OUTPUT=hdr: screens count as HDR, whatever mode they are in"),
            Self::ToneMap => Some("HESTIA_HDR_OUTPUT=tonemap: HDR video is taken and tone-mapped to SDR"),
        }
    }

    /// How HDR video would be shown with this answer from the compositor.
    /// `Err` says what is missing, for the log and report.
    pub fn shows(self, colour: Result<&ColourManagement, &str>) -> Result<HdrShown, String> {
        match self {
            Self::ToneMap => return Ok(HdrShown::ToneMapped),
            Self::Auto => colour?.hdr_screen()?,
            Self::Hdr => colour?.hdr_video()?,
        }
        Ok(HdrShown::Hdr)
    }
}

/// Whether to take HDR video now, and how it would be shown: the compositor
/// takes PQ BT.2020 video and a screen is in HDR mode, unless
/// [`HdrOutput`] says otherwise. `Err` says what is missing.
pub fn hdr_shown() -> Result<HdrShown, String> {
    let colour = ColourManagement::query();
    HdrOutput::current().shows(colour.as_ref().map_err(String::as_str))
}

impl ColourManagement {
    /// Whether the compositor takes PQ BT.2020 video; `Err` says what is
    /// missing.
    fn hdr_video(&self) -> Result<(), String> {
        if self.version.is_none() {
            return Err("HDR needs colour management, which this compositor doesn't offer".into());
        }
        if !self.takes_hdr_video() {
            return Err(format!(
                "the compositor doesn't take PQ BT.2020 video ({})",
                self.summary()
            ));
        }
        Ok(())
    }

    /// Whether the compositor takes PQ BT.2020 video and a screen is in HDR
    /// mode; `Err` says what is missing.
    pub fn hdr_screen(&self) -> Result<(), String> {
        self.hdr_video()?;
        if !self.outputs.iter().any(OutputColour::hdr) {
            return Err("no screen is in HDR mode (turn HDR on in the display settings)".into());
        }
        Ok(())
    }

    /// How bright HDR video may get, for the host to fit a game to. With
    /// several HDR outputs it is the dimmest one's: which of them shows the
    /// window isn't known here, and it may move.
    pub fn video_peak(&self) -> Option<u16> {
        self.outputs.iter().filter_map(OutputColour::video_peak).min()
    }
}

/// See [`ColourManagement::video_peak`]. Asks the compositor anew, as the
/// brightness and HDR mode can change between streams.
pub fn video_peak_nits() -> Option<u16> {
    ColourManagement::query().ok()?.video_peak()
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
            wp_image_description_info_v1::Event::Primaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => o.chromaticities = Some([(r_x, r_y), (g_x, g_y), (b_x, b_y), (w_x, w_y)]),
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

        use super::OutputColour;

        /// Information objects to answer once their request is handled
        /// (`done` destroys one, which a request handler may not do to the
        /// object it creates).
        struct Server {
            pending: Vec<WpImageDescriptionInfoV1>,
            screen: OutputColour,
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

        /// Serves one client on `socket` until `stop`: with `screen` as its
        /// output's description, or without colour management.
        pub fn serve(socket: UnixStream, screen: Option<OutputColour>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
            std::thread::spawn(move || {
                let mut display = Display::<Server>::new().unwrap();
                let mut handle = display.handle();
                if screen.is_some() {
                    handle.create_global::<Server, WpColorManagerV1, ()>(1, ());
                }
                handle.create_global::<Server, WlOutput, ()>(4, ());
                handle.insert_client(socket, Arc::new(NoData)).unwrap();
                let mut server = Server {
                    pending: Vec::new(),
                    screen: screen.unwrap_or_default(),
                };
                while !stop.load(Ordering::Relaxed) {
                    display.dispatch_clients(&mut server).unwrap();
                    for info in server.pending.drain(..) {
                        let screen = &server.screen;
                        if let Some([r, g, b, w]) = screen.chromaticities {
                            info.primaries(r.0, r.1, g.0, g.1, b.0, b.1, w.0, w.1);
                        }
                        if let Some(primaries) = screen.primaries {
                            info.primaries_named(Primaries::try_from(u32::from(primaries)).unwrap());
                        }
                        info.tf_named(
                            TransferFunction::try_from(u32::from(screen.transfer_function.unwrap())).unwrap(),
                        );
                        let (min, max, reference) = screen.luminances.unwrap();
                        info.luminances(min, max, reference);
                        let (min, max) = screen.target_luminance.unwrap();
                        info.target_luminance(min, max);
                        info.done();
                    }
                    display.flush_clients().unwrap();
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        }
    }

    fn screen(
        transfer_function: TransferFunction,
        primaries: Primaries,
        luminances: (u32, u32, u32),
        target_luminance: (u32, u32),
    ) -> OutputColour {
        OutputColour {
            name: "DP-1".into(),
            transfer_function: Some(transfer_function),
            primaries: Some(primaries),
            chromaticities: None,
            luminances: Some(luminances),
            target_luminance: Some(target_luminance),
            edid_peak: None,
            failed: None,
        }
    }

    fn query_compositor(screen: Option<OutputColour>) -> ColourManagement {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = compositor::serve(server, screen, stop.clone());
        let conn = Connection::from_socket(client).unwrap();
        let result = ColourManagement::query_on(&conn).unwrap();
        stop.store(true, Ordering::Relaxed);
        thread.join().unwrap();
        result
    }

    #[test]
    fn reads_a_compositor_with_an_hdr_output() {
        let hdr = screen(
            TransferFunction::St2084Pq,
            Primaries::Bt2020,
            (50, 10_000, 203),
            (5, 1000),
        );
        let c = query_compositor(Some(hdr));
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
        assert_eq!(c.video_peak(), Some(1000));
    }

    #[test]
    fn reads_a_compositor_without_colour_management() {
        let c = query_compositor(None);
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
    fn hdr_output_overrides_what_is_detected() {
        use HdrOutput::{Auto, Hdr, ToneMap};
        let sdr = query_compositor(Some(screen(
            TransferFunction::Gamma22,
            Primaries::Srgb,
            (2000, 80, 80),
            (2000, 300),
        )));
        let hdr = query_compositor(Some(screen(
            TransferFunction::St2084Pq,
            Primaries::Bt2020,
            (50, 10_000, 203),
            (5, 1000),
        )));
        let none = query_compositor(None);
        // Automatic is the detection, word for word.
        for colour in [&sdr, &hdr, &none] {
            assert_eq!(Auto.shows(Ok(colour)), colour.hdr_screen().map(|()| HdrShown::Hdr));
        }
        assert_eq!(Auto.shows(Err("no Wayland session")), Err("no Wayland session".into()));
        // `hdr` skips only the question of the screen's mode.
        assert_eq!(Hdr.shows(Ok(&sdr)), Ok(HdrShown::Hdr));
        assert_eq!(Hdr.shows(Ok(&hdr)), Ok(HdrShown::Hdr));
        assert!(Hdr.shows(Ok(&none)).unwrap_err().contains("colour management"));
        assert!(Hdr.shows(Err("no Wayland session")).is_err());
        // `tonemap` needs nothing of the compositor and never shows HDR.
        for colour in [Ok(&sdr), Ok(&hdr), Ok(&none), Err("no Wayland session")] {
            assert_eq!(ToneMap.shows(colour), Ok(HdrShown::ToneMapped));
        }
    }

    #[test]
    fn hdr_output_values() {
        assert_eq!(HdrOutput::default(), HdrOutput::Auto);
        assert_eq!(HdrOutput::Auto.note(), None);
        for (value, output) in [
            ("auto", Some(HdrOutput::Auto)),
            ("hdr", Some(HdrOutput::Hdr)),
            ("tonemap", Some(HdrOutput::ToneMap)),
            ("HDR10", None),
            ("", None),
        ] {
            assert_eq!(HdrOutput::parse(value), output, "{value:?}");
        }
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

    /// What KWin 6.8.4 reports, read from it on a virtual HDR monitor.
    #[test]
    fn reads_kwins_hdr_outputs() {
        use Primaries::{Bt2020, Srgb};
        use TransferFunction::Gamma22;
        let query = |output| {
            let c = query_compositor(Some(output));
            (c.hdr_screen().is_ok(), c.video_peak())
        };
        // HDR on, with KDE's "SDR brightness" at 200 and 400.
        assert_eq!(
            query(screen(Gamma22, Bt2020, (0, 800, 200), (0, 800))),
            (true, Some(812))
        );
        assert_eq!(
            query(screen(Gamma22, Bt2020, (0, 800, 400), (0, 800))),
            (true, Some(406))
        );
        // HDR off, then only the wide gamut on, then dimmed in software.
        assert_eq!(query(screen(Gamma22, Srgb, (100, 200, 200), (100, 200))), (false, None));
        assert_eq!(
            query(screen(Gamma22, Bt2020, (100, 200, 200), (100, 200))),
            (false, None)
        );
        assert_eq!(
            query(screen(Gamma22, Bt2020, (100, 200, 102), (100, 200))),
            (false, None)
        );
    }

    /// KWin 6.8 with Night Light on, as it comes from its `applyNightLight`.
    #[test]
    fn night_light_does_not_hide_an_hdr_screen() {
        const RED: (i32, i32) = (708_000, 292_000);
        const GREEN: (i32, i32) = (170_000, 797_000);
        const BLUE: (i32, i32) = (131_000, 46_000);
        // White with its sRGB channels at 1, 0.755 and 0.515.
        const WARM: (i32, i32) = (358_300, 365_000);
        let tinted = |primaries: [(i32, i32); 3], peak, reference| {
            let [r, g, b] = primaries;
            let mut output = screen(
                TransferFunction::Gamma22,
                Primaries::Bt2020,
                (0, 410, reference),
                (0, peak),
            );
            output.primaries = None;
            output.chromaticities = Some([r, g, b, WARM]);
            query_compositor(Some(output))
        };
        // 410 cd/m² and "SDR brightness" at 370, both dimmed to about 77 %.
        let c = tinted([RED, GREEN, BLUE], 317, 286);
        assert_eq!(c.hdr_screen(), Ok(()), "{}", c.summary());
        assert_eq!(c.video_peak(), Some(225), "the dimming cancels out");
        // Dimmed below SDR's peak, yet above it without the tint.
        assert!(tinted([RED, GREEN, BLUE], 180, 171).hdr_screen().is_ok());
        // An SDR screen with a wide gamut: KWin's 200 cd/m², then HDR at 250.
        assert!(tinted([RED, GREEN, BLUE], 158, 158).hdr_screen().is_err());
        assert!(tinted([RED, GREEN, BLUE], 198, 158).hdr_screen().is_ok());
        // A bright one that isn't BT.2020.
        assert!(
            tinted([(680_000, 320_000), (265_000, 690_000), (150_000, 60_000)], 317, 286)
                .hdr_screen()
                .is_err()
        );
    }

    #[test]
    fn video_peak_follows_the_outputs_reference_white() {
        let output = |peak, reference| OutputColour {
            transfer_function: Some(TransferFunction::St2084Pq),
            luminances: Some((50, 10_000, reference)),
            target_luminance: Some((5, peak)),
            ..OutputColour::default()
        };
        // As bright as the video's own reference white: nothing to convert.
        assert_eq!(output(1000, 203).video_peak(), Some(1000));
        // The compositor brightens the video, so the output's peak comes sooner.
        assert_eq!(output(1000, 400).video_peak(), Some(507));
        // It darkens it, so there is more room.
        assert_eq!(output(1000, 100).video_peak(), Some(2030));
        assert_eq!(output(4000, 80).video_peak(), Some(10_000), "PQ's own limit");
        // GNOME names PQ's limit for every HDR output: the monitor knows.
        assert_eq!(output(10_000, 203).video_peak(), None);
        let gnome = |reference| OutputColour {
            edid_peak: Some(591),
            ..output(10_000, reference)
        };
        assert_eq!(gnome(203).video_peak(), Some(591));
        assert_eq!(gnome(406).video_peak(), Some(295));
        let kwin = OutputColour {
            edid_peak: Some(591),
            ..output(450, 203)
        };
        assert_eq!(kwin.video_peak(), Some(450), "set by the user in KDE's settings");
        // Nothing to go by.
        assert_eq!(output(1000, 0).video_peak(), None);
        assert_eq!(output(0, 203).video_peak(), None);
        let unknown = OutputColour {
            target_luminance: None,
            ..output(1000, 203)
        };
        assert_eq!(unknown.video_peak(), None);
        let sdr = OutputColour {
            transfer_function: Some(TransferFunction::Gamma22),
            ..output(1000, 203)
        };
        assert_eq!(sdr.video_peak(), None);

        let mut compositor = hdr_compositor();
        assert_eq!(compositor.video_peak(), None);
        compositor.outputs = vec![output(1000, 203), sdr, output(600, 203), unknown];
        assert_eq!(compositor.video_peak(), Some(600), "the dimmest HDR output");
    }

    #[test]
    fn a_monitor_is_found_by_gnomes_and_the_kernels_name() {
        for name in ["HDMI-1", "HDMI-A-1"] {
            assert!(is_connector("card0-HDMI-A-1", name));
        }
        for name in ["HDMI-2", "HDMI-B-1", "DP-1", ""] {
            assert!(!is_connector("card0-HDMI-A-1", name));
        }
        assert!(is_connector("card1-eDP-1", "eDP-1"));
        assert!(!is_connector("card1-eDP-1", "DP-1"));
        assert!(!is_connector("card1", ""));
    }

    #[test]
    fn hdr_needs_a_window_that_can_have_the_surface() {
        let found = Ok("found".to_owned());
        let failed = Err("no 10-bit EGL config".to_owned());
        for surface in [None, Some(&found)] {
            assert_eq!(HdrShown::Hdr.in_window(surface), Ok(HdrShown::Hdr));
        }
        let why = HdrShown::Hdr.in_window(Some(&failed)).unwrap_err();
        assert!(why.contains("no 10-bit EGL config"), "{why}");
        // A tone map needs no such surface.
        assert_eq!(HdrShown::ToneMapped.in_window(Some(&failed)), Ok(HdrShown::ToneMapped));
    }

    #[test]
    fn edid_peak_reads_the_hdr_metadata_block() {
        let edid = |blocks: &[u8]| {
            let mut edid = [0; 256];
            edid[128] = 2;
            edid[130] = 4 + blocks.len() as u8;
            edid[132..132 + blocks.len()].copy_from_slice(blocks);
            edid
        };
        // A video block, then HDR metadata: extended tag 6, PQ, type 1, 600 cd/m².
        let hdr = [0x42, 0x10, 0x1f, 0xe6, 0x06, 0x05, 0x01, 114, 96, 40];
        assert_eq!(edid_peak(&edid(&hdr)), Some(591));
        // HDR without luminances, no HDR, and a length that runs out.
        assert_eq!(edid_peak(&edid(&[0xe3, 0x06, 0x05, 0x01])), None);
        assert_eq!(edid_peak(&edid(&[0xe6, 0x06, 0x05, 0x01, 0, 0, 0])), None);
        assert_eq!(edid_peak(&edid(&[0x42, 0x10, 0x1f])), None);
        assert_eq!(edid_peak(&edid(&[0xff, 0x06, 0x05])), None);
        assert_eq!(edid_peak(&edid(&hdr)[..128]), None);
        assert_eq!(edid_peak(&[]), None);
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
