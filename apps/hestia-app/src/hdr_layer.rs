//! HDR video on Linux: a Wayland subsurface below the window that shows
//! 10-bit pictures as they are encoded (PQ, BT.2020), with a colour
//! description that tells the compositor so (`wp_color_manager_v1`).
//!
//! The window stays on top. While the layer shows video, the stream page
//! draws nothing where the video is (it is transparent there, as with
//! Android's direct video), so the stats, menu and toasts are drawn by the
//! window over the HDR video as usual. The layer has an empty input region:
//! pointer, touch and keyboard focus stay with the window. It is
//! desynchronised from the window, so a picture reaches the compositor as
//! soon as it is drawn, without waiting for the window's next frame.
//!
//! The buffer is the window's size in pixels and the viewport maps it onto
//! the window's logical size (fractional scales included). The picture is
//! placed in it as the stream view's video scale says; zoom and pan are not
//! applied (the stream view keeps its input mapping in step, as with
//! Android's direct video).

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::NonNull;

use hestia_core::stream::sink::HdrStaticMetadata;
use hestia_frontend::gl_hdr::{TenBitPicture, TenBitSurface};
use hestia_frontend::gl_yuv::VideoScale;
use log::{info, warn};
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::raw_window_handle::{
    HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_subcompositor::WlSubcompositor;
use wayland_client::protocol::wl_subsurface::WlSubsurface;
use wayland_client::protocol::wl_surface::{self, WlSurface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_surface_v1::WpColorManagementSurfaceV1,
    wp_color_manager_v1::{self, Feature, Primaries, RenderIntent, TransferFunction, WpColorManagerV1},
    wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1,
    wp_image_description_v1::{self, WpImageDescriptionV1},
};
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};

/// The compositor's globals and answers on the layer's own queue.
#[derive(Default)]
struct State {
    compositor: Option<WlCompositor>,
    subcompositor: Option<WlSubcompositor>,
    viewporter: Option<WpViewporter>,
    manager: Option<WpColorManagerV1>,
    features: Vec<Feature>,
    transfer_functions: Vec<TransferFunction>,
    primaries: Vec<Primaries>,
    intents: Vec<RenderIntent>,
    /// The image description's answer: ready, or why it failed.
    described: Option<Result<(), String>>,
}

/// The video subsurface, its colour description and its 10-bit surface.
pub(crate) struct HdrLayer {
    // Kept for the queue.
    _connection: Connection,
    queue: EventQueue<State>,
    state: State,
    /// Dropped first, by hand: its EGL surface sits on `surface`.
    gl: ManuallyDrop<TenBitSurface>,
    colour: WpColorManagementSurfaceV1,
    description: WpImageDescriptionV1,
    viewport: Option<WpViewport>,
    subsurface: WlSubsurface,
    surface: WlSurface,
    /// The logical size last given to the viewport (or the buffer scale).
    logical: (u32, u32),
    manager: WpColorManagerV1,
    /// The description is parametric (it can carry the host's metadata).
    parametric: bool,
    /// The host metadata the description was last made for.
    metadata: Option<HdrStaticMetadata>,
    /// The window size (pixels) and video scale of the last picture shown;
    /// `logical` is its logical size.
    shown: Option<((u32, u32), VideoScale)>,
}

/// What a parametric description says of the host's HDR10 metadata: only
/// values the compositor accepts. A value it would reject is a protocol
/// error, which ends the window's whole Wayland connection, so anything
/// doubtful is left out (the compositor then assumes its defaults).
#[derive(Debug, Default, PartialEq, Eq)]
struct Mastering {
    /// Red, green, blue and white `x, y`, times 1 000 000.
    primaries: Option<[i32; 8]>,
    /// Minimum (cd/m² × 10 000) and maximum (cd/m²) luminance.
    luminance: Option<(u32, u32)>,
    max_cll: Option<u32>,
    max_fall: Option<u32>,
}

/// BT.2020's red, green and blue `x, y`, times 1 000 000.
const BT2020: [[i64; 2]; 3] = [[708_000, 292_000], [170_000, 797_000], [131_000, 46_000]];

