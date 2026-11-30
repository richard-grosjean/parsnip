//! Screen recording: KWin screencast (zkde_screencast) -> PipeWire -> GStreamer.
//! Hardware path: DMA-BUF frames go straight into VA-API (vapostproc for crop /
//! scale / NV12 conversion, vah264enc for encoding); the CPU never touches pixels.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use dbus::{blocking::Connection as DBus, message::MatchRule};
use gstreamer as gst;
use gst::prelude::*;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_stream_unstable_v1::{self, ZkdeScreencastStreamUnstableV1};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::Layer,
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::{
    config::{Codec, Config},
    image::{to_device, RectF},
    util::{self, Res},
    wl::{App, Sub, SurfKind},
};

#[derive(Default)]
pub struct StreamState {
    pub node: Option<u32>,
    pub failed: Option<String>,
    pub closed: bool,
}

static STOP: AtomicBool = AtomicBool::new(false);
/// eventfd that wakes the main loop (signals, GStreamer EOS/errors)
static WAKE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

fn wake() {
    let fd = WAKE.load(Ordering::SeqCst);
    if fd >= 0 {
        let one: u64 = 1;
        unsafe { libc::write(fd, &one as *const u64 as *const _, 8) };
    }
}

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    wake(); // write(2) is async-signal-safe
}

pub fn pidfile() -> PathBuf {
    util::runtime_dir().join("snip-kde-record.pid")
}

/// If a recording is running, ask it to stop. Returns true if one was found.
pub fn stop_running() -> bool {
    let Ok(s) = std::fs::read_to_string(pidfile()) else { return false };
    let Ok(pid) = s.trim().parse::<i32>() else { return false };
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    if comm.trim() != "snip-kde" {
        let _ = std::fs::remove_file(pidfile());
        return false;
    }
    unsafe { libc::kill(pid, libc::SIGINT) == 0 }
}

enum Source {
    /// whole screen, optionally cropped to a device-pixel rect
    Output { idx: usize, crop: Option<(u32, u32, u32, u32)> },
    /// area spanning screens, rendered by KWin at `scale`
    Region { rect: RectF, scale: f64 },
}

fn even(v: u32) -> u32 {
    (v & !1).max(2)
}

