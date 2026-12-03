# Parsnip

Pixel-exact screenshots and hardware-encoded screen recording for KDE Plasma (Wayland).

Built because Spectacle's region capture resamples the whole desktop to one scale,
so on setups mixing 1x / 1.45x / 1.5x screens every region screenshot comes out soft.
parsnip captures each screen at its native resolution and shows the frozen frame 1:1.

## How it stays lean

- **No GUI toolkit.** Raw Wayland (`wayland-client`), one layer-shell surface per screen.
- **Zero-copy freeze frame.** KWin's `ScreenShot2` writes native pixels into a pipe that is
  read straight into a memfd, which becomes the `wl_shm` buffer the overlay shows. Buffers
  are padded to the fractional-scale rounding (e.g. 3841x2161 on a 3840x2160 @ 1.45 screen)
  so KWin maps them 1:1 instead of stretching by a pixel.
- **The compositor draws the UI.** Dimming and the selection border are single-pixel buffers
  stretched by `wp_viewport` subsurfaces. Dragging a selection just moves rectangles.
  Only the size label and toolbar are rasterised (a few KB, at the screen's exact scale).
- **Recording never touches pixels on the CPU.** KWin screencast -> PipeWire DMA-BUF ->
  `vapostproc` (GPU crop/scale/NV12) -> `vah264enc` -> MP4. Single-screen regions are
  cropped on the GPU from the native output stream (exact pixels); regions spanning
  screens use KWin's region stream at the highest involved scale.
- **Damage-driven by default.** A static screen produces almost no frames. Frames above the
  fps setting are dropped by a pad probe *before* any GPU work. Set `cfr = true` for
  constant frame rate. The recorder's main loop sleeps in `poll()` (zero idle wakeups).
- **No compositor fade.** The layer surfaces use KWin's `utility` namespace, which keeps
  the Fading Popups effect from cross-fading the frozen frame over the live desktop
  (that read as a shift); the dimming fades in on its own instead (140 ms).
- **Low latency.** Overlay surfaces are configured while KWin is still capturing; each
  screen's frozen frame is attached the moment it lands (~50 ms hotkey-to-overlay on
  4 screens, bounded by KWin's per-screen readback).

## Codecs (all hardware, VA-API = Quick Sync on Intel, MP4)

| `codec`    | encoder     | notes |
|------------|-------------|-------|
| `h264`     | `vah264enc` | default; plays everywhere |
| `hevc`     | `vah265enc` | smaller files; most players |
| `hevc-scc` | `vah265enc` | Screen Content Coding (palette, intra block copy) for UI/text. Constant QP (driver limit). FFmpeg cannot decode SCC yet, so mpv/VLC/browsers fail; GStreamer players (Showtime, Clapper) decode it in hardware |
| `av1`      | `vaav1enc`  | AV1 with screen tools (palette mode, intra block copy); smallest, plays in browsers |

If the chosen encoder is missing, parsnip falls back to hardware H.264, then software.

## Install

```sh
./install.sh
```

KWin only grants `org.kde.KWin.ScreenShot2` and `zkde_screencast_unstable_v1` to binaries
listed in an installed `.desktop` file, so the installer writes
`~/.local/share/applications/parsnip.desktop` pointing at `~/.local/bin/parsnip`.
Runtime needs: GStreamer with `gst-plugin-va`, `gst-plugin-pipewire`, `gst-plugins-good`,
`gst-plugins-bad-libs`, and `wl-clipboard` for copying.

## Use

```
parsnip                 region: drag, click = whole screen, Enter = accept
parsnip screen|window|pick|full|output NAME
parsnip record          region/screen recording (run again to stop)
parsnip record-screen   record the active screen (run again to stop)
parsnip stop
```

Overlay keys: `Enter` save+copy · `Ctrl+C` copy · `Ctrl+S` save · `Ctrl+E` annotate
(freehand drawing on the frozen frame; `Ctrl+Z` undo, right click leaves drawing mode) · `R` record · arrows move by one device pixel, `Shift`+arrows
resize · right click clears / cancels · `Esc` cancels. Double-click inside the
selection accepts.

Default shortcuts: **Print** and **Meta+Shift+S** open the region overlay.

**•••** opens a settings row for recording: fps (60 default, 120, 30), codec,
quality (low/medium/high/max, VA ICQ
quality factor 30/25/21/16) resolution (100/75/50/33 % of native), cursor and constant fps. They persist in
`~/.config/parsnip/config`, which also holds `save_dir`, `video_dir`, `save`, `copy`,
`notify`, `record_cursor`, `shot_cursor`, `cfr`, `codec`. CLI: `--codec`, `--fps`,
`--quality`, `--scale`.

While recording, a red frame marks the area (outside it, so it is not recorded) and a
notification offers **Stop**.

## License

MIT, see [LICENSE](LICENSE).