/// PQ's default luminance range (`set_tf_named`): 0.005 to 10 000 cd/m².
const PQ_MIN_LUMINANCE: u32 = 50;
const PQ_MAX_LUMINANCE: u32 = 10_000;

/// How far (millionths of xy) mastering primaries may lie outside BT.2020
/// and still be sent to a compositor without extended target volumes:
/// rounding in metadata, and DCI-P3's red, 0.0012 outside BT.2020's
/// red-green edge.
const GAMUT_TOLERANCE: f64 = 2000.0;

/// How far `point` lies outside BT.2020's gamut triangle (0 inside or on an
/// edge), in millionths of xy.
fn outside_bt2020(point: [i64; 2]) -> f64 {
    let [r, g, b] = BT2020;
    // Counter-clockwise R, G, B: inside is left of every edge.
    [(r, g), (g, b), (b, r)]
        .into_iter()
        .map(|(a, c)| {
            let cross = (c[0] - a[0]) * (point[1] - a[1]) - (c[1] - a[1]) * (point[0] - a[0]);
            let length = (((c[0] - a[0]).pow(2) + (c[1] - a[1]).pow(2)) as f64).sqrt();
            (-cross as f64 / length).max(0.0)
        })
        .fold(0.0, f64::max)
}

impl Mastering {
    /// The parts of `metadata` to send, given the compositor's `features`
    /// and colour manager `version` (version 1 also wants MaxCLL and MaxFALL
    /// inside the mastering luminance range).
    fn from_metadata(metadata: &HdrStaticMetadata, features: &[Feature], version: u32) -> Self {
        let mut m = Self::default();
        if features.contains(&Feature::SetMasteringDisplayPrimaries) {
            let extended = features.contains(&Feature::ExtendedTargetVolume);
            // 0.00002 units to millionths.
            let points = metadata
                .primaries()
                .map(|[x, y]| [i64::from(x) * 20, i64::from(y) * 20]);
            if points
                .iter()
                .all(|&[x, y]| x > 0 && y > 0 && x <= 1_000_000 && y <= 1_000_000)
                && (extended || points.iter().all(|&p| outside_bt2020(p) <= GAMUT_TOLERANCE))
            {
                let mut flat = [0; 8];
                for (i, [x, y]) in points.into_iter().enumerate() {
                    flat[2 * i] = x as i32;
                    flat[2 * i + 1] = y as i32;
                }
                m.primaries = Some(flat);
            }
            let (min, max) = (
                u32::from(metadata.min_display_luminance()),
                u32::from(metadata.max_display_luminance()),
            );
            if max > 0 && max <= PQ_MAX_LUMINANCE && u64::from(max) * 10_000 > u64::from(min) {
                m.luminance = Some((min, max));
            }
        }
        let (min, max) = m.luminance.unwrap_or((PQ_MIN_LUMINANCE, PQ_MAX_LUMINANCE));
        let fits = |nits: u32| {
            nits > 0
                && nits <= PQ_MAX_LUMINANCE
                && (version >= 2 || (u64::from(nits) * 10_000 > u64::from(min) && nits <= max))
        };
        let cll = u32::from(metadata.max_content_light_level());
        let fall = u32::from(metadata.max_frame_average_light_level());
        m.max_cll = fits(cll).then_some(cll);
        m.max_fall = (fits(fall) && m.max_cll.is_none_or(|cll| fall <= cll)).then_some(fall);
        m
    }
}

/// The window's Wayland display and surface.
pub(crate) fn window_surface(window: &slint::Window) -> Result<(NonNull<c_void>, NonNull<c_void>), String> {
    window
        .with_winit_window(|window| {
            let display = match window.display_handle().ok()?.as_raw() {
                RawDisplayHandle::Wayland(handle) => handle.display,
                _ => return None,
            };
            let surface = match window.window_handle().ok()?.as_raw() {
                RawWindowHandle::Wayland(handle) => handle.surface,
                _ => return None,
            };
            Some((display, surface))
        })
        .flatten()
        .ok_or_else(|| "the window is not a Wayland window".into())
}

