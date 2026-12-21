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

use hestia_frontend::gl_hdr::{TenBitPicture, TenBitSurface};
use hestia_frontend::gl_yuv::VideoScale;
use log::info;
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
}

impl HdrLayer {
    /// Below `window`'s Wayland surface, when the compositor takes PQ
    /// BT.2020 video. Call on the UI thread with the window's GL context
    /// current (the 10-bit surface uses its EGL display).
    pub(crate) fn new(window: &slint::Window) -> Result<Self, String> {
        let (display, parent) = window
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
            .ok_or("the window is not a Wayland window")?;
        let physical = window.size();
        // SAFETY: winit's display and the window's surface, both alive as
        // long as the window, which outlives its renderer (the owner).
        unsafe {
            Self::from_raw(
                display,
                parent,
                (physical.width, physical.height),
                window.scale_factor(),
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
        let description = if parametric {
            let creator = manager.create_parametric_creator(&handle, ());
            creator.set_tf_named(TransferFunction::St2084Pq);
            creator.set_primaries_named(Primaries::Bt2020);
            creator.create(&handle, ())
        } else {
            manager.create_windows_bt2100(&handle, ())
        };
        // A compositor answers within a few round trips; one that doesn't
        // is not waited on.
        let mut ready = Err("no answer".to_string());
        for _ in 0..8 {
            if let Err(e) = round(&mut queue, &mut state) {
                ready = Err(e);
                break;
            }
            if let Some(answer) = state.described.take() {
                ready = answer;
                break;
            }
        }
        let destroy = |why: String| {
            description.destroy();
            colour.destroy();
            if let Some(viewport) = &viewport {
                viewport.destroy();
            }
            subsurface.destroy();
            surface.destroy();
            let _ = connection.flush();
            why
        };
        if let Err(why) = ready {
            return Err(destroy(format!(
                "the compositor refused the PQ BT.2020 description: {why}"
            )));
        }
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
        })
    }

    /// Shows a picture across the window (`physical` pixels, `scale` per
    /// logical pixel), placed as `video_scale` says; the swap commits it.
    /// `after_draw` as in [`TenBitSurface::show`].
    pub(crate) fn show<R>(
        &mut self,
        picture: TenBitPicture<'_>,
        physical: (u32, u32),
        scale: f32,
        video_scale: VideoScale,
        after_draw: impl FnOnce() -> R,
    ) -> Result<R, String> {
        let logical = logical_size(physical, scale);
        if logical != self.logical {
            if !size_surface(&self.surface, self.viewport.as_ref(), physical, logical) {
                return Err(format!("the window's scale ({scale}) needs the viewporter"));
            }
            self.logical = logical;
        }
        let after = self.gl.show(picture, physical, video_scale, after_draw)?;
        // Nothing is expected here; keeps the queue from growing.
        let _ = self.queue.dispatch_pending(&mut self.state);
        Ok(after)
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

    #[test]
    fn logical_size_follows_the_scale() {
        assert_eq!(logical_size((3840, 2160), 2.0), (1920, 1080));
        assert_eq!(logical_size((2880, 1620), 1.5), (1920, 1080));
        assert_eq!(logical_size((1920, 1080), 0.0), (1920, 1080));
        assert_eq!(logical_size((1920, 1080), f32::NAN), (1920, 1080));
    }
}
