//! Raw Wayland plumbing: globals, outputs, shm buffers, subsurfaces.
//! The compositor does all compositing; we only push tiny buffers around.

use std::{
    os::fd::{AsFd, AsRawFd, OwnedFd},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use memmap2::MmapMut;
use wayland_client::{
    delegate_noop,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_compositor::WlCompositor,
        wl_output::{self, WlOutput},
        wl_region::WlRegion,
        wl_registry::WlRegistry,
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_subcompositor::WlSubcompositor,
        wl_subsurface::WlSubsurface,
        wl_surface::WlSurface,
    },
    Connection, Dispatch, EventQueue, QueueHandle,
};
use wayland_protocols::{
    wp::{
        cursor_shape::v1::client::{wp_cursor_shape_device_v1::WpCursorShapeDeviceV1, wp_cursor_shape_manager_v1::WpCursorShapeManagerV1},
        fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1,
        viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    },
    xdg::xdg_output::zv1::client::{
        zxdg_output_manager_v1::ZxdgOutputManagerV1,
        zxdg_output_v1::{self, ZxdgOutputV1},
    },
};
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::ZwlrLayerShellV1;

use crate::{image::RectF, overlay::Ui, record::StreamState, util::Res};

pub struct Output {
    pub wl: WlOutput,
    pub name: String,
    /// logical geometry in the global compositor space
    pub geom: RectF,
    pub mode: (i32, i32),
}

impl Output {
    /// Exact compositor scale (KWin uses multiples of 1/120), recovered from the
    /// native mode and the rounded logical size: 3840 / 2649 -> 174/120 = 1.45.
    pub fn scale(&self) -> f64 {
        if self.geom.w > 0.0 { (self.mode.0 as f64 * 120.0 / self.geom.w).round() / 120.0 } else { 1.0 }
    }

    /// Buffer size a client must use so one buffer pixel lands on exactly one
    /// device pixel (fractional-scale protocol rounding). Can exceed the mode by 1.
    pub fn buffer_size(&self) -> (u32, u32) {
        let s = self.scale();
        ((self.geom.w * s).round() as u32, (self.geom.h * s).round() as u32)
    }
}

pub struct App {
    pub _conn: Connection,
    pub qh: QueueHandle<App>,
    pub compositor: WlCompositor,
    pub subcompositor: WlSubcompositor,
    pub shm: WlShm,
    pub layer_shell: Option<ZwlrLayerShellV1>,
    pub viewporter: WpViewporter,
    pub spb: WpSinglePixelBufferManagerV1,
    pub frac: Option<WpFractionalScaleManagerV1>,
    pub cursor_shape: Option<WpCursorShapeManagerV1>,
    pub cursor_dev: Option<WpCursorShapeDeviceV1>,
    pub screencast: Option<ZkdeScreencastUnstableV1>,
    pub seat: Option<WlSeat>,
    pub outputs: Vec<Output>,
    pub ui: Option<Ui>,
    pub stream: StreamState,
    /// recording-indicator surfaces waiting for their first configure
    pub border_pending: Vec<(ZwlrLayerSurfaceV1Surface, WlSurface, WpViewport)>,
    pub border_clear: Option<WlBuffer>,
}

pub type ZwlrLayerSurfaceV1Surface = wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::ZwlrLayerSurfaceV1;