impl HdrLayer {
    /// Below `window`'s Wayland surface, when the compositor takes PQ
    /// BT.2020 video. Call on the UI thread with the window's GL context
    /// current (the 10-bit surface uses its EGL display).
    /// `metadata`: the host's HDR10 metadata so far.
    pub(crate) fn new(window: &slint::Window, metadata: Option<HdrStaticMetadata>) -> Result<Self, String> {
        let (display, parent) = window_surface(window)?;
        let physical = window.size();
        // SAFETY: winit's display and the window's surface, both alive as
        // long as the window, which outlives its renderer (the owner).
        unsafe {
            Self::from_raw(
                display,
                parent,
                (physical.width, physical.height),
                window.scale_factor(),
                metadata,
            )
        }
    }

    /// # Safety
    ///
    /// `display` must be a live `wl_display` and `parent` a live
    /// `wl_surface` of it, both outliving the layer.
    unsafe fn from_raw(
        display: NonNull<c_void>,
        parent: NonNull<c_void>,
        physical: (u32, u32),
        scale: f32,
        metadata: Option<HdrStaticMetadata>,
    ) -> Result<Self, String> {
        // SAFETY: the caller's display; a foreign backend never closes it.
        let backend = unsafe { Backend::from_foreign_display(display.as_ptr().cast()) };
        let connection = Connection::from_backend(backend);
        let mut queue = connection.new_event_queue();
        let handle = queue.handle();
        // SAFETY: the caller's surface; only ever passed as an argument.
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), parent.as_ptr().cast()) }
            .map_err(|e| format!("the window's surface: {e}"))?;
        let parent = WlSurface::from_id(&connection, id).map_err(|e| format!("the window's surface: {e}"))?;
        let mut state = State::default();
        connection.display().get_registry(&handle, ());
        let round = |queue: &mut EventQueue<State>, state: &mut State| {
            queue
                .roundtrip(state)
                .map(|_| ())
                .map_err(|e| format!("talking to the compositor: {e}"))
        };
        // The globals, then the colour manager's capabilities.
        round(&mut queue, &mut state)?;
        round(&mut queue, &mut state)?;
        let (Some(compositor), Some(subcompositor), Some(manager)) =
            (&state.compositor, &state.subcompositor, &state.manager)
        else {
            return Err("the compositor has no colour management (wp_color_manager_v1)".into());
        };
        // Named primaries and transfer functions need only the parametric
        // feature and their being listed.
        let parametric = state.features.contains(&Feature::Parametric)
            && state.transfer_functions.contains(&TransferFunction::St2084Pq)
            && state.primaries.contains(&Primaries::Bt2020);
        let bt2100 = manager.version() >= 3 && state.features.contains(&Feature::WindowsBt2100);
        if !(parametric || bt2100) || !state.intents.contains(&RenderIntent::Perceptual) {
            return Err(format!(
                "the compositor does not take PQ BT.2020 video (features {:?}, transfer functions {:?}, primaries {:?})",
                state.features, state.transfer_functions, state.primaries
            ));
        }
        let surface = compositor.create_surface(&handle, ());
        let subsurface = subcompositor.get_subsurface(&surface, &parent, &handle, ());
        // Below the window: its transparent pixels show the video, its
        // overlays stay on top.
        subsurface.place_below(&parent);
        subsurface.set_position(0, 0);
        subsurface.set_desync();
        // Input goes to the window, never to the video.
        let region = compositor.create_region(&handle, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        let opaque = compositor.create_region(&handle, ());
        opaque.add(0, 0, i32::MAX, i32::MAX);
        surface.set_opaque_region(Some(&opaque));
        opaque.destroy();
        let viewport = state.viewporter.as_ref().map(|v| v.get_viewport(&surface, &handle, ()));
        let colour = manager.get_surface(&surface, &handle, ());
        let manager = manager.clone();
        let described = describe(&manager, parametric, metadata.as_ref(), &mut queue, &mut state);
        let destroy = |why: String| {
            if let Ok(description) = &described {
                description.destroy();
            }
            colour.destroy();
            if let Some(viewport) = &viewport {
                viewport.destroy();
            }
            subsurface.destroy();
            surface.destroy();
            let _ = connection.flush();
            why
        };
        let description = match &described {
            Ok(description) => description.clone(),
            Err(why) => {
                return Err(destroy(format!(
                    "the compositor refused the PQ BT.2020 description: {why}"
                )));
            }
        };
        colour.set_image_description(&description, RenderIntent::Perceptual);
        let logical = logical_size(physical, scale);
        if !size_surface(&surface, viewport.as_ref(), physical, logical) {
            return Err(destroy(format!(
                "the window's scale ({scale}) needs the viewporter, which the compositor lacks"
            )));
        }
        // SAFETY: `surface` is a live wl_surface of this display (the
        // `client_system` backend's proxy pointer), kept until after the GL
        // surface is dropped (field order), and only EGL attaches to it.
        let gl = match NonNull::new(surface.id().as_ptr().cast::<c_void>())
            .ok_or_else(|| "the video surface has no proxy".to_string())
            .and_then(|wl| unsafe { TenBitSurface::new(wl, physical) })
        {
            Ok(gl) => ManuallyDrop::new(gl),
            Err(e) => return Err(destroy(e)),
        };
        let _ = connection.flush();
        info!(
            "HDR video: subsurface below the window, {} description, EGL R{}G{}B{}A{}",
            if parametric {
                "parametric PQ BT.2020"
            } else {
                "Windows-BT.2100"
            },
            gl.bits.0,
            gl.bits.1,
            gl.bits.2,
            gl.bits.3
        );
        Ok(Self {
            _connection: connection,
            queue,
            state,
            gl,
            colour,
            description,
            viewport,
            subsurface,
            surface,
            logical,
            manager,
            parametric,
            metadata,
            shown: None,
        })
    }

    /// Describes the video anew when the host's metadata changed (parametric
    /// descriptions only). If the compositor refuses the new description,
    /// the old one stays.
    fn follow_metadata(&mut self, metadata: Option<HdrStaticMetadata>) {
        if !self.parametric || metadata == self.metadata {
            return;
        }
        self.metadata = metadata;
        match describe(&self.manager, true, metadata.as_ref(), &mut self.queue, &mut self.state) {
            Ok(description) => {
                self.colour
                    .set_image_description(&description, RenderIntent::Perceptual);
                let old = std::mem::replace(&mut self.description, description);
                old.destroy();
                info!("HDR video: described with the host's metadata {metadata:?}");
            }
            Err(why) => {
                warn!("HDR video: the compositor refused the host's metadata ({why}); keeping the plain description")
            }
        }
    }

    /// Shows a picture across the window (`physical` pixels, `scale` per
    /// logical pixel), placed as `video_scale` says; the swap commits it.
    /// `after_draw` as in [`TenBitSurface::show`], with the layer's surface.
    pub(crate) fn show<R>(
        &mut self,
        picture: TenBitPicture<'_>,
        metadata: Option<HdrStaticMetadata>,
        physical: (u32, u32),
        scale: f32,
        video_scale: VideoScale,
        after_draw: impl FnOnce(&WlSurface) -> R,
    ) -> Result<R, String> {
        self.fit(physical, scale)?;
        // Committed with the picture's buffer by the swap.
        self.follow_metadata(metadata);
        let after = self
            .gl
            .show(picture, physical, video_scale, || after_draw(&self.surface))?;
        self.shown = Some((physical, video_scale));
        // Nothing is expected here; keeps the queue from growing.
        let _ = self.queue.dispatch_pending(&mut self.state);
        Ok(after)
    }

    /// Fits the picture already shown to a window that changed since; does
    /// nothing when it didn't.
    pub(crate) fn follow_window(
        &mut self,
        physical: (u32, u32),
        scale: f32,
        video_scale: VideoScale,
    ) -> Result<(), String> {
        let window = Some((physical, video_scale));
        if self.shown.is_none() || (self.shown == window && logical_size(physical, scale) == self.logical) {
            return Ok(());
        }
        self.fit(physical, scale)?;
        self.gl.show_again(physical, video_scale)?;
        self.shown = window;
        Ok(())
    }

    /// Sizes the surface for the window; the next swap commits it.
    fn fit(&mut self, physical: (u32, u32), scale: f32) -> Result<(), String> {
        let logical = logical_size(physical, scale);
        if logical != self.logical {
            if !size_surface(&self.surface, self.viewport.as_ref(), physical, logical) {
                return Err(format!("the window's scale ({scale}) needs the viewporter"));
            }
            self.logical = logical;
        }
        Ok(())
    }
}