pub fn run(app: &mut App, queue: &mut EventQueue<App>, sel: RectF, cfg: &Config) -> Res<()> {
    let screencast = app.screencast.clone().ok_or(
        "KWin did not grant zkde_screencast. Run install.sh so KWin trusts the snip-kde binary.",
    )?;
    gst::init()?;

    // --- pick the cheapest exact source ---
    let hits: Vec<usize> = (0..app.outputs.len()).filter(|&i| app.outputs[i].geom.intersect(&sel).is_some()).collect();
    let (source, out_w, out_h) = if hits.len() == 1 {
        let o = &app.outputs[hits[0]];
        let local = RectF { x: sel.x - o.geom.x, y: sel.y - o.geom.y, ..sel };
        let mut d = to_device(local, o.scale(), o.mode.0 as u32, o.mode.1 as u32);
        // H.264 4:2:0 wants even sizes; trim a pixel rather than resample
        d.w = even(d.w);
        d.h = even(d.h);
        let full = d.x == 0 && d.y == 0 && d.w == even(o.mode.0 as u32) && d.h == even(o.mode.1 as u32);
        let crop = (!full).then(|| {
            let (mw, mh) = (o.mode.0 as u32, o.mode.1 as u32);
            (d.x, d.y, mw - d.x - d.w, mh - d.y - d.h) // left, top, right, bottom
        });
        (Source::Output { idx: hits[0], crop }, d.w, d.h)
    } else {
        let scale = hits.iter().map(|&i| app.outputs[i].scale()).fold(1.0, f64::max);
        let rect = RectF { x: sel.x.round(), y: sel.y.round(), w: sel.w.round(), h: sel.h.round() };
        (Source::Region { rect, scale }, even((rect.w * scale).round() as u32), even((rect.h * scale).round() as u32))
    };
    let pct = cfg.video_scale.clamp(10, 100);
    let (enc_w, enc_h) = if pct == 100 { (out_w, out_h) } else { (even(out_w * pct / 100), even(out_h * pct / 100)) };

    // --- recording indicator (outside the captured area) ---
    let full_screen = matches!(source, Source::Output { crop: None, .. });
    let border = if full_screen { None } else { Some(Border::show(app, sel)) };

    // --- start the KWin stream ---
    let pointer = if cfg.record_cursor { 2 } else { 1 }; // embedded : hidden
    let qh = app.qh.clone();
    let stream = match &source {
        Source::Output { idx, .. } => screencast.stream_output(&app.outputs[*idx].wl, pointer, &qh, ()),
        Source::Region { rect, scale } => {
            if screencast.version() < 3 {
                return Err("KWin too old for region screencasts".into());
            }
            screencast.stream_region(rect.x as i32, rect.y as i32, rect.w as u32, rect.h as u32, *scale, pointer, &qh, ())
        }
    };
    app.stream = StreamState::default();
    let t0 = Instant::now();
    while app.stream.node.is_none() {
        if let Some(e) = &app.stream.failed {
            return Err(format!("KWin screencast failed: {e}").into());
        }
        if t0.elapsed() > Duration::from_secs(5) {
            return Err("timed out waiting for KWin screencast".into());
        }
        queue.roundtrip(app)?;
    }
    let node = app.stream.node.unwrap();

    // --- pipeline ---
    let path = util::unique_path(&cfg.video_dir, "Screencast", "mp4");
    std::fs::create_dir_all(&cfg.video_dir)?;
    let (desc, enc_note) = pipeline_desc(node, &source, enc_w, enc_h, cfg, &path);
    if std::env::var_os("MONOCLE_DEBUG").is_some() {
        eprintln!("snip-kde: pipeline: {desc}");
    }
    let pipeline = gst::parse::launch(&desc)?.downcast::<gst::Pipeline>().map_err(|_| "not a pipeline")?;
    let bus = pipeline.bus().unwrap();
    if !cfg.cfr {
        // cap the frame rate exactly: drop frames closer than ~1/fps to the last kept one
        if let Some(pad) = pipeline.by_name("limit").and_then(|e| e.static_pad("src")) {
            let min_gap = 1_000_000_000u64 * 95 / 100 / cfg.fps.max(1) as u64;
            let last = std::sync::Mutex::new(None::<u64>);
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                let Some(pts) = info.buffer().and_then(|b| b.pts()).map(|t| t.nseconds()) else { return gst::PadProbeReturn::Ok };
                let mut l = last.lock().unwrap();
                if l.is_some_and(|p| pts < p + min_gap) {
                    return gst::PadProbeReturn::Drop;
                }
                *l = Some(pts);
                gst::PadProbeReturn::Ok
            });
        }
    }
    let efd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    WAKE.store(efd, Ordering::SeqCst);
    // wake the loop only for messages we act on; everything else stays silent
    bus.set_sync_handler(|_, msg| {
        if matches!(msg.type_(), gst::MessageType::Eos | gst::MessageType::Error) {
            wake();
        }
        gst::BusSyncReply::Pass
    });

    std::fs::write(pidfile(), std::process::id().to_string())?;
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
    pipeline.set_state(gst::State::Playing)?;

    // notification with a Stop button
    // private channel with watch enabled so its socket can join our poll set
    let dbus = dbus::channel::Channel::get_private(dbus::channel::BusType::Session).ok().map(|mut ch| {
        ch.set_watch_enabled(true);
        DBus::from(ch)
    });
    let stop_clicked = Arc::new(AtomicBool::new(false));
    let mut note_id = 0;
    if let Some(c) = &dbus {
        let body = format!("{enc_w}×{enc_h} · {} fps · {} · {enc_note}", cfg.fps, cfg.quality.label());
        note_id = util::notify(c, 0, "Recording", &body, &[], &["stop", "Stop"], 0).unwrap_or(0);
        let flag = stop_clicked.clone();
        let id = note_id;
        let _ = c.add_match(
            MatchRule::new_signal(util::NOTIFY_DEST, "ActionInvoked"),
            move |(nid, action): (u32, String), _, _| {
                if nid == id && action == "stop" {
                    flag.store(true, Ordering::SeqCst);
                }
                true
            },
        );
        let flag = stop_clicked.clone();
        let _ = c.add_match(MatchRule::new_signal(util::NOTIFY_DEST, "NotificationClosed"), move |(nid, reason): (u32, u32), _, _| {
            // 2 = dismissed by the user
            if nid == id && reason == 2 {
                flag.store(true, Ordering::SeqCst);
            }
            true
        });
    }

    // --- main loop: fully event-driven, sleeps in poll() with no timeout ---
    let dbus_fd = dbus.as_ref().map(|c| c.channel().watch().fd);
    let mut error = None;
    'run: loop {
        while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Eos, gst::MessageType::Error]) {
            if let gst::MessageView::Error(e) = msg.view() {
                error = Some(format!("{} ({})", e.error(), e.debug().unwrap_or_default()));
            }
            break 'run;
        }
        if let Some(c) = &dbus {
            while c.process(Duration::ZERO).unwrap_or(false) {}
        }
        let _ = queue.dispatch_pending(app);
        let _ = queue.flush();
        if STOP.load(Ordering::SeqCst) || stop_clicked.load(Ordering::SeqCst) || app.stream.closed || app.stream.failed.is_some() {
            break;
        }
        let guard = queue.prepare_read();
        let mut fds = vec![libc::pollfd { fd: efd, events: libc::POLLIN, revents: 0 }];
        if let Some(fd) = dbus_fd {
            fds.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        }
        if let Some(g) = &guard {
            fds.push(libc::pollfd { fd: std::os::fd::AsRawFd::as_raw_fd(&g.connection_fd()), events: libc::POLLIN, revents: 0 });
        }
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        let mut sink = 0u64;
        unsafe { libc::read(efd, &mut sink as *mut u64 as *mut _, 8) };
        if let Some(g) = guard {
            if fds.last().is_some_and(|f| f.revents & libc::POLLIN != 0) {
                let _ = g.read();
            }
        }
    }

    // --- finish the file properly ---
    if error.is_none() {
        pipeline.send_event(gst::event::Eos::new());
        let deadline = gst::ClockTime::from_seconds(10);
        if let Some(msg) = bus.timed_pop_filtered(deadline, &[gst::MessageType::Eos, gst::MessageType::Error]) {
            if let gst::MessageView::Error(e) = msg.view() {
                error = Some(format!("{}", e.error()));
            }
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    stream.close();
    if let Some(b) = border {
        b.destroy();
    }
    let _ = queue.roundtrip(app);
    let _ = std::fs::remove_file(pidfile());
    WAKE.store(-1, Ordering::SeqCst);
    unsafe { libc::close(efd) };

    if let Some(c) = &dbus {
        if note_id != 0 {
            let p = c.with_proxy(util::NOTIFY_DEST, util::NOTIFY_PATH, Duration::from_secs(2));
            let _: Result<(), _> = p.method_call(util::NOTIFY_DEST, "CloseNotification", (note_id,));
        }
    }
    if let Some(e) = error {
        let _ = std::fs::remove_file(&path);
        return Err(format!("recording failed: {e}").into());
    }
    if cfg.notify {
        util::notify_simple("Recording saved", &path.display().to_string(), &[util::file_url(&path)]);
    }
    println!("{}", path.display());
    Ok(())
}

fn has(name: &str) -> bool {
    gst::ElementFactory::find(name).is_some()
}

fn pipeline_desc(node: u32, source: &Source, w: u32, h: u32, cfg: &Config, path: &Path) -> (String, String) {
    let fps = cfg.fps;
    let qf = cfg.quality.qf();
    let mut d = format!(
        "pipewiresrc path={node} do-timestamp=true keepalive-time={} always-copy=false client-name=snip-kde ",
        if cfg.cfr { (1000 / fps).max(20) } else { 1000 }
    );
    // VFR (default): KWin only sends frames on damage; drop anything above `fps`.
    // CFR: also fill gaps by duplicating, for editors that can't handle VFR.
    // VFR: frames above `fps` are dropped by a pad probe on `limit` before any GPU work.
    d += "! identity name=limit silent=true ";
    // CFR only: videorate duplicates frames to a constant rate
    let (rate_va, rate_sys) = if cfg.cfr {
        (format!("! videorate ! video/x-raw(memory:VAMemory),framerate={fps}/1 "), format!("! videorate ! video/x-raw,framerate={fps}/1 "))
    } else {
        (String::new(), String::new())
    };
    if let Source::Output { crop: Some((l, t, r, b)), .. } = source {
        // with VA downstream this becomes crop metadata, applied on the GPU
        d += &format!("! videocrop left={l} top={t} right={r} bottom={b} ");
    }
    let loc = path.display().to_string().replace('"', "\\\"");
    let tu = cfg.quality.target_usage();
    let gop = fps * 2;
    // (element, settings, caps + parser) for each hardware codec; all NV12 on the GPU
    let hw = |codec: Codec| -> Option<(&str, String, &str)> {
        let pick = |names: &[&'static str]| names.iter().copied().find(|e| has(e));
        Some(match codec {
            Codec::H264 => (
                pick(&["vah264lpenc", "vah264enc"])?,
                format!("rate-control=icq qpi={qf} target-usage={tu} key-int-max={gop} b-frames=0"),
                "video/x-h264,profile=high ! h264parse",
            ),
            Codec::Hevc | Codec::HevcScc => (
                pick(&["vah265lpenc", "vah265enc"])?,
                if codec == Codec::HevcScc {
                    // the iHD driver only accepts constant QP for SCC profiles
                    format!("rate-control=cqp qpi={qf} qpp={} target-usage={tu} key-int-max={gop} b-frames=0", qf + 2)
                } else {
                    format!("rate-control=icq qpi={qf} target-usage={tu} key-int-max={gop} b-frames=0")
                },
                if codec == Codec::HevcScc {
                    "video/x-h265,profile=screen-extended-main ! h265parse"
                } else {
                    "video/x-h265,profile=main ! h265parse"
                },
            ),
            Codec::Av1 => (
                pick(&["vaav1lpenc", "vaav1enc"])?,
                // AV1 quality index is 0..255; screen tools on
                format!(
                    "rate-control=icq qp={} target-usage={tu} key-int-max={gop} allow-intrabc=true palette-mode=true",
                    (qf * 5).saturating_sub(20)
                ),
                "av1parse",
            ),
        })
    };
    let chosen = if has("vapostproc") {
        hw(cfg.codec).map(|e| (cfg.codec, e)).or_else(|| hw(Codec::H264).map(|e| (Codec::H264, e)))
    } else {
        None
    };
    match chosen {
        Some((codec, (enc, opts, tail))) => {
            d += &format!(
                "! vapostproc scale-method=hq ! video/x-raw(memory:VAMemory),format=NV12,width={w},height={h} \
                 {rate_va}! {enc} {opts} ! {tail} ! mp4mux ! filesink location=\"{loc}\""
            );
            let note = if codec == cfg.codec { format!("{} hardware encode", codec.label()) } else { format!("{} unavailable, H.264 hardware encode", cfg.codec.label()) };
            (d, note)
        }
        None => {
            let enc = if has("x264enc") {
                format!("x264enc pass=quant quantizer={qf} speed-preset=veryfast key-int-max={gop}")
            } else {
                "openh264enc complexity=low".to_string()
            };
            d += &format!(
                "! videoconvert ! videoscale ! video/x-raw,format=I420,width={w},height={h} \
                 {rate_sys}! {enc} ! h264parse ! mp4mux ! filesink location=\"{loc}\""
            );
            (d, "H.264 SOFTWARE encode (no VA-API)".into())
        }
    }
}

// ---------- recording indicator: a red frame just outside the recorded area ----------

struct Border {
    parts: Vec<(ZwlrLayerSurfaceV1, wayland_client::protocol::wl_surface::WlSurface, wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport, Vec<Sub>)>,
    bufs: Vec<wayland_client::protocol::wl_buffer::WlBuffer>,
}

const BW: i32 = 2;

impl Border {
    fn show(app: &mut App, sel: RectF) -> Border {
        let mut parts = Vec::new();
        let clear = app.pixel(0.0, 0.0, 0.0, 0.0);
        let red = app.pixel(0.93, 0.08, 0.08, 1.0);
        let Some(ls) = app.layer_shell.clone() else { return Border { parts, bufs: vec![clear, red] } };
        let qh = app.qh.clone();
        let outer = RectF { x: sel.x - BW as f64, y: sel.y - BW as f64, w: sel.w + 2.0 * BW as f64, h: sel.h + 2.0 * BW as f64 };
        for o in &app.outputs {
            let Some(clip) = outer.intersect(&o.geom) else { continue };
            // surface covers the clipped frame bounding box on this output
            let (sx, sy) = ((clip.x - o.geom.x).round() as i32, (clip.y - o.geom.y).round() as i32);
            let (sw, sh) = (clip.w.round() as i32, clip.h.round() as i32);
            let surf = app.compositor.create_surface(&qh, SurfKind::Deco);
            let r = app.empty_region();
            surf.set_input_region(Some(&r));
            r.destroy();
            let vp = app.viewporter.get_viewport(&surf, &qh, ());
            let layer = ls.get_layer_surface(&surf, Some(&o.wl), Layer::Overlay, "snip-kde-rec".into(), &qh, usize::MAX);
            layer.set_anchor(Anchor::Top | Anchor::Left);
            layer.set_exclusive_zone(-1);
            layer.set_margin(sy, 0, 0, sx);
            layer.set_size(sw as u32, sh as u32);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            surf.commit();
            // frame rects in surface-local coordinates
            let ox = (outer.x - o.geom.x).round() as i32 - sx;
            let oy = (outer.y - o.geom.y).round() as i32 - sy;
            let (ow, oh) = (outer.w.round() as i32, outer.h.round() as i32);
            let rects = [[ox, oy, ow, BW], [ox, oy + oh - BW, ow, BW], [ox, oy + BW, BW, oh - 2 * BW], [ox + ow - BW, oy + BW, BW, oh - 2 * BW]];
            let mut subs = Vec::new();
            for rc in rects {
                let x0 = rc[0].max(0);
                let y0 = rc[1].max(0);
                let x1 = (rc[0] + rc[2]).min(sw);
                let y1 = (rc[1] + rc[3]).min(sh);
                let mut s = app.sub(&surf, SurfKind::Deco, false);
                s.set((x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0]), &red);
                subs.push(s);
            }
            parts.push((layer, surf, vp, subs));
            let _ = (sw, sh);
        }
        app.border_pending = parts.iter().map(|p| (p.0.clone(), p.1.clone(), p.2.clone())).collect();
        app.border_clear = Some(clear.clone());
        Border { parts, bufs: vec![clear, red] }
    }

    fn destroy(self) {
        for (layer, surf, vp, subs) in self.parts {
            for s in subs {
                s.destroy();
            }
            vp.destroy();
            layer.destroy();
            surf.destroy();
        }
        for b in self.bufs {
            b.destroy();
        }
    }
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, ()> for App {
    fn event(app: &mut Self, _: &ZkdeScreencastStreamUnstableV1, ev: zkde_screencast_stream_unstable_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match ev {
            zkde_screencast_stream_unstable_v1::Event::Created { node } => app.stream.node = Some(node),
            zkde_screencast_stream_unstable_v1::Event::Failed { error } => app.stream.failed = Some(error),
            zkde_screencast_stream_unstable_v1::Event::Closed => app.stream.closed = true,
            _ => {}
        }
    }
}

/// Layer-surface configure for the recording border (overlay views use real indices).
pub fn border_configure(app: &mut App, layer: &ZwlrLayerSurfaceV1, ev: zwlr_layer_surface_v1::Event) {
    if let zwlr_layer_surface_v1::Event::Configure { serial, width, height } = ev {
        layer.ack_configure(serial);
        if let Some(i) = app.border_pending.iter().position(|p| &p.0 == layer) {
            let (_, surf, vp) = &app.border_pending[i];
            if let Some(clear) = &app.border_clear {
                surf.attach(Some(clear), 0, 0);
                surf.damage_buffer(0, 0, 1, 1);
            }
            vp.set_destination(width.max(1) as i32, height.max(1) as i32);
            surf.commit();
        }
    }
}
