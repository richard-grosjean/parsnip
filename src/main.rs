mod config;
mod draw;
mod image;
mod kwin;
mod overlay;
mod record;
mod util;
mod wl;

use std::time::Duration;

use config::Config;
use draw::{composite_over, paint_strokes, Canvas, Stroke};
use image::{compose_img, crop_img, png_crop, png_full, to_device, Img, RectF, Src};
use kwin::{capture, Shot, Target};
use overlay::{Mode, Outcome};
use util::Res;

const HELP: &str = "Parsnip - sharp screenshots and lean screen recording for KDE Plasma

usage: parsnip [command] [options]

commands:
  region          select an area, then copy / save / record it (default)
  screen          capture the screen KWin considers active
  window          capture the active window
  pick            pick a window with KWin's picker, then capture it
  full            capture all screens
  output NAME     capture one screen by connector name (e.g. eDP-1)
  record          select an area or screen to record (stops a running recording)
  record-screen   record the active screen (stops a running recording)
  stop            stop a running recording

options:
  -d, --delay SECS   wait before capturing
  --no-copy          don't copy to the clipboard
  --no-save          don't save to disk
  --cursor           include the mouse cursor in screenshots
  --fps N            recording frame rate
  --codec C          h264 | hevc | hevc-scc | av1
  --quality Q        low | medium | high | max
  --scale PCT        recording resolution in percent of native

settings live in ~/.config/parsnip/config (written on first toolbar change)";

fn main() {
    if let Err(e) = real_main() {
        eprintln!("parsnip: {e}");
        util::notify_simple("parsnip failed", &e.to_string(), &[]);
        std::process::exit(1);
    }
}

fn real_main() -> Res<()> {
    util::t0();
    let mut cfg = Config::load();
    let mut pos: Vec<String> = Vec::new();
    let mut delay = 0.0f64;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "-d" | "--delay" => delay = val("--delay")?.parse()?,
            "--no-copy" => cfg.copy = false,
            "--no-save" => cfg.save = false,
            "--cursor" => cfg.shot_cursor = true,
            "--fps" => cfg.fps = val("--fps")?.parse()?,
            "--quality" => {
                let q = val("--quality")?;
                cfg.quality = config::Quality::ALL.into_iter().find(|x| x.name() == q).ok_or("bad --quality")?;
            }
            "--codec" => {
                let c = val("--codec")?;
                cfg.codec = config::Codec::parse(&c).ok_or("bad --codec (h264 | hevc | hevc-scc | av1)")?;
            }
            "--scale" => cfg.video_scale = val("--scale")?.parse::<u32>()?.clamp(10, 100),
            c if !c.starts_with('-') => pos.push(c.to_string()),
            o => return Err(format!("unknown option {o}\n\n{HELP}").into()),
        }
    }
    if delay > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(delay));
    }
    let cmd = pos.first().map_or("region", String::as_str);
    match cmd {
        "region" => region(cfg),
        "screen" => single(&cfg, Target::ActiveScreen),
        "window" => single(&cfg, Target::ActiveWindow),
        "pick" => single(&cfg, Target::Interactive(0)),
        "full" => single(&cfg, Target::Workspace),
        "output" => {
            let name = pos.get(1).ok_or("output needs a screen name (e.g. eDP-1)")?;
            single(&cfg, Target::Screen(name))
        }
        "record" => {
            if record::stop_running() {
                return Ok(());
            }
            let (mut app, mut queue) = wl::connect()?;
            let (out, cfg, _) = overlay::run(&mut app, &mut queue, Mode::Record, cfg, None)?;
            match out {
                Outcome::Record(sel) | Outcome::Accept(sel) | Outcome::Copy(sel) | Outcome::Save(sel) => {
                    settle();
                    record::run(&mut app, &mut queue, sel, &cfg)
                }
                Outcome::Cancel => Ok(()),
            }
        }
        "record-screen" => {
            if record::stop_running() {
                return Ok(());
            }
            let (mut app, mut queue) = wl::connect()?;
            let name = active_output_name().unwrap_or_default();
            let o = app.outputs.iter().find(|o| o.name == name).unwrap_or(&app.outputs[0]);
            let sel = o.geom;
            record::run(&mut app, &mut queue, sel, &cfg)
        }
        "stop" => {
            if !record::stop_running() {
                eprintln!("parsnip: no recording running");
            }
            Ok(())
        }
        c => Err(format!("unknown command '{c}'\n\n{HELP}").into()),
    }
}

/// Let KWin finish removing the overlay before the first recorded frame.
fn settle() {
    std::thread::sleep(Duration::from_millis(120));
}

fn active_output_name() -> Option<String> {
    let c = dbus::blocking::Connection::new_session().ok()?;
    let p = c.with_proxy("org.kde.KWin", "/KWin", Duration::from_secs(1));
    let (n,): (String,) = p.method_call("org.kde.KWin", "activeOutputName", ()).ok()?;
    Some(n)
}