impl Drop for HdrLayer {
    fn drop(&mut self) {
        // The EGL surface first, then the Wayland surface it sat on.
        // SAFETY: dropped once, here, and never used again.
        unsafe { ManuallyDrop::drop(&mut self.gl) };
        // No buffer: the video goes at once, without waiting for the window.
        self.surface.attach(None, 0, 0);
        self.surface.commit();
        self.description.destroy();
        self.colour.destroy();
        if let Some(viewport) = &self.viewport {
            viewport.destroy();
        }
        self.subsurface.destroy();
        self.surface.destroy();
        let _ = self._connection.flush();
    }
}

/// Makes a PQ BT.2020 image description (parametric, with what the
/// compositor accepts of `metadata`, or else the Windows-BT.2100 one) and
/// waits until it is ready.
fn describe(
    manager: &WpColorManagerV1,
    parametric: bool,
    metadata: Option<&HdrStaticMetadata>,
    queue: &mut EventQueue<State>,
    state: &mut State,
) -> Result<WpImageDescriptionV1, String> {
    let handle = queue.handle();
    state.described = None;
    let description = if parametric {
        let creator = manager.create_parametric_creator(&handle, ());
        creator.set_tf_named(TransferFunction::St2084Pq);
        creator.set_primaries_named(Primaries::Bt2020);
        if let Some(metadata) = metadata {
            let m = Mastering::from_metadata(metadata, &state.features, manager.version());
            if let Some([rx, ry, gx, gy, bx, by, wx, wy]) = m.primaries {
                creator.set_mastering_display_primaries(rx, ry, gx, gy, bx, by, wx, wy);
            }
            if let Some((min, max)) = m.luminance {
                creator.set_mastering_luminance(min, max);
            }
            if let Some(cll) = m.max_cll {
                creator.set_max_cll(cll);
            }
            if let Some(fall) = m.max_fall {
                creator.set_max_fall(fall);
            }
        }
        creator.create(&handle, ())
    } else {
        manager.create_windows_bt2100(&handle, ())
    };
    // A compositor answers within a few round trips; one that doesn't is not
    // waited on.
    let mut ready = Err("no answer".to_string());
    for _ in 0..8 {
        if let Err(e) = queue.roundtrip(state) {
            ready = Err(format!("talking to the compositor: {e}"));
            break;
        }
        if let Some(answer) = state.described.take() {
            ready = answer;
            break;
        }
    }
    match ready {
        Ok(()) => Ok(description),
        Err(why) => {
            description.destroy();
            Err(why)
        }
    }
}