pub fn connect() -> Res<(App, EventQueue<App>)> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn)?;
    let qh = queue.handle();
    let need = |what: &str| format!("compositor lacks {what}");
    let compositor = globals.bind::<WlCompositor, _, _>(&qh, 4..=6, ()).map_err(|_| need("wl_compositor"))?;
    let subcompositor = globals.bind::<WlSubcompositor, _, _>(&qh, 1..=1, ()).map_err(|_| need("wl_subcompositor"))?;
    let shm = globals.bind::<WlShm, _, _>(&qh, 1..=1, ()).map_err(|_| need("wl_shm"))?;
    let viewporter = globals.bind::<WpViewporter, _, _>(&qh, 1..=1, ()).map_err(|_| need("wp_viewporter"))?;
    let spb = globals.bind::<WpSinglePixelBufferManagerV1, _, _>(&qh, 1..=1, ()).map_err(|_| need("single-pixel-buffer"))?;
    let xdg_mgr = globals.bind::<ZxdgOutputManagerV1, _, _>(&qh, 2..=3, ()).map_err(|_| need("xdg-output"))?;
    let layer_shell = globals.bind::<ZwlrLayerShellV1, _, _>(&qh, 1..=4, ()).ok();
    let frac = globals.bind::<WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ()).ok();
    let cursor_shape = globals.bind::<WpCursorShapeManagerV1, _, _>(&qh, 1..=1, ()).ok();
    let screencast = globals.bind::<ZkdeScreencastUnstableV1, _, _>(&qh, 1..=4, ()).ok();
    let seat = globals.bind::<WlSeat, _, _>(&qh, 1..=7, ()).ok();

    let mut outputs = Vec::new();
    globals.contents().with_list(|list| {
        for g in list.iter().filter(|g| g.interface == "wl_output") {
            let idx = outputs.len();
            let wl: WlOutput = globals.registry().bind(g.name, g.version.min(4), &qh, idx);
            xdg_mgr.get_xdg_output(&wl, &qh, idx);
            outputs.push(Output { wl, name: String::new(), geom: RectF::default(), mode: (0, 0) });
        }
    });

    let mut app = App {
        _conn: conn,
        qh,
        compositor,
        subcompositor,
        shm,
        layer_shell,
        viewporter,
        spb,
        frac,
        cursor_shape,
        cursor_dev: None,
        screencast,
        seat,
        outputs,
        ui: None,
        stream: StreamState::default(),
        border_pending: Vec::new(),
        border_clear: None,
    };
    queue.roundtrip(&mut app)?;
    queue.roundtrip(&mut app)?;
    app.outputs.retain(|o| !o.name.is_empty() && o.geom.w > 0.0 && o.mode.0 > 0);
    if app.outputs.is_empty() {
        return Err("no outputs found".into());
    }
    Ok((app, queue))
}

impl App {
    pub fn output_at(&self, x: f64, y: f64) -> Option<usize> {
        self.outputs.iter().position(|o| o.geom.contains(x, y))
    }

    pub fn empty_region(&self) -> WlRegion {
        self.compositor.create_region(&self.qh, ())
    }

    /// 1x1 buffer of a premultiplied color (components 0..=1).
    pub fn pixel(&self, r: f64, g: f64, b: f64, a: f64) -> WlBuffer {
        let c = |v: f64| ((v * a).clamp(0.0, 1.0) * u32::MAX as f64) as u32;
        self.spb.create_u32_rgba_buffer(c(r), c(g), c(b), (a.clamp(0.0, 1.0) * u32::MAX as f64) as u32, &self.qh, Arc::new(AtomicBool::new(false)))
    }

    pub fn sub(&self, parent: &WlSurface, kind: SurfKind, input: bool) -> Sub {
        let surf = self.compositor.create_surface(&self.qh, kind);
        let sub = self.subcompositor.get_subsurface(&surf, parent, &self.qh, ());
        let vp = self.viewporter.get_viewport(&surf, &self.qh, ());
        if !input {
            let r = self.empty_region();
            surf.set_input_region(Some(&r));
            r.destroy();
        }
        Sub { surf, sub, vp, cur: None, buf: None }
    }
}

/// What a wl_surface is, so input events can be routed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfKind {
    Main(usize),
    Label(usize),
    Bar(usize),
    Menu(usize),
    Deco,
}

/// A subsurface showing a (usually single-pixel) buffer stretched by a viewport.
pub struct Sub {
    pub surf: WlSurface,
    pub sub: WlSubsurface,
    pub vp: WpViewport,
    pub cur: Option<[i32; 4]>,
    /// buffer currently attached
    pub buf: Option<WlBuffer>,
}

impl Sub {
    /// Show `buf` at logical rect `r` (or hide when None). Parent commit applies it.
    pub fn set(&mut self, r: Option<[i32; 4]>, buf: &WlBuffer) {
        let r = r.filter(|r| r[2] > 0 && r[3] > 0);
        let same_buf = self.buf.as_ref() == Some(buf);
        if self.cur == r && (r.is_none() || same_buf) {
            return;
        }
        match r {
            Some(r) => {
                if self.cur.is_none() || !same_buf {
                    self.surf.attach(Some(buf), 0, 0);
                    self.surf.damage_buffer(0, 0, i32::MAX, i32::MAX);
                    self.buf = Some(buf.clone());
                }
                self.sub.set_position(r[0], r[1]);
                self.vp.set_destination(r[2], r[3]);
            }
            None => {
                self.surf.attach(None, 0, 0);
                self.buf = None;
            }
        }
        self.surf.commit();
        self.cur = r;
    }

