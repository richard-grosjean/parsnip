use std::{
    collections::HashMap,
    ffi::CString,
    fs::File,
    io::Write,
    os::fd::{FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use dbus::{
    arg::{PropMap, RefArg, Variant},
    blocking::Connection,
};

pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub fn memfd(name: &str, size: usize) -> Res<OwnedFd> {
    let cname = CString::new(name)?;
    let fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    if size > 0 {
        rustix::fs::ftruncate(&fd, size as u64)?;
    }
    Ok(fd)
}

/// "20261127_153004" in local time (Spectacle-compatible naming).
pub fn timestamp() -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(
            "{:04}{:02}{:02}_{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

/// `dir/prefix_TIMESTAMP.ext`, adding -2, -3.. if taken.
pub fn unique_path(dir: &Path, prefix: &str, ext: &str) -> PathBuf {
    let base = format!("{prefix}_{}", timestamp());
    let mut p = dir.join(format!("{base}.{ext}"));
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{base}-{n}.{ext}"));
        n += 1;
    }
    p
}

/// Hand PNG bytes to wl-copy, which forks and serves the clipboard after we exit.
pub fn copy_png(bytes: &[u8]) -> Res<()> {
    let mut child = Command::new("wl-copy")
        .args(["--type", "image/png"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|e| format!("wl-copy not available ({e}); install wl-clipboard"))?;
    child.stdin.take().unwrap().write_all(bytes)?;
    child.wait()?;
    Ok(())
}

pub fn write_file(path: &Path, bytes: &[u8]) -> Res<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut f = File::create(path)?;
    f.write_all(bytes)?;
    Ok(())
}

pub fn file_url(p: &Path) -> String {
    let mut s = String::from("file://");
    for b in p.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

pub const NOTIFY_DEST: &str = "org.freedesktop.Notifications";
pub const NOTIFY_PATH: &str = "/org/freedesktop/Notifications";

/// Desktop notification. `urls` makes Plasma show a thumbnail with open/drag support.
pub fn notify(
    conn: &Connection,
    replaces: u32,
    summary: &str,
    body: &str,
    urls: &[String],
    actions: &[&str],
    timeout_ms: i32,
) -> Res<u32> {
    let proxy = conn.with_proxy(NOTIFY_DEST, NOTIFY_PATH, Duration::from_secs(2));
    let mut hints: PropMap = HashMap::new();
    hints.insert("desktop-entry".into(), Variant(Box::new("snip-kde".to_string()) as Box<dyn RefArg>));
    if !urls.is_empty() {
        hints.insert("x-kde-urls".into(), Variant(Box::new(urls.to_vec()) as Box<dyn RefArg>));
    }
    let actions: Vec<String> = actions.iter().map(|s| s.to_string()).collect();
    let (id,): (u32,) = proxy.method_call(
        NOTIFY_DEST,
        "Notify",
        ("snip-kde", replaces, "snip-kde", summary, body, actions, hints, timeout_ms),
    )?;
    Ok(id)
}

pub fn notify_simple(summary: &str, body: &str, urls: &[String]) {
    if let Ok(conn) = Connection::new_session() {
        let _ = notify(&conn, 0, summary, body, urls, &[], 6000);
    }
}

pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|| "/tmp".into())
}

static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Call once at startup; `mark` then prints elapsed ms when MONOCLE_TIMING is set.
pub fn t0() {
    T0.get_or_init(std::time::Instant::now);
}

pub fn mark(what: &str) {
    if std::env::var_os("MONOCLE_TIMING").is_some() {
        let t = T0.get_or_init(std::time::Instant::now).elapsed();
        eprintln!("[{:7.2} ms] {what}", t.as_secs_f64() * 1000.0);
    }
}
