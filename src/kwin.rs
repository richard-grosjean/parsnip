//! Native-resolution captures through KWin's privileged org.kde.KWin.ScreenShot2.
//! Pixels arrive over a pipe and are read straight into a memfd, which is later
//! handed to the compositor as a wl_shm buffer without any extra copy.

use std::{
    fs::File,
    io::Read,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    time::Duration,
};

use dbus::{
    arg::{prop_cast, PropMap, RefArg, Variant},
    blocking::Connection,
};
use memmap2::MmapMut;

use crate::util::{memfd, Res};

/// A BGRA8 (wl_shm XRGB8888 layout) image living in a memfd.
pub struct Shot {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub fd: OwnedFd,
    pub map: MmapMut,
}

impl Shot {
    /// Rows available in the backing buffer (>= height after padding).
    pub fn rows(&self) -> u32 {
        (self.map.len() / self.stride as usize) as u32
    }

    pub fn row(&self, y: u32) -> &[u8] {
        let s = (y * self.stride) as usize;
        &self.map[s..s + self.width as usize * 4]
    }
}

#[derive(Clone, Copy)]
pub enum Target<'a> {
    Screen(&'a str),
    ActiveScreen,
    ActiveWindow,
    Workspace,
    /// 0 = pick a window, 1 = pick a screen (KWin's own picker)
    Interactive(u32),
}

fn opt(map: &mut PropMap, k: &str, v: bool) {
    map.insert(k.into(), Variant(Box::new(v) as Box<dyn RefArg>));
}

/// Where pixel rows should land in the memfd. Lets the reader write the frame
/// directly in the padded 1:1 layout the overlay needs, with no second copy.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    /// bytes per row KWin is expected to send (native width * 4)
    pub row: u32,
    /// bytes per row in our buffer (>= row)
    pub stride: u32,
    /// rows in our buffer (>= native height)
    pub rows: u32,
}

pub fn capture(target: Target, cursor: bool, layout: Option<Layout>) -> Res<Shot> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // a 1 MiB pipe cuts the number of writer/reader wakeups ~16x
    unsafe { libc::fcntl(fds[0], libc::F_SETPIPE_SZ, 1 << 20) };
    let rd = unsafe { File::from_raw_fd(fds[0]) };
    let wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };

    // KWin may write before or after replying; read concurrently so it never blocks.
    let reader = std::thread::spawn(move || match layout {
        Some(l) => read_rows(rd, l),
        None => read_to_memfd(rd, 0).map(|(fd, map, len)| (fd, map, len, None)),
    });

    let target_again = target;
    let conn = Connection::new_session()?;
    let proxy = conn.with_proxy("org.kde.KWin", "/org/kde/KWin/ScreenShot2", Duration::from_secs(60));
    let mut o: PropMap = PropMap::new();
    opt(&mut o, "native-resolution", true);
    opt(&mut o, "include-cursor", cursor);
    opt(&mut o, "include-decoration", true);
    opt(&mut o, "include-shadow", false);
    const IF: &str = "org.kde.KWin.ScreenShot2";
    let reply: Result<(PropMap,), dbus::Error> = match target {
        Target::Screen(name) => proxy.method_call(IF, "CaptureScreen", (name, o, wr)),
        Target::ActiveScreen => proxy.method_call(IF, "CaptureActiveScreen", (o, wr)),
        Target::ActiveWindow => proxy.method_call(IF, "CaptureActiveWindow", (o, wr)),
        Target::Workspace => proxy.method_call(IF, "CaptureWorkspace", (o, wr)),
        Target::Interactive(kind) => proxy.method_call(IF, "CaptureInteractive", (kind, o, wr)),
    };
    let meta = match reply {
        Ok((m,)) => m,
        Err(e) => {
            let _ = reader.join();
            if e.name() == Some("org.freedesktop.DBus.Error.AccessDenied") || e.message().unwrap_or("").contains("not authorized") {
                return Err(format!(
                    "KWin refused the screenshot: {}. Run install.sh so KWin trusts the snip-kde binary.",
                    e.message().unwrap_or("")
                )
                .into());
            }
            return Err(format!("{}: {}", e.name().unwrap_or("dbus error"), e.message().unwrap_or("")).into());
        }
    };
    crate::util::mark("  kwin replied");
    let (fd, map, len, laid) = reader.join().map_err(|_| "reader thread panicked")??;
    crate::util::mark("  pixels read");

    let g = |k: &str| prop_cast::<u32>(&meta, k).copied().ok_or_else(|| format!("missing '{k}' in KWin reply"));
    let (width, height, mut stride, format) = (g("width")?, g("height")?, g("stride")?, g("format")?);
    let (fd, mut map, len) = match laid {
        // rows already sit at their padded positions
        Some(l) if l.row == stride && l.rows >= height && matches!(format, 4..=6 | 16..=18) => {
            stride = l.stride;
            (fd, map, len / l.row as usize * l.stride as usize)
        }
        // KWin sent something unexpected (e.g. 16-bit HDR): retry with a plain linear read
        Some(_) => return capture(target_again, cursor, None),
        None => (fd, map, len),
    };
    if len < (stride * height) as usize {
        return Err(format!("short image: {len} < {}", stride * height).into());
    }
    // QImage::Format values
    match format {
        4..=6 => Ok(Shot { width, height, stride, fd, map }), // RGB32 / ARGB32(_Premultiplied) = BGRA in memory
        16..=18 => {
            // RGBX8888 / RGBA8888: swap R and B in place
            for y in 0..height as usize {
                let row = &mut map[y * stride as usize..][..width as usize * 4];
                for px in row.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
            }
            Ok(Shot { width, height, stride, fd, map })
        }
        25..=27 => {
            // RGBX64 / RGBA64: 16 bit per channel, convert to BGRA8 in a new memfd
            let nstride = width * 4;
            let nfd = memfd("snip-kde-shot", (nstride * height) as usize)?;
            let mut nmap = unsafe { MmapMut::map_mut(nfd.as_raw_fd())? };
            for y in 0..height as usize {
                let src = &map[y * stride as usize..][..width as usize * 8];
                let dst = &mut nmap[y * nstride as usize..][..width as usize * 4];
                for (s, d) in src.chunks_exact(8).zip(dst.chunks_exact_mut(4)) {
                    let c = |i: usize| s[i * 2 + 1]; // high byte of little-endian u16
                    d.copy_from_slice(&[c(2), c(1), c(0), 255]);
                }
            }
            Ok(Shot { width, height, stride: nstride, fd: nfd, map: nmap })
        }
        f => Err(format!("unsupported pixel format {f} from KWin").into()),
    }
}