    pub fn destroy(&self) {
        self.vp.destroy();
        self.sub.destroy();
        self.surf.destroy();
    }
}

/// A shm buffer backed by its own memfd, with release tracking.
pub struct ShmBuf {
    _fd: OwnedFd,
    pub map: MmapMut,
    pool: WlShmPool,
    pub buf: WlBuffer,
    pub w: i32,
    pub h: i32,
    pub busy: Arc<AtomicBool>,
}

impl ShmBuf {
    pub fn new(app: &App, w: i32, h: i32) -> Res<ShmBuf> {
        let size = (w * h * 4) as usize;
        let fd = crate::util::memfd("parsnip-ui", size)?;
        let map = unsafe { MmapMut::map_mut(fd.as_raw_fd())? };
        let pool = app.shm.create_pool(fd.as_fd(), size as i32, &app.qh, ());
        let busy = Arc::new(AtomicBool::new(false));
        let buf = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &app.qh, busy.clone());
        Ok(ShmBuf { _fd: fd, map, pool, buf, w, h, busy })
    }

    /// Wrap an existing memfd image (e.g. a screenshot) without copying.
    pub fn wrap(app: &App, fd: &OwnedFd, w: i32, h: i32, stride: i32) -> WlBuffer {
        let pool = app.shm.create_pool(fd.as_fd(), stride * h, &app.qh, ());
        let buf = pool.create_buffer(0, w, h, stride, wl_shm::Format::Xrgb8888, &app.qh, Arc::new(AtomicBool::new(false)));
        pool.destroy();
        buf
    }
}

impl Drop for ShmBuf {
    fn drop(&mut self) {
        self.buf.destroy();
        self.pool.destroy();
    }
}

// ---- dispatch ----

impl Dispatch<WlRegistry, GlobalListContents> for App {
    fn event(_: &mut Self, _: &WlRegistry, _: <WlRegistry as wayland_client::Proxy>::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlOutput, usize> for App {
    fn event(app: &mut Self, _: &WlOutput, ev: wl_output::Event, idx: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let Some(o) = app.outputs.get_mut(*idx) else { return };
        match ev {
            wl_output::Event::Name { name } => o.name = name,
            wl_output::Event::Mode { flags, width, height, .. } => {
                if let wayland_client::WEnum::Value(f) = flags {
                    if f.contains(wl_output::Mode::Current) {
                        o.mode = (width, height);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for App {
    fn event(app: &mut Self, _: &ZxdgOutputV1, ev: zxdg_output_v1::Event, idx: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let Some(o) = app.outputs.get_mut(*idx) else { return };
        match ev {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                o.geom.x = x as f64;
                o.geom.y = y as f64;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                o.geom.w = width as f64;
                o.geom.h = height as f64;
            }
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, Arc<AtomicBool>> for App {
    fn event(_: &mut Self, _: &WlBuffer, ev: wl_buffer::Event, busy: &Arc<AtomicBool>, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = ev {
            busy.store(false, Ordering::Release);
        }
    }
}

impl Dispatch<WlSurface, SurfKind> for App {
    fn event(_: &mut Self, _: &WlSurface, _: <WlSurface as wayland_client::Proxy>::Event, _: &SurfKind, _: &Connection, _: &QueueHandle<Self>) {}
}

delegate_noop!(App: WlCompositor);
delegate_noop!(App: WlSubcompositor);
delegate_noop!(App: WlSubsurface);
delegate_noop!(App: WlRegion);
delegate_noop!(App: ignore WlShm);
delegate_noop!(App: WlShmPool);
delegate_noop!(App: WpViewporter);
delegate_noop!(App: WpViewport);
delegate_noop!(App: WpSinglePixelBufferManagerV1);
delegate_noop!(App: WpFractionalScaleManagerV1);
delegate_noop!(App: WpCursorShapeManagerV1);
delegate_noop!(App: WpCursorShapeDeviceV1);
delegate_noop!(App: ZxdgOutputManagerV1);
delegate_noop!(App: ZwlrLayerShellV1);
delegate_noop!(App: ZkdeScreencastUnstableV1);