/// The window's logical size for its pixel size and scale.
fn logical_size(physical: (u32, u32), scale: f32) -> (u32, u32) {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    (
        (physical.0 as f32 / scale).round().max(1.0) as u32,
        (physical.1 as f32 / scale).round().max(1.0) as u32,
    )
}

/// Maps a `physical`-pixel buffer onto `logical` surface size: the viewport
/// when there is one, else an integer buffer scale. `false` when neither
/// fits (a fractional scale without a viewporter).
fn size_surface(surface: &WlSurface, viewport: Option<&WpViewport>, physical: (u32, u32), logical: (u32, u32)) -> bool {
    if let Some(viewport) = viewport {
        viewport.set_destination(logical.0 as i32, logical.1 as i32);
        return true;
    }
    let scale = physical.0 / logical.0.max(1);
    if scale >= 1 && logical.0 * scale == physical.0 && logical.1 * scale == physical.1 {
        surface.set_buffer_scale(scale as i32);
        return true;
    }
    false
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        if interface == WlCompositor::interface().name && state.compositor.is_none() {
            // Version 4 has `damage_buffer`; nothing newer is needed.
            state.compositor = Some(registry.bind(name, version.min(4), handle, ()));
        } else if interface == WlSubcompositor::interface().name && state.subcompositor.is_none() {
            state.subcompositor = Some(registry.bind(name, 1, handle, ()));
        } else if interface == WpViewporter::interface().name && state.viewporter.is_none() {
            state.viewporter = Some(registry.bind(name, 1, handle, ()));
        } else if interface == WpColorManagerV1::interface().name && state.manager.is_none() {
            state.manager = Some(registry.bind(name, version.min(3), handle, ()));
        }
    }
}