fn region(cfg: Config) -> Res<()> {
    let (mut app, mut queue) = wl::connect()?;
    util::mark("wayland connected");
    // capture every screen natively, in parallel, straight into 1:1 padded buffers
    let (tx, rx) = std::sync::mpsc::channel();
    for (i, o) in app.outputs.iter().enumerate() {
        let (tx, name, cursor) = (tx.clone(), o.name.clone(), cfg.shot_cursor);
        let (bw, bh) = o.buffer_size();
        let layout = kwin::Layout { row: o.mode.0 as u32 * 4, stride: bw.max(o.mode.0 as u32) * 4, rows: bh.max(o.mode.1 as u32) };
        std::thread::spawn(move || {
            let _ = tx.send((i, capture(Target::Screen(&name), cursor, Some(layout))));
        });
    }
    drop(tx);
    let mut slots: Vec<Option<Shot>> = Vec::new();
    let (out, cfg, ink) = overlay::run(&mut app, &mut queue, Mode::Shot, cfg, Some((rx, &mut slots)))?;
    let shots: Vec<Shot> = slots.into_iter().map(|s| s.ok_or_else(|| "missing capture".into())).collect::<Res<_>>()?;
    let (sel, save, copy) = match out {
        Outcome::Cancel => return Ok(()),
        Outcome::Record(sel) => {
            drop(shots); // free the frozen frames before recording
            settle();
            return record::run(&mut app, &mut queue, sel, &cfg);
        }
        Outcome::Accept(sel) => (sel, cfg.save, cfg.copy || !cfg.save),
        Outcome::Copy(sel) => (sel, false, true),
        Outcome::Save(sel) => (sel, true, false),
    };
    util::mark("overlay closed");
    let png = crop(&app, &shots, sel, &ink)?;
    util::mark("cropped + png encoded");
    drop(shots);
    drop(app);
    deliver(&cfg, &png, save, copy)
}

fn crop(app: &wl::App, shots: &[Shot], sel: RectF, ink: &[Stroke]) -> Res<Vec<u8>> {
    let hits: Vec<usize> = (0..app.outputs.len()).filter(|&i| app.outputs[i].geom.intersect(&sel).is_some()).collect();
    match hits.as_slice() {
        [] => Err("empty selection".into()),
        [i] => {
            let o = &app.outputs[*i];
            let sh = &shots[*i];
            let s = o.scale();
            let local = RectF { x: sel.x - o.geom.x, y: sel.y - o.geom.y, ..sel };
            let r = to_device(local, s, sh.width, sh.height);
            if ink.is_empty() {
                return png_crop(sh, r); // no copy needed
            }
            let mut img = crop_img(sh, r);
            burn_ink(&mut img, ink, (o.geom.x + r.x as f64 / s, o.geom.y + r.y as f64 / s), s);
            img.png()
        }
        many => {
            let srcs: Vec<Src> = many
                .iter()
                .map(|&i| Src { geom: app.outputs[i].geom, scale: app.outputs[i].scale(), shot: &shots[i] })
                .collect();
            let scale = srcs.iter().map(|s| s.scale).fold(1.0, f64::max);
            let mut img = compose_img(sel, &srcs, scale);
            burn_ink(&mut img, ink, (sel.x, sel.y), scale);
            img.png()
        }
    }
}

/// Draw annotation strokes onto the result; image pixel = (global - origin) * k.
fn burn_ink(img: &mut Img, ink: &[Stroke], origin: (f64, f64), k: f64) {
    if ink.is_empty() {
        return;
    }
    let mut layer = vec![0u8; img.px.len()];
    paint_strokes(&mut Canvas { buf: &mut layer, w: img.w as i32, h: img.h as i32 }, ink, origin, k);
    composite_over(&mut img.px, &layer);
}

fn single(cfg: &Config, target: Target) -> Res<()> {
    let shot = match capture(target, cfg.shot_cursor, None) {
        Ok(s) => s,
        Err(e) if e.to_string().contains("Cancelled") => return Ok(()),
        Err(e) => return Err(e),
    };
    util::mark("captured");
    let png = png_full(&shot)?;
    util::mark("png encoded");
    drop(shot);
    deliver(cfg, &png, cfg.save, cfg.copy || !cfg.save)
}

fn deliver(cfg: &Config, png: &[u8], save: bool, copy: bool) -> Res<()> {
    let mut saved = None;
    if save {
        let p = util::unique_path(&cfg.save_dir, "Screenshot", "png");
        util::write_file(&p, png)?;
        util::mark("saved");
        println!("{}", p.display());
        saved = Some(p);
    }
    if copy {
        util::copy_png(png)?;
        util::mark("handed to clipboard");
    }
    if cfg.notify {
        match &saved {
            Some(p) => util::notify_simple(
                if copy { "Screenshot saved and copied" } else { "Screenshot saved" },
                &p.display().to_string(),
                &[util::file_url(p)],
            ),
            None => util::notify_simple("Screenshot copied", "", &[]),
        }
    }
    Ok(())
}
