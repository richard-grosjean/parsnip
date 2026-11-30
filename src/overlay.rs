//! Region selection overlay.
//!
//! One layer-shell surface per screen shows the frozen screenshot buffer at its
//! *native* pixel size (viewport maps it 1:1 onto the screen, no resampling).
//! Dimming and selection borders are single-pixel-buffer subsurfaces stretched by
//! viewports, so moving the selection costs the compositor a few rect updates and
//! costs us no drawing at all. Only the size label and toolbar are rasterised.

use std::time::Instant;

use wayland_client::{
    protocol::{
        wl_buffer::WlBuffer,
        wl_keyboard::{self, WlKeyboard},
        wl_pointer::{self, WlPointer},
        wl_seat::WlSeat,
        wl_surface::WlSurface,
    },
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::wp::{
    cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape,
    fractional_scale::v1::client::wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    viewporter::client::wp_viewport::WpViewport,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::Layer,
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::{
    config::Config,
    draw::{rgba, Canvas, Text},
    image::{to_device, RectF},
    kwin::Shot,
    util::Res,
    wl::{App, ShmBuf, Sub, SurfKind},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Shot,
    Record,
}

#[derive(Clone, Copy, Debug)]
pub enum Outcome {
    Cancel,
    /// Enter / double click: do the configured default (save and/or copy)
    Accept(RectF),
    Copy(RectF),
    Save(RectF),
    /// save, then open in an annotation editor
    Edit(RectF),
    Record(RectF),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Btn {
    Copy,
    Save,
    Edit,
    Record,
    Fps,
    Codec,
    Quality,
    Scale,
    Cursor,
    Cfr,
    /// opens the settings row
    More,
    Close,
}

enum Item {
    B(Btn, String),
    Sep,
}

const L: u8 = 1;
const R: u8 = 2;
const T: u8 = 4;
const B: u8 = 8;

enum Drag {
    None,
    New { ax: f64, ay: f64, moved: bool },
    Move { px: f64, py: f64, start: RectF, moved: bool },
    Resize { edges: u8, start: RectF },
}

struct Panel {
    sub: Sub,
    bufs: Vec<ShmBuf>,
    key: String,
    /// logical rect relative to the view
    rect: Option<[i32; 4]>,
    buttons: Vec<(Btn, RectF)>,
}

struct View {
    out: usize,
    surf: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    vp: WpViewport,
    frac: Option<WpFractionalScaleV1>,
    scale: f64,
    size: (i32, i32),
    configured: bool,
    bg: Option<WlBuffer>,
    dims: [Sub; 4],
    borders: [Sub; 4],
    label: Panel,
    bar: Panel,
    menu: Panel,
}

pub struct Ui {
    mode: Mode,
    pub cfg: Config,
    cfg_dirty: bool,
    views: Vec<View>,
    dim_buf: WlBuffer,
    border_buf: WlBuffer,
    text: Option<Text>,
    text_job: Option<std::thread::JoinHandle<Option<Text>>>,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    ptr: Option<(SurfKind, f64, f64)>,
    ptr_serial: u32,
    cursor: Option<Shape>,
    sel: Option<RectF>,
    drag: Drag,
    hover: Option<Btn>,
    menu_open: bool,
    shift: bool,
    ctrl: bool,
    last_click: Option<Instant>,
    outcome: Option<Outcome>,
    dirty: bool,
    shown: bool,
}

/// Frozen frames arriving from the capture threads: (output index, shot).
pub type Frames<'a> = (std::sync::mpsc::Receiver<(usize, Res<Shot>)>, &'a mut Vec<Option<Shot>>);

pub fn run(app: &mut App, queue: &mut EventQueue<App>, mode: Mode, cfg: Config, frozen: Option<Frames>) -> Res<(Outcome, Config)> {
    // font loads in parallel with surface setup and captures
    let text_job = std::thread::spawn(Text::load);
    let layer_shell = app.layer_shell.clone().ok_or("compositor lacks wlr-layer-shell")?;
    let qh = app.qh.clone();
    let mut views = Vec::new();
    for (i, o) in app.outputs.iter().enumerate() {
        let surf = app.compositor.create_surface(&qh, SurfKind::Main(i));
        let vp = app.viewporter.get_viewport(&surf, &qh, ());
        let frac = app.frac.as_ref().map(|f| f.get_fractional_scale(&surf, &qh, i));
        let layer = layer_shell.get_layer_surface(&surf, Some(&o.wl), Layer::Overlay, "snip-kde".into(), &qh, i);
        layer.set_anchor(Anchor::all());
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        surf.commit();
        // frozen frames are attached as each capture lands; record mode is see-through
        let bg = if frozen.is_some() { None } else { Some(app.pixel(0.0, 0.0, 0.0, 0.0)) };
        let mk = |k, input| app.sub(&surf, k, input);
        let dims = [mk(SurfKind::Deco, false), mk(SurfKind::Deco, false), mk(SurfKind::Deco, false), mk(SurfKind::Deco, false)];
        let borders = [mk(SurfKind::Deco, false), mk(SurfKind::Deco, false), mk(SurfKind::Deco, false), mk(SurfKind::Deco, false)];
        let panel = |k, input| Panel { sub: app.sub(&surf, k, input), bufs: Vec::new(), key: String::new(), rect: None, buttons: Vec::new() };
        let label = panel(SurfKind::Label(i), false);
        let bar = panel(SurfKind::Bar(i), true);
        let menu = panel(SurfKind::Menu(i), true);
        views.push(View { out: i, surf, layer, vp, frac, scale: o.scale(), size: (0, 0), configured: false, bg, dims, borders, label, bar, menu });
    }
    let (pointer, keyboard) = match &app.seat {
        Some(seat) => (Some(seat.get_pointer(&qh, ())), Some(seat.get_keyboard(&qh, ()))),
        None => (None, None),
    };
    app.ui = Some(Ui {
        mode,
        cfg,
        cfg_dirty: false,
        views,
        dim_buf: app.pixel(0.0, 0.0, 0.0, if std::env::var_os("MONOCLE_TEST_NODIM").is_some() { 0.0 } else { 0.45 }),
        border_buf: app.pixel(61.0 / 255.0, 174.0 / 255.0, 233.0 / 255.0, 1.0),
        text: None,
        text_job: Some(text_job),
        pointer,
        keyboard,
        ptr: None,
        ptr_serial: 0,
        cursor: None,
        sel: None,
        drag: Drag::None,
        hover: None,
        menu_open: false,
        shift: false,
        ctrl: false,
        last_click: None,
        outcome: None,
        dirty: true,
        shown: false,
    });

    // show each screen's frozen frame the moment its capture lands
    if let Some((rx, shots)) = frozen {
        shots.clear();
        shots.resize_with(app.outputs.len(), || None);
        for _ in 0..app.outputs.len() {
            let (i, shot) = rx.recv().map_err(|_| "capture thread died")?;
            let shot = shot?;
            let (bw, bh) = app.outputs[i].buffer_size();
            let (bw, bh) = (bw.min(shot.stride / 4), bh.min(shot.rows()));
            let buf = ShmBuf::wrap(app, &shot.fd, bw as i32, bh as i32, shot.stride as i32);
            shots[i] = Some(shot);
            queue.dispatch_pending(app)?; // pick up configures that arrived meanwhile
            let ui = app.ui.as_mut().unwrap();
            let v = &mut ui.views[i];
            if v.configured {
                v.surf.attach(Some(&buf), 0, 0);
                v.surf.damage_buffer(0, 0, i32::MAX, i32::MAX);
            }
            v.bg = Some(buf);
            ui.dirty = true;
            render(app);
            queue.flush()?;
        }
    }

    let res = loop {
        render(app);
        if let Some(o) = app.ui.as_ref().unwrap().outcome {
            break Ok(o);
        }
        // test hook: MONOCLE_TEST_SEL="x,y,w,h" (global logical) auto-accepts once mapped
        if let Some(v) = std::env::var_os("MONOCLE_TEST_SEL") {
            let ui = app.ui.as_mut().unwrap();
            if ui.views.iter().all(|v| v.configured && v.bg.is_some()) {
                let n: Vec<f64> = v.to_string_lossy().split(',').filter_map(|x| x.trim().parse().ok()).collect();
                if n.len() == 4 {
                    let s = RectF { x: n[0], y: n[1], w: n[2], h: n[3] };
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    break Ok(if mode == Mode::Record { Outcome::Record(s) } else { Outcome::Accept(s) });
                }
            }
        }
        if let Err(e) = queue.blocking_dispatch(app) {
            break Err(e.into());
        }
    };
    let ui = app.ui.take().unwrap();
    if ui.cfg_dirty {
        ui.cfg.save();
    }
    teardown(app, &ui);
    queue.roundtrip(app)?;
    res.map(|o| (o, ui.cfg))
}

fn teardown(app: &mut App, ui: &Ui) {
    if let Some(d) = app.cursor_dev.take() {
        d.destroy();
    }
    for v in &ui.views {
        for s in v.dims.iter().chain(v.borders.iter()) {
            s.destroy();
        }
        v.label.sub.destroy();
        v.bar.sub.destroy();
        v.menu.sub.destroy();
        if let Some(f) = &v.frac {
            f.destroy();
        }
        v.vp.destroy();
        v.layer.destroy();
        v.surf.destroy();
        if let Some(b) = &v.bg {
            b.destroy();
        }
    }
    ui.dim_buf.destroy();
    ui.border_buf.destroy();
    if let Some(p) = &ui.pointer {
        p.release();
    }
    if let Some(k) = &ui.keyboard {
        k.release();
    }
}

// ---------- geometry helpers ----------

fn norm(ax: f64, ay: f64, bx: f64, by: f64) -> RectF {
    RectF { x: ax.min(bx), y: ay.min(by), w: (ax - bx).abs(), h: (ay - by).abs() }
}

impl App {
    fn global(&self, ui: &Ui, kind: SurfKind, x: f64, y: f64) -> Option<(f64, f64)> {
        let (vi, ox, oy) = match kind {
            SurfKind::Main(i) => (i, 0.0, 0.0),
            SurfKind::Bar(i) => {
                let r = ui.views[i].bar.rect?;
                (i, r[0] as f64, r[1] as f64)
            }
            SurfKind::Label(i) => {
                let r = ui.views[i].label.rect?;
                (i, r[0] as f64, r[1] as f64)
            }
            SurfKind::Menu(i) => {
                let r = ui.views[i].menu.rect?;
                (i, r[0] as f64, r[1] as f64)
            }
            SurfKind::Deco => return None,
        };
        let g = self.outputs[ui.views[vi].out].geom;
        Some((g.x + ox + x, g.y + oy + y))
    }

    /// Snap a global logical rect to the device pixel grid of the screen it starts on.
    fn snap(&self, r: RectF) -> RectF {
        let Some(i) = self.output_at(r.x + 0.01, r.y + 0.01) else { return r };
        let o = &self.outputs[i];
        let s = o.scale();
        let f = |v: f64, origin: f64| ((v - origin) * s).round() / s + origin;
        let x = f(r.x, o.geom.x);
        let y = f(r.y, o.geom.y);
        RectF { x, y, w: (f(r.right(), o.geom.x) - x).max(1.0 / s), h: (f(r.bottom(), o.geom.y) - y).max(1.0 / s) }
    }

    fn bounds(&self) -> RectF {
        let mut b = self.outputs[0].geom;
        for o in &self.outputs[1..] {
            let r = b.right().max(o.geom.right());
            let btm = b.bottom().max(o.geom.bottom());
            b.x = b.x.min(o.geom.x);
            b.y = b.y.min(o.geom.y);
            b.w = r - b.x;
            b.h = btm - b.y;
        }
        b
    }

    /// Size of the result in pixels: native when inside one screen, otherwise at the
    /// largest scale involved.
    pub fn pixel_size(&self, sel: RectF) -> (u32, u32) {
        let hits: Vec<usize> = (0..self.outputs.len()).filter(|&i| self.outputs[i].geom.intersect(&sel).is_some()).collect();
        if hits.len() == 1 {
            let o = &self.outputs[hits[0]];
            let local = RectF { x: sel.x - o.geom.x, y: sel.y - o.geom.y, ..sel };
            let d = to_device(local, o.scale(), o.mode.0 as u32, o.mode.1 as u32);
            return (d.w, d.h);
        }
        let s = hits.iter().map(|&i| self.outputs[i].scale()).fold(1.0, f64::max);
        ((sel.w * s).round() as u32, (sel.h * s).round() as u32)
    }
}

fn edges_at(sel: RectF, x: f64, y: f64, tol: f64) -> u8 {
    let inside_x = x > sel.x - tol && x < sel.right() + tol;
    let inside_y = y > sel.y - tol && y < sel.bottom() + tol;
    if !(inside_x && inside_y) {
        return 0;
    }
    let mut e = 0;
    if (x - sel.x).abs() < tol {
        e |= L;
    } else if (x - sel.right()).abs() < tol {
        e |= R;
    }
    if (y - sel.y).abs() < tol {
        e |= T;
    } else if (y - sel.bottom()).abs() < tol {
        e |= B;
    }
    e
}

fn edge_shape(e: u8) -> Shape {
    match e {
        x if x == L | T => Shape::NwResize,
        x if x == R | B => Shape::SeResize,
        x if x == R | T => Shape::NeResize,
        x if x == L | B => Shape::SwResize,
        L | R => Shape::EwResize,
        _ => Shape::NsResize,
    }
}

// ---------- rendering ----------

fn render(app: &mut App) {
    let mut ui = app.ui.take().unwrap();
    if ui.dirty {
        ui.dirty = false;
        render_views(app, &mut ui);
        if !ui.shown && ui.views.iter().all(|v| v.configured && v.bg.is_some()) {
            ui.shown = true;
            crate::util::mark("overlay committed on all screens");
        }
    }
    update_cursor(app, &mut ui);
    app.ui = Some(ui);
}

fn render_views(app: &App, ui: &mut Ui) {
    if ui.text.is_none() {
        ui.text = ui.text_job.take().and_then(|j| j.join().ok()).flatten();
    }
    let sel = ui.sel;
    let dragging = !matches!(ui.drag, Drag::None);

    // where do the label and the toolbar go?
    let gp = ui.ptr.and_then(|(k, x, y)| app.global(ui, k, x, y));
    let label_out = match sel {
        Some(s) => app.output_at(s.x + 0.5, s.y + 0.5).or_else(|| app.output_at(s.right() - 0.5, s.bottom() - 0.5)),
        None => gp.and_then(|(x, y)| app.output_at(x, y)),
    };
    let bar_out = sel.filter(|_| !dragging).and_then(|s| {
        app.output_at(s.x + s.w / 2.0, s.bottom() - 0.5).or_else(|| app.output_at(s.x + 0.5, s.y + 0.5))
    });

    let label_text = match sel {
        Some(s) => {
            let (w, h) = app.pixel_size(s);
            format!("{w} × {h}")
        }
        None => match ui.mode {
            Mode::Shot => "Drag to select  ·  Click: whole screen  ·  Enter: capture screen  ·  Esc: cancel".into(),
            Mode::Record => "Select an area to record  ·  Click: whole screen  ·  Esc: cancel".into(),
        },
    };

    let mut items = Vec::new();
    if ui.mode == Mode::Shot {
        items.push(Item::B(Btn::Copy, "Copy".into()));
        items.push(Item::B(Btn::Save, "Save".into()));
        items.push(Item::B(Btn::Edit, "Annotate".into()));
    }
    items.push(Item::B(Btn::Record, "Record".into()));
    items.push(Item::Sep);
    items.push(Item::B(Btn::Fps, format!("{} fps", ui.cfg.fps)));
    items.push(Item::B(Btn::Codec, ui.cfg.codec.label().into()));
    items.push(Item::B(Btn::More, "•••".into()));
    items.push(Item::Sep);
    items.push(Item::B(Btn::Close, "×".into()));
    // rarely changed settings live behind •••
    let on = |b: bool| if b { "on" } else { "off" };
    let menu_items = [
        Item::B(Btn::Quality, format!("Quality: {}", ui.cfg.quality.label())),
        Item::B(Btn::Scale, format!("Resolution: {}%", ui.cfg.video_scale)),
        Item::B(Btn::Cursor, format!("Cursor: {}", on(ui.cfg.record_cursor))),
        Item::B(Btn::Cfr, format!("Constant fps: {}", on(ui.cfg.cfr))),
    ];
    let primary = if ui.mode == Mode::Record { Btn::Record } else { Btn::Save };

    for vi in 0..ui.views.len() {
        let v = &mut ui.views[vi];
        if !v.configured || v.bg.is_none() {
            continue;
        }
        let o = &app.outputs[v.out];
        let (w, h) = v.size;
        let local = sel.map(|s| {
            let x0 = (s.x - o.geom.x).round() as i32;
            let y0 = (s.y - o.geom.y).round() as i32;
            let x1 = (s.right() - o.geom.x).round() as i32;
            let y1 = (s.bottom() - o.geom.y).round() as i32;
            (x0, y0, x1.max(x0 + 1), y1.max(y0 + 1))
        });

        // dimming around the selection
        let clip = |r: [i32; 4]| -> Option<[i32; 4]> {
            let x0 = r[0].max(0);
            let y0 = r[1].max(0);
            let x1 = (r[0] + r[2]).min(w);
            let y1 = (r[1] + r[3]).min(h);
            (x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
        };
        let dims: [Option<[i32; 4]>; 4] = match local.and_then(|(x0, y0, x1, y1)| clip([x0, y0, x1 - x0, y1 - y0])) {
            Some([ix, iy, iw, ih]) => [
                Some([0, 0, w, iy]),
                Some([0, iy + ih, w, h - iy - ih]),
                Some([0, iy, ix, ih]),
                Some([ix + iw, iy, w - ix - iw, ih]),
            ],
            None => [Some([0, 0, w, h]), None, None, None],
        };
        for (s, r) in v.dims.iter_mut().zip(dims) {
            s.set(r, &ui.dim_buf);
        }
        let borders: [Option<[i32; 4]>; 4] = match local {
            Some((x0, y0, x1, y1)) => [
                clip([x0 - 1, y0 - 1, x1 - x0 + 2, 1]),
                clip([x0 - 1, y1, x1 - x0 + 2, 1]),
                clip([x0 - 1, y0, 1, y1 - y0]),
                clip([x1, y0, 1, y1 - y0]),
            ],
            None => [None; 4],
        };
        for (s, r) in v.borders.iter_mut().zip(borders) {
            s.set(r, &ui.border_buf);
        }

        // label
        if label_out == Some(v.out) {
            if let Some(text) = &ui.text {
                let (lw, lh) = measure(text, &[Item::B(Btn::Close, label_text.clone())], 12.0, 24, 8.0);
                let pos = match local {
                    Some((x0, y0, _, _)) => {
                        let y = if y0 - lh - 6 >= 0 { y0 - lh - 6 } else { y0 + 6 };
                        [x0.clamp(0, (w - lw).max(0)), y.clamp(0, (h - lh).max(0))]
                    }
                    None => [(w - lw) / 2, (h - lh) / 2],
                };
                let items = [Item::B(Btn::Close, label_text.clone())];
                draw_panel(app, text, &mut v.label, v.scale, &items, None, None, 12.0, 24, 8.0, pos);
            }
        } else {
            hide_panel(&mut v.label);
        }

        // toolbar
        if bar_out == Some(v.out) {
            if let (Some(text), Some((x0, y0, x1, y1))) = (&ui.text, local) {
                let (bw, bh) = measure(text, &items, 13.0, 34, 11.0);
                let cx = (x0 + x1) / 2;
                let mut y = y1 + 10;
                if y + bh > h - 8 {
                    y = y0 - bh - 10;
                    if y < 8 {
                        y = y1 - bh - 10;
                    }
                }
                let x = (cx - bw / 2).clamp(8, (w - bw - 8).max(8));
                let y = y.clamp(0, (h - bh).max(0));
                let hl = if ui.menu_open { Some(Btn::More) } else { ui.hover };
                draw_panel(app, text, &mut v.bar, v.scale, &items, hl.or(ui.hover), Some(primary), 13.0, 34, 11.0, [x, y]);
                if ui.menu_open {
                    // settings row on the side of the toolbar away from the selection
                    let (mw, mh) = measure(text, &menu_items, 13.0, 34, 11.0);
                    let my = if y >= y1 { y + bh + 6 } else { y - mh - 6 };
                    let mx = (cx - mw / 2).clamp(8, (w - mw - 8).max(8));
                    draw_panel(app, text, &mut v.menu, v.scale, &menu_items, ui.hover, None, 13.0, 34, 11.0, [mx, my.clamp(0, (h - mh).max(0))]);
                } else {
                    hide_panel(&mut v.menu);
                }
            }
        } else {
            hide_panel(&mut v.bar);
            hide_panel(&mut v.menu);
        }
        v.surf.commit();
    }
}

/// Size factor for toolbar, menu and label, on top of the per-monitor scale.
/// Metrics below are written for a 13 px toolbar font; this makes it 16 px (12 pt).
const UI: f32 = 16.0 / 13.0;

/// Panel size in logical px.
fn measure(text: &Text, items: &[Item], font: f32, height: i32, pad: f32) -> (i32, i32) {
    let (w, h) = measure_units(text, items, font, height, pad);
    ((w * UI).ceil() as i32, (h * UI).ceil() as i32)
}

/// Panel size in unscaled design units.
fn measure_units(text: &Text, items: &[Item], font: f32, height: i32, pad: f32) -> (f32, f32) {
    let mut w = 6.0;
    for it in items {
        w += match it {
            Item::B(b, s) => text.width(s, font) + pad * 2.0 + if *b == Btn::Record { 14.0 } else { 0.0 },
            Item::Sep => 9.0,
        };
    }
    (w + 6.0, height as f32)
}

fn hide_panel(p: &mut Panel) {
    if p.rect.is_some() {
        p.sub.surf.attach(None, 0, 0);
        p.sub.surf.commit();
        p.rect = None;
        p.key.clear();
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_panel(
    app: &App,
    text: &Text,
    p: &mut Panel,
    scale: f64,
    items: &[Item],
    hover: Option<Btn>,
    primary: Option<Btn>,
    font: f32,
    height: i32,
    pad: f32,
    pos: [i32; 2],
) {
    let (lw, lh) = measure(text, items, font, height, pad);
    let key = {
        let mut k = format!("{scale}|{hover:?}|");
        for it in items {
            if let Item::B(b, s) = it {
                k.push_str(&format!("{b:?}={s};"));
            }
        }
        k
    };
    let rect = [pos[0], pos[1], lw, lh];
    if key == p.key {
        if p.rect != Some(rect) {
            p.sub.sub.set_position(pos[0], pos[1]);
            p.sub.surf.commit();
            p.rect = Some(rect);
        }
        return;
    }
    let (dw, dh) = ((lw as f64 * scale).round() as i32, (lh as f64 * scale).round() as i32);
    // drawing works in design units; s maps them to device px, u to logical px
    let (uw, uh) = measure_units(text, items, font, height, pad);
    let s = dw as f32 / uw;
    let u = lw as f32 / uw;
    let lh = uh;
    p.bufs.retain(|b| b.w == dw && b.h == dh);
    let idx = match p.bufs.iter().position(|b| !b.busy.load(std::sync::atomic::Ordering::Acquire)) {
        Some(i) => i,
        None => {
            if p.bufs.len() >= 2 {
                p.bufs.remove(0);
            }
            match ShmBuf::new(app, dw, dh) {
                Ok(b) => p.bufs.push(b),
                Err(e) => {
                    eprintln!("snip-kde: {e}");
                    return;
                }
            }
            p.bufs.len() - 1
        }
    };
    let buf = &mut p.bufs[idx];
    let mut cv = Canvas { buf: &mut buf.map[..], w: dw, h: dh };
    cv.clear();
    cv.round_rect(0.0, 0.0, dw as f32, dh as f32, 7.0 * s, rgba(32, 35, 38, 238));
    p.buttons.clear();
    let mut x = 6.0;
    let white = rgba(252, 252, 252, 255);
    for it in items {
        match it {
            Item::Sep => {
                cv.round_rect((x + 4.0) * s, 9.0 * s, 1.0 * s, (lh - 18.0) * s, 0.0, rgba(255, 255, 255, 50));
                x += 9.0;
            }
            Item::B(b, label) => {
                let extra = if *b == Btn::Record { 14.0 } else { 0.0 };
                let bw = text.width(label, font) + pad * 2.0 + extra;
                let (by, bh) = (4.0, lh - 8.0);
                if primary == Some(*b) {
                    let a = if hover == Some(*b) { 255 } else { 220 };
                    cv.round_rect(x * s, by * s, bw * s, bh * s, 5.0 * s, rgba(61, 174, 233, a));
                } else if hover == Some(*b) {
                    cv.round_rect(x * s, by * s, bw * s, bh * s, 5.0 * s, rgba(255, 255, 255, 34));
                }
                let mut tx = x + pad;
                if *b == Btn::Record {
                    cv.circle((tx + 4.5) * s, lh / 2.0 * s, 4.5 * s, rgba(237, 21, 21, 255));
                    tx += extra;
                }
                text.draw(&mut cv, label, tx * s, lh / 2.0 * s, font * s, white);
                p.buttons.push((*b, RectF { x: (x * u) as f64, y: (by * u) as f64, w: (bw * u) as f64, h: (bh * u) as f64 }));
                x += bw;
            }
        }
    }
    buf.busy.store(true, std::sync::atomic::Ordering::Release);
    p.sub.surf.attach(Some(&buf.buf), 0, 0);
    p.sub.surf.damage_buffer(0, 0, dw, dh);
    p.sub.vp.set_destination(rect[2], rect[3]);
    p.sub.sub.set_position(pos[0], pos[1]);
    p.sub.surf.commit();
    p.rect = Some(rect);
    p.key = key;
}

fn update_cursor(app: &mut App, ui: &mut Ui) {
    let Some((kind, x, y)) = ui.ptr else { return };
    let shape = match (&ui.drag, kind) {
        (_, SurfKind::Bar(_) | SurfKind::Menu(_)) => Shape::Pointer,
        (Drag::Move { .. }, _) => Shape::Grabbing,
        (Drag::Resize { edges, .. }, _) => edge_shape(*edges),
        (Drag::New { .. }, _) => Shape::Crosshair,
        (Drag::None, _) => match (ui.sel, app.global(ui, kind, x, y)) {
            (Some(s), Some((gx, gy))) => match edges_at(s, gx, gy, 8.0) {
                0 if s.contains(gx, gy) => Shape::Move,
                0 => Shape::Crosshair,
                e => edge_shape(e),
            },
            _ => Shape::Crosshair,
        },
    };
    if ui.cursor == Some(shape) {
        return;
    }
    if app.cursor_dev.is_none() {
        if let (Some(m), Some(p)) = (&app.cursor_shape, &ui.pointer) {
            app.cursor_dev = Some(m.get_pointer(p, &app.qh, ()));
        }
    }
    if let Some(d) = &app.cursor_dev {
        d.set_shape(ui.ptr_serial, shape);
        ui.cursor = Some(shape);
    }
}

// ---------- input ----------

/// Some(button under pointer) when the pointer is on the toolbar or settings row.
fn panel_hit(ui: &Ui, kind: SurfKind, x: f64, y: f64) -> Option<Option<Btn>> {
    let p = match kind {
        SurfKind::Bar(i) => &ui.views[i].bar,
        SurfKind::Menu(i) => &ui.views[i].menu,
        _ => return None,
    };
    Some(p.buttons.iter().find(|(_, r)| r.contains(x, y)).map(|(b, _)| *b))
}

impl App {
    fn on_press(&mut self, ui: &mut Ui, button: u32) {
        let Some((kind, x, y)) = ui.ptr else { return };
        if let Some(hit) = panel_hit(ui, kind, x, y) {
            if button != 0x110 {
                return;
            }
            if let (Some(b), Some(sel)) = (hit, ui.sel) {
                match b {
                    Btn::Copy => ui.outcome = Some(Outcome::Copy(sel)),
                    Btn::Save => ui.outcome = Some(Outcome::Save(sel)),
                    Btn::Edit => ui.outcome = Some(Outcome::Edit(sel)),
                    Btn::Record => ui.outcome = Some(Outcome::Record(sel)),
                    Btn::Close => ui.outcome = Some(Outcome::Cancel),
                    Btn::Fps => ui.cfg.cycle_fps(),
                    Btn::Codec => ui.cfg.cycle_codec(),
                    Btn::Quality => ui.cfg.cycle_quality(),
                    Btn::Scale => ui.cfg.cycle_scale(),
                    Btn::Cursor => ui.cfg.record_cursor = !ui.cfg.record_cursor,
                    Btn::Cfr => ui.cfg.cfr = !ui.cfg.cfr,
                    Btn::More => ui.menu_open = !ui.menu_open,
                }
                if !matches!(b, Btn::Copy | Btn::Save | Btn::Edit | Btn::Record | Btn::Close | Btn::More) {
                    ui.cfg_dirty = true;
                }
                ui.dirty = true;
            }
            return;
        }
        let Some((gx, gy)) = self.global(ui, kind, x, y) else { return };
        match button {
            0x111 => {
                // right click: clear selection, or cancel
                if ui.sel.take().is_none() {
                    ui.outcome = Some(Outcome::Cancel);
                }
                ui.drag = Drag::None;
                ui.dirty = true;
            }
            0x110 => {
                ui.menu_open = false;
                ui.drag = match ui.sel {
                    Some(s) => match edges_at(s, gx, gy, 8.0) {
                        0 if s.contains(gx, gy) => Drag::Move { px: gx, py: gy, start: s, moved: false },
                        0 => Drag::New { ax: gx, ay: gy, moved: false },
                        e => Drag::Resize { edges: e, start: s },
                    },
                    None => Drag::New { ax: gx, ay: gy, moved: false },
                };
                ui.dirty = true;
            }
            _ => {}
        }
    }

    fn on_motion(&mut self, ui: &mut Ui) {
        let Some((kind, x, y)) = ui.ptr else { return };
        if let Some(hit) = panel_hit(ui, kind, x, y) {
            if hit != ui.hover {
                ui.hover = hit;
                ui.dirty = true;
            }
            return;
        }
        if ui.hover.take().is_some() {
            ui.dirty = true;
        }
        let Some((gx, gy)) = self.global(ui, kind, x, y) else { return };
        let bounds = self.bounds();
        match &mut ui.drag {
            Drag::None => {
                if ui.sel.is_none() {
                    ui.dirty = true; // hint label follows the pointer between screens
                }
            }
            Drag::New { ax, ay, moved } => {
                if *moved || (gx - *ax).abs() > 3.0 || (gy - *ay).abs() > 3.0 {
                    *moved = true;
                    let gx = gx.clamp(bounds.x, bounds.right());
                    let gy = gy.clamp(bounds.y, bounds.bottom());
                    ui.sel = Some(norm(*ax, *ay, gx, gy));
                    ui.dirty = true;
                }
            }
            Drag::Move { px, py, start, moved } => {
                let dx = gx - *px;
                let dy = gy - *py;
                if *moved || dx.abs() > 1.0 || dy.abs() > 1.0 {
                    *moved = true;
                    let x = (start.x + dx).clamp(bounds.x, bounds.right() - start.w);
                    let y = (start.y + dy).clamp(bounds.y, bounds.bottom() - start.h);
                    ui.sel = Some(RectF { x, y, ..*start });
                    ui.dirty = true;
                }
            }
            Drag::Resize { edges, start } => {
                let (mut x0, mut y0, mut x1, mut y1) = (start.x, start.y, start.right(), start.bottom());
                let gx = gx.clamp(bounds.x, bounds.right());
                let gy = gy.clamp(bounds.y, bounds.bottom());
                if *edges & L != 0 {
                    x0 = gx;
                }
                if *edges & R != 0 {
                    x1 = gx;
                }
                if *edges & T != 0 {
                    y0 = gy;
                }
                if *edges & B != 0 {
                    y1 = gy;
                }
                ui.sel = Some(norm(x0, y0, x1, y1));
                ui.dirty = true;
            }
        }
    }

    fn on_release(&mut self, ui: &mut Ui, button: u32) {
        if button != 0x110 {
            return;
        }
        let drag = std::mem::replace(&mut ui.drag, Drag::None);
        match drag {
            Drag::New { ax, ay, moved: false } => {
                // plain click: select the whole screen under the pointer
                if let Some(i) = self.output_at(ax, ay) {
                    ui.sel = Some(self.outputs[i].geom);
                }
            }
            Drag::Move { moved: false, .. } => {
                let now = Instant::now();
                if ui.last_click.is_some_and(|t| now.duration_since(t).as_millis() < 400) {
                    ui.outcome = ui.sel.map(|s| if ui.mode == Mode::Record { Outcome::Record(s) } else { Outcome::Accept(s) });
                }
                ui.last_click = Some(now);
            }
            _ => {}
        }
        if let Some(s) = ui.sel {
            ui.sel = Some(self.snap(s));
        }
        ui.dirty = true;
    }

    fn on_key(&mut self, ui: &mut Ui, key: u32) {
        let pointer_screen = || {
            ui.ptr.and_then(|(k, x, y)| self.global(ui, k, x, y)).and_then(|(x, y)| self.output_at(x, y)).map(|i| self.outputs[i].geom)
        };
        match key {
            1 => ui.outcome = Some(Outcome::Cancel),
            28 | 96 => {
                let s = ui.sel.or_else(pointer_screen);
                ui.outcome = s.map(|s| if ui.mode == Mode::Record { Outcome::Record(s) } else { Outcome::Accept(s) });
            }
            46 if ui.ctrl => ui.outcome = ui.sel.map(Outcome::Copy),
            31 if ui.ctrl => ui.outcome = ui.sel.map(Outcome::Save),
            18 if ui.ctrl => ui.outcome = ui.sel.map(Outcome::Edit),
            19 => ui.outcome = ui.sel.or_else(pointer_screen).map(Outcome::Record),
            103 | 108 | 105 | 106 => {
                let Some(mut s) = ui.sel else { return };
                let i = self.output_at(s.x + 0.01, s.y + 0.01).unwrap_or(0);
                let step = 1.0 / self.outputs[i].scale(); // one device pixel
                let (dx, dy) = match key {
                    103 => (0.0, -step),
                    108 => (0.0, step),
                    105 => (-step, 0.0),
                    _ => (step, 0.0),
                };
                if ui.shift {
                    s.w = (s.w + dx).max(step);
                    s.h = (s.h + dy).max(step);
                } else {
                    s.x += dx;
                    s.y += dy;
                }
                ui.sel = Some(self.snap(s));
                ui.dirty = true;
            }
            _ => {}
        }
    }
}

// ---------- dispatch ----------

impl Dispatch<ZwlrLayerSurfaceV1, usize> for App {
    fn event(app: &mut Self, layer: &ZwlrLayerSurfaceV1, ev: zwlr_layer_surface_v1::Event, vi: &usize, _: &Connection, _: &QueueHandle<Self>) {
        if *vi == usize::MAX {
            return crate::record::border_configure(app, layer, ev);
        }
        let Some(ui) = app.ui.as_mut() else { return };
        match ev {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                layer.ack_configure(serial);
                let v = &mut ui.views[*vi];
                v.size = (width as i32, height as i32);
                if !v.configured {
                    v.configured = true;
                    if let Some(bg) = &v.bg {
                        v.surf.attach(Some(bg), 0, 0);
                        v.surf.damage_buffer(0, 0, i32::MAX, i32::MAX);
                    }
                }
                v.vp.set_destination(width as i32, height as i32);
                ui.dirty = true;
            }
            zwlr_layer_surface_v1::Event::Closed => ui.outcome = Some(Outcome::Cancel),
            _ => {}
        }
    }
}

impl Dispatch<WpFractionalScaleV1, usize> for App {
    fn event(app: &mut Self, _: &WpFractionalScaleV1, ev: wp_fractional_scale_v1::Event, vi: &usize, _: &Connection, _: &QueueHandle<Self>) {
        if let (Some(ui), wp_fractional_scale_v1::Event::PreferredScale { scale }) = (app.ui.as_mut(), ev) {
            ui.views[*vi].scale = scale as f64 / 120.0;
            ui.dirty = true;
        }
    }
}

impl Dispatch<WlSeat, ()> for App {
    fn event(_: &mut Self, _: &WlSeat, _: <WlSeat as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlPointer, ()> for App {
    fn event(app: &mut Self, _: &WlPointer, ev: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let Some(mut ui) = app.ui.take() else { return };
        match ev {
            wl_pointer::Event::Enter { serial, surface, surface_x, surface_y } => {
                if let Some(k) = surface.data::<SurfKind>() {
                    ui.ptr = Some((*k, surface_x, surface_y));
                    ui.ptr_serial = serial;
                    ui.cursor = None;
                    app.on_motion(&mut ui);
                }
            }
            wl_pointer::Event::Leave { .. } => {
                if ui.hover.take().is_some() {
                    ui.dirty = true;
                }
            }
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                if let Some(p) = &mut ui.ptr {
                    p.1 = surface_x;
                    p.2 = surface_y;
                    app.on_motion(&mut ui);
                }
            }
            wl_pointer::Event::Button { button, state, .. } => match state {
                WEnum::Value(wl_pointer::ButtonState::Pressed) => app.on_press(&mut ui, button),
                WEnum::Value(wl_pointer::ButtonState::Released) => app.on_release(&mut ui, button),
                _ => {}
            },
            _ => {}
        }
        app.ui = Some(ui);
    }
}

impl Dispatch<WlKeyboard, ()> for App {
    fn event(app: &mut Self, _: &WlKeyboard, ev: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let Some(mut ui) = app.ui.take() else { return };
        match ev {
            wl_keyboard::Event::Key { key, state: WEnum::Value(wl_keyboard::KeyState::Pressed), .. } => app.on_key(&mut ui, key),
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                ui.shift = mods_depressed & 1 != 0;
                ui.ctrl = mods_depressed & 4 != 0;
            }
            _ => {}
        }
        app.ui = Some(ui);
    }
}