impl Dispatch<WpColorManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpColorManagerV1,
        event: wp_color_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_color_manager_v1::Event::SupportedFeature {
                feature: WEnum::Value(f),
            } => state.features.push(f),
            wp_color_manager_v1::Event::SupportedTfNamed { tf: WEnum::Value(t) } => state.transfer_functions.push(t),
            wp_color_manager_v1::Event::SupportedPrimariesNamed {
                primaries: WEnum::Value(p),
            } => state.primaries.push(p),
            wp_color_manager_v1::Event::SupportedIntent {
                render_intent: WEnum::Value(i),
            } => state.intents.push(i),
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpImageDescriptionV1,
        event: wp_image_description_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_image_description_v1::Event::Ready { .. } | wp_image_description_v1::Event::Ready2 { .. } => {
                state.described = Some(Ok(()));
            }
            wp_image_description_v1::Event::Failed { cause, msg } => {
                state.described = Some(Err(format!("{cause:?}: {msg}")));
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSurface, ()> for State {
    fn event(_: &mut Self, _: &WlSurface, _: wl_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSubcompositor);
delegate_noop!(State: ignore WlSubsurface);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore WpViewporter);
delegate_noop!(State: ignore WpViewport);
delegate_noop!(State: ignore WpColorManagementSurfaceV1);
delegate_noop!(State: ignore WpImageDescriptionCreatorParamsV1);

#[cfg(test)]
mod tests {
    use super::*;

    /// A value the compositor rejects ends the app's Wayland connection, so
    /// this asks a real one.
    #[test]
    #[ignore = "needs a running compositor with colour management, such as KWin"]
    fn the_compositor_takes_the_descriptions_a_stream_uses() {
        let connection = Connection::connect_to_env().unwrap();
        let mut queue = connection.new_event_queue();
        let mut state = State::default();
        connection.display().get_registry(&queue.handle(), ());
        queue.roundtrip(&mut state).unwrap();
        queue.roundtrip(&mut state).unwrap();
        let manager = state.manager.clone().expect("no wp_color_manager_v1");
        println!("version {}, features {:?}", manager.version(), state.features);
        // DCI-P3 and BT.2020 displays, with and without content light levels.
        let p3 = [34_000, 16_000, 13_250, 34_500, 7_500, 3_000, 15_635, 16_450];
        let bt2020 = [35_400, 14_600, 8_500, 39_850, 6_550, 2_300, 15_635, 16_450];
        let host = |points: [u16; 8], rest: [u16; 4]| {
            let mut fields = [0; 12];
            fields[..8].copy_from_slice(&points);
            fields[8..].copy_from_slice(&rest);
            metadata(fields)
        };
        for metadata in [
            None,
            Some(host(p3, [1000, 50, 1000, 400])),
            Some(host(bt2020, [812, 1, 812, 400])),
            Some(host(bt2020, [4000, 50, 0, 0])),
            Some(host([0; 8], [0; 4])),
        ] {
            let description = describe(&manager, true, metadata.as_ref(), &mut queue, &mut state)
                .unwrap_or_else(|e| panic!("{metadata:?}: {e}"));
            description.destroy();
            queue.roundtrip(&mut state).expect("the connection ended");
        }
    }

    fn metadata(fields: [u16; 12]) -> HdrStaticMetadata {
        let mut bytes = [0u8; 24];
        for (i, value) in fields.into_iter().enumerate() {
            bytes[2 * i..2 * i + 2].copy_from_slice(&value.to_le_bytes());
        }
        HdrStaticMetadata(bytes)
    }

    /// DCI-P3 primaries, D65 white, 1000 / 0.005 cd/m², MaxCLL 800,
    /// MaxFALL 400 (0.00002 units for chromaticities).
    const P3: [u16; 12] = [34000, 16000, 13250, 34500, 7500, 3000, 15635, 16450, 1000, 50, 800, 400];

    const MASTERING: &[Feature] = &[Feature::Parametric, Feature::SetMasteringDisplayPrimaries];

    #[test]
    fn mastering_metadata_is_passed_when_valid() {
        let m = Mastering::from_metadata(&metadata(P3), MASTERING, 1);
        assert_eq!(
            m.primaries,
            Some([680_000, 320_000, 265_000, 690_000, 150_000, 60_000, 312_700, 329_000])
        );
        assert_eq!(m.luminance, Some((50, 1000)));
        assert_eq!((m.max_cll, m.max_fall), (Some(800), Some(400)));
        // Without the feature: only the content light levels.
        let m = Mastering::from_metadata(&metadata(P3), &[], 1);
        assert_eq!((m.primaries, m.luminance), (None, None));
        assert_eq!((m.max_cll, m.max_fall), (Some(800), Some(400)));
        // BT.2020 itself is on the triangle's corners: accepted.
        let bt2020 = [35400, 14600, 8500, 39850, 6550, 2300, 15635, 16450, 1000, 50, 0, 0];
        assert!(
            Mastering::from_metadata(&metadata(bt2020), MASTERING, 2)
                .primaries
                .is_some()
        );
    }

    #[test]
    fn metadata_the_compositor_would_refuse_is_left_out() {
        // A primary outside BT.2020 (x = 0.8): only with extended volumes.
        let mut wide = P3;
        wide[0] = 40000;
        assert_eq!(Mastering::from_metadata(&metadata(wide), MASTERING, 2).primaries, None);
        let extended = [MASTERING, &[Feature::ExtendedTargetVolume]].concat();
        assert!(
            Mastering::from_metadata(&metadata(wide), &extended, 2)
                .primaries
                .is_some()
        );
        // Peak at or below the black level, or no peak.
        let mut flat = P3;
        flat[8] = 0;
        assert_eq!(Mastering::from_metadata(&metadata(flat), MASTERING, 2).luminance, None);
        let mut dark = P3;
        (dark[8], dark[9]) = (1, 10_000);
        assert_eq!(Mastering::from_metadata(&metadata(dark), MASTERING, 2).luminance, None);
        // MaxFALL above MaxCLL: MaxFALL goes.
        let mut fall = P3;
        fall[11] = 900;
        let m = Mastering::from_metadata(&metadata(fall), MASTERING, 2);
        assert_eq!((m.max_cll, m.max_fall), (Some(800), None));
        // Version 1: content light above the mastering peak goes; version 2
        // keeps it.
        let mut bright = P3;
        bright[10] = 4000;
        assert_eq!(Mastering::from_metadata(&metadata(bright), MASTERING, 1).max_cll, None);
        assert_eq!(
            Mastering::from_metadata(&metadata(bright), MASTERING, 2).max_cll,
            Some(4000)
        );
        // Zeros mean unknown.
        assert_eq!(
            Mastering::from_metadata(&metadata([0; 12]), MASTERING, 1),
            Mastering::default()
        );
    }

    #[test]
    fn distance_outside_bt2020() {
        assert_eq!(outside_bt2020([312_700, 329_000]), 0.0);
        assert_eq!(outside_bt2020([708_000, 292_000]), 0.0);
        // DCI-P3 red: just outside, within the tolerance.
        let p3_red = outside_bt2020([680_000, 320_000]);
        assert!(p3_red > 0.0 && p3_red < GAMUT_TOLERANCE, "{p3_red}");
        assert!(outside_bt2020([800_000, 200_000]) > GAMUT_TOLERANCE);
        assert!(outside_bt2020([100_000, 900_000]) > GAMUT_TOLERANCE);
    }

    #[test]
    fn logical_size_follows_the_scale() {
        assert_eq!(logical_size((3840, 2160), 2.0), (1920, 1080));
        assert_eq!(logical_size((2880, 1620), 1.5), (1920, 1080));
        assert_eq!(logical_size((1920, 1080), 0.0), (1920, 1080));
        assert_eq!(logical_size((1920, 1080), f32::NAN), (1920, 1080));
    }
}