/// Read the pixel stream with readv straight into padded rows of a pre-faulted memfd.
fn read_rows(rd: File, l: Layout) -> Res<(OwnedFd, MmapMut, usize, Option<Layout>)> {
    let size = (l.stride * l.rows) as usize;
    let fd = memfd("snip-kde-shot", size)?;
    // pre-fault while KWin is still rendering, so page faults don't slow the copy
    let mut map = unsafe { memmap2::MmapOptions::new().populate().map_mut(fd.as_raw_fd())? };
    let (row, stride) = (l.row as usize, l.stride as usize);
    let total = row * l.rows as usize;
    let mut pos = 0usize; // bytes of the source stream consumed
    let base = map.as_mut_ptr();
    let mut iov: Vec<libc::iovec> = Vec::with_capacity(64);
    while pos < total {
        iov.clear();
        let mut p = pos;
        while p < total && iov.len() < 64 {
            let (r, off) = (p / row, p % row);
            let n = row - off;
            iov.push(libc::iovec { iov_base: unsafe { base.add(r * stride + off) } as *mut _, iov_len: n });
            p += n;
        }
        let n = unsafe { libc::readv(rd.as_raw_fd(), iov.as_ptr(), iov.len() as i32) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        if n == 0 {
            break;
        }
        pos += n as usize;
    }
    // drain anything beyond the expected size (unexpected format) to let KWin finish
    let mut sink = [0u8; 4096];
    let mut rd = rd;
    while let Ok(n) = rd.read(&mut sink) {
        if n == 0 {
            break;
        }
        pos += n; // reported so the caller notices the mismatch
    }
    Ok((fd, map, pos.min(total), Some(l)))
}

fn read_to_memfd(mut rd: File, hint: usize) -> Res<(OwnedFd, MmapMut, usize)> {
    // size unknown: reserve a large sparse memfd (costs nothing until written) so it
    // never has to grow and remap mid-read
    let mut cap = hint.max(256 << 20);
    let fd = memfd("snip-kde-shot", cap)?;
    let mut map = unsafe { MmapMut::map_mut(fd.as_raw_fd())? };
    let mut len = 0;
    loop {
        if len == cap {
            cap *= 2;
            drop(map);
            rustix::fs::ftruncate(&fd, cap as u64)?;
            map = unsafe { MmapMut::map_mut(fd.as_raw_fd())? };
        }
        match rd.read(&mut map[len..cap]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok((fd, map, len))
}
