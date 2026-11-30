//! Tiny `key = value` config at ~/.config/parsnip/config. No serde, no toml.

use std::{fs, path::PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Quality {
    Low,
    Medium,
    High,
    Max,
}

impl Quality {
    pub const ALL: [Quality; 4] = [Quality::Low, Quality::Medium, Quality::High, Quality::Max];
    pub fn name(self) -> &'static str {
        match self {
            Quality::Low => "low",
            Quality::Medium => "medium",
            Quality::High => "high",
            Quality::Max => "max",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Quality::Low => "Low",
            Quality::Medium => "Medium",
            Quality::High => "High",
            Quality::Max => "Max",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|q| q.name() == s)
    }
    /// VA target-usage: 1 = best quality/slowest .. 7 = fastest/lowest power.
    pub fn target_usage(self) -> u32 {
        match self {
            Quality::Low | Quality::Medium => 7,
            Quality::High => 4,
            Quality::Max => 2,
        }
    }

    /// Quality factor for VA ICQ / x264 CRF style encoders (lower = better).
    pub fn qf(self) -> u32 {
        match self {
            Quality::Low => 30,
            Quality::Medium => 25,
            Quality::High => 21,
            Quality::Max => 16,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    H264,
    Hevc,
    /// HEVC Screen Content Coding: palette + intra block copy, built for UI/text
    HevcScc,
    /// AV1 with its screen tools (palette mode + intra block copy)
    Av1,
}

impl Codec {
    pub const ALL: [Codec; 4] = [Codec::H264, Codec::Hevc, Codec::HevcScc, Codec::Av1];
    pub fn name(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
            Codec::HevcScc => "hevc-scc",
            Codec::Av1 => "av1",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
            Codec::HevcScc => "HEVC SCC",
            Codec::Av1 => "AV1",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.name() == s)
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub save_dir: PathBuf,
    pub video_dir: PathBuf,
    pub save: bool,
    pub copy: bool,
    pub notify: bool,
    pub fps: u32,
    pub codec: Codec,
    pub quality: Quality,
    /// Output resolution as a percentage of native (100 = native pixels).
    pub video_scale: u32,
    pub record_cursor: bool,
    pub shot_cursor: bool,
    /// constant frame rate (duplicates frames on a static screen; some editors want it)
    pub cfr: bool,
}

pub const FPS_STEPS: [u32; 3] = [60, 120, 30];
pub const SCALE_STEPS: [u32; 4] = [100, 75, 50, 33];

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/tmp".into())
}

fn expand(v: &str) -> PathBuf {
    match v.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(v),
    }
}

/// XDG user dir (PICTURES/VIDEOS) from ~/.config/user-dirs.dirs, falling back to ~/<fallback>.
fn xdg_user_dir(key: &str, fallback: &str) -> PathBuf {
    let path = config_home().join("user-dirs.dirs");
    if let Ok(s) = fs::read_to_string(path) {
        let want = format!("XDG_{key}_DIR=");
        for line in s.lines() {
            if let Some(v) = line.trim().strip_prefix(&want) {
                let v = v.trim_matches('"').replace("$HOME", &home().to_string_lossy());
                return PathBuf::from(v);
            }
        }
    }
    home().join(fallback)
}

fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
}

pub fn config_path() -> PathBuf {
    config_home().join("parsnip/config")
}

impl Default for Config {
    fn default() -> Self {
        Config {
            save_dir: xdg_user_dir("PICTURES", "Pictures").join("Screenshots"),
            video_dir: xdg_user_dir("VIDEOS", "Videos").join("Screencasts"),
            save: true,
            copy: true,
            notify: true,
            fps: 60,
            codec: Codec::H264,
            quality: Quality::High,
            video_scale: 100,
            record_cursor: true,
            shot_cursor: false,
            cfr: false,
        }
    }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

impl Config {
    pub fn load() -> Config {
        let mut c = Config::default();
        // fall back to the pre-rename locations (snip-kde, monocle)
        let Ok(text) = fs::read_to_string(config_path())
            .or_else(|_| fs::read_to_string(config_home().join("snip-kde/config")))
            .or_else(|_| fs::read_to_string(config_home().join("monocle/config")))
        else {
            return c;
        };
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            match k {
                "save_dir" => c.save_dir = expand(v),
                "video_dir" => c.video_dir = expand(v),
                "save" => c.save = parse_bool(v).unwrap_or(c.save),
                "copy" => c.copy = parse_bool(v).unwrap_or(c.copy),
                "notify" => c.notify = parse_bool(v).unwrap_or(c.notify),
                "fps" => c.fps = v.parse().ok().filter(|f| (1..=240).contains(f)).unwrap_or(c.fps),
                "quality" => c.quality = Quality::parse(v).unwrap_or(c.quality),
                "codec" => c.codec = Codec::parse(v).unwrap_or(c.codec),
                "video_scale" => {
                    c.video_scale = v.parse().ok().filter(|s| (10..=100).contains(s)).unwrap_or(c.video_scale)
                }
                "record_cursor" => c.record_cursor = parse_bool(v).unwrap_or(c.record_cursor),
                "shot_cursor" => c.shot_cursor = parse_bool(v).unwrap_or(c.shot_cursor),
                "cfr" => c.cfr = parse_bool(v).unwrap_or(c.cfr),
                _ => eprintln!("parsnip: unknown config key '{k}'"),
            }
        }
        c
    }

    pub fn save(&self) {
        let p = config_path();
        if let Some(d) = p.parent() {
            let _ = fs::create_dir_all(d);
        }
        let text = format!(
            "# parsnip config\n\
             save_dir = {}\n\
             video_dir = {}\n\
             save = {}\n\
             copy = {}\n\
             notify = {}\n\
             fps = {}\n\
             # h264 | hevc | hevc-scc | av1 (all hardware-encoded, MP4)\n\
             codec = {}\n\
             # low | medium | high | max\n\
             quality = {}\n\
             # percent of native resolution\n\
             video_scale = {}\n\
             record_cursor = {}\n\
             shot_cursor = {}\n\
             # constant frame rate: duplicate frames while the screen is static\n\
             cfr = {}\n",
            self.save_dir.display(),
            self.video_dir.display(),
            self.save,
            self.copy,
            self.notify,
            self.fps,
            self.codec.name(),
            self.quality.name(),
            self.video_scale,
            self.record_cursor,
            self.shot_cursor,
            self.cfr,
        );
        if let Err(e) = fs::write(&p, text) {
            eprintln!("parsnip: cannot write {}: {e}", p.display());
        }
    }

    pub fn cycle_fps(&mut self) {
        let i = FPS_STEPS.iter().position(|&f| f == self.fps).map_or(0, |i| (i + 1) % FPS_STEPS.len());
        self.fps = FPS_STEPS[i];
    }
    pub fn cycle_codec(&mut self) {
        let i = Codec::ALL.iter().position(|&c| c == self.codec).unwrap_or(0);
        self.codec = Codec::ALL[(i + 1) % Codec::ALL.len()];
    }
    pub fn cycle_quality(&mut self) {
        let i = Quality::ALL.iter().position(|&q| q == self.quality).unwrap_or(0);
        self.quality = Quality::ALL[(i + 1) % Quality::ALL.len()];
    }
    pub fn cycle_scale(&mut self) {
        let i = SCALE_STEPS.iter().position(|&s| s == self.video_scale).map_or(0, |i| (i + 1) % SCALE_STEPS.len());
        self.video_scale = SCALE_STEPS[i];
    }
}
