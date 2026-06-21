//! Live viewer for the SwipSwapMeStream Wii U plugin.
//!
//! Connects to the console (TCP 7766), receives a stream of length-prefixed
//! JPEG frames, decodes them and shows a live window.
//!
//! Protocol v3 handshake (console -> PC, once per connection, before any frame):
//!   [4 bytes]    magic "SSMS"
//!   [1 byte ]    protocol version (must equal PROTOCOL_VERSION)
//!   [2 bytes BE] native width   (TV resolution; encoded frames upscale to this)
//!   [2 bytes BE] native height
//!
//! Multi-strip wire protocol (console -> PC), repeated per frame:
//!   [4 bytes BE] outerLen (number of bytes that follow)
//!   [2 bytes BE] full frame width W
//!   [2 bytes BE] full frame height H
//!   [1 byte    ] strip count N
//!   then N times:
//!     [2 bytes BE] strip Y offset (row in the full frame)
//!     [2 bytes BE] strip height
//!     [1 byte    ] strip type (STRIP_TYPE_UNCHANGED | STRIP_TYPE_JPEG)
//!     if STRIP_TYPE_JPEG:
//!       [4 bytes BE] jpeg length
//!       [jpeg bytes] a complete baseline JPEG (W x stripHeight)
//!
//! The console splits each frame into N horizontal strips and JPEG-encodes them
//! in parallel across its CPU cores; we decode each strip and blit it into the
//! full frame buffer at its row offset. A strip that is byte-identical to the
//! previous frame arrives as STRIP_TYPE_UNCHANGED with no payload, so we keep a
//! PERSISTENT frame buffer across frames and only overwrite the strips that
//! actually changed (this is what makes a static screen near-free on the wire).
//!
//! The encoded resolution changes with the console's adaptive band, but we always
//! resample each frame up to the native resolution from the handshake, so the
//! window is sized to native once and stays fixed across band changes.
//!
//! Usage:
//!   wiiu-tv-viewer <console-ip[:port]>
//!
//! Design notes (these prevent the OOM/freeze seen earlier):
//!   - Exactly ONE frame is held between the reader and UI threads (latest
//!     wins, older frames are dropped). Memory is bounded regardless of UI
//!     stalls, so the socket reader can never run memory away.
//!   - The window is sized to the native resolution and not recreated mid-stream
//!     (only if a reconnect reports a different native size); we always feed
//!     minifb a buffer matching the window so its (Wayland-buggy) scaler is unused.
//!   - The reader auto-reconnects, so launching a game on the console (which
//!     drops and reopens its server) recovers on its own.

use std::io::{Cursor, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use minifb::{Key, KeyRepeat, Scale, ScaleMode, Window, WindowOptions};

const DEFAULT_PORT: u16 = 7766;

// Protocol handshake (must match capture.h). The console sends these once per
// connection before any frame; we refuse a stream that doesn't match rather
// than misparse it (e.g. an old console, whose first 4 bytes are a frame length,
// never spell "SSMS"). v3 adds native width/height after the version byte.
const STREAM_MAGIC: &[u8; 4] = b"SSMS";
const PROTOCOL_VERSION: u8 = 3;

// Per-strip type byte (must match capture.h STRIP_TYPE_*).
const STRIP_TYPE_UNCHANGED: u8 = 0x00;
const STRIP_TYPE_JPEG: u8 = 0x01;

// Control bytes sent back up the TCP link (must match capture.h CTRL_*).
const CTRL_MODE_PERFORMANCE: u8 = 0x01;
const CTRL_MODE_BALANCED: u8 = 0x02;
const CTRL_MODE_QUALITY: u8 = 0x03;
const CTRL_AUTO_ON: u8 = 0x10;
const CTRL_AUTO_OFF: u8 = 0x11;
const CTRL_QUALITY_UP: u8 = 0x20;
const CTRL_QUALITY_DOWN: u8 = 0x21;
// A JPEG frame is well under 1 MB; anything larger means a desync/garbage
// length, so we bail and reconnect rather than allocate it.
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

struct Frame {
    width: usize,
    height: usize,
    buffer: Vec<u32>, // packed 0RGB, ready for minifb
}

struct Shared {
    latest: Mutex<Option<Frame>>,
    shutdown: AtomicBool,
    // Write half of the current connection, for sending control bytes upstream.
    // None while disconnected.
    tx: Mutex<Option<TcpStream>>,
    // Native (TV) resolution from the handshake; the display target the encoded
    // frames are upscaled toward. None until the first successful handshake.
    native: Mutex<Option<(usize, usize)>>,
}

/// Send a single control byte to the console, if connected.
fn send_ctrl(shared: &Shared, b: u8) {
    if let Some(s) = shared.tx.lock().unwrap().as_mut() {
        let _ = s.write_all(&[b]);
    }
}

fn read_u32_be(stream: &mut TcpStream) -> std::io::Result<u32> {
    let mut b = [0u8; 4];
    stream.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

/// Nearest-neighbour resample of a packed-0RGB image from `sw`x`sh` to `dw`x`dh`
/// into `out`. Unlike a fixed integer upscale this handles non-integer ratios
/// (e.g. 426 -> 1280), so the display target can stay at native resolution while
/// the encoded resolution changes with the adaptive band. (Phase 3 will replace
/// this nearest-neighbour step with an edge-aware upscaler.)
fn resample(src: &[u32], sw: usize, sh: usize, dw: usize, dh: usize, out: &mut Vec<u32>) {
    out.resize(dw * dh, 0);
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return;
    }
    for dy in 0..dh {
        let sy = dy * sh / dh;
        let src_row = &src[sy * sw..sy * sw + sw];
        let dst_row = &mut out[dy * dw..dy * dw + dw];
        for dx in 0..dw {
            dst_row[dx] = src_row[dx * sw / dw];
        }
    }
}

fn rd_u16_be(b: &[u8], o: usize) -> usize {
    ((b[o] as usize) << 8) | b[o + 1] as usize
}
fn rd_u32_be(b: &[u8], o: usize) -> usize {
    ((b[o] as usize) << 24)
        | ((b[o + 1] as usize) << 16)
        | ((b[o + 2] as usize) << 8)
        | b[o + 3] as usize
}

/// Decode one strip's JPEG straight into the full frame buffer at `strip_y`.
/// Returns false on a malformed/oversized strip.
fn blit_strip(jpeg: &[u8], frame: &mut [u32], w: usize, h: usize, strip_y: usize) -> bool {
    let mut decoder = jpeg_decoder::Decoder::new(Cursor::new(jpeg));
    let pixels = match decoder.decode() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("strip decode failed: {e}");
            return false;
        }
    };
    let info = match decoder.info() {
        Some(i) => i,
        None => return false,
    };
    let sw = info.width as usize;
    let sh = info.height as usize;
    if sw != w || strip_y + sh > h {
        eprintln!("strip geometry mismatch: {sw}x{sh}@{strip_y} into {w}x{h}");
        return false;
    }
    match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => {
            for sy in 0..sh {
                let dst = &mut frame[(strip_y + sy) * w..(strip_y + sy) * w + w];
                let src = &pixels[sy * w * 3..sy * w * 3 + w * 3];
                for x in 0..w {
                    let o = x * 3;
                    dst[x] = (u32::from(src[o]) << 16)
                        | (u32::from(src[o + 1]) << 8)
                        | u32::from(src[o + 2]);
                }
            }
        }
        jpeg_decoder::PixelFormat::L8 => {
            for sy in 0..sh {
                let dst = &mut frame[(strip_y + sy) * w..(strip_y + sy) * w + w];
                let src = &pixels[sy * w..sy * w + w];
                for x in 0..w {
                    let v = u32::from(src[x]);
                    dst[x] = (v << 16) | (v << 8) | v;
                }
            }
        }
        other => {
            eprintln!("unexpected jpeg pixel format {other:?}");
            return false;
        }
    }
    true
}

/// Stats from applying one frame, for instrumentation.
struct FrameStats {
    strips: usize,  // total strips in the frame
    skipped: usize, // strips sent as UNCHANGED (no JPEG)
}

/// Holds the persistent frame buffer that survives across frames. UNCHANGED
/// strips are left untouched; only JPEG strips are blitted in. Reset (a fresh
/// buffer) per connection, where the console guarantees a full keyframe.
struct Assembler {
    buf: Vec<u32>,
    w: usize,
    h: usize,
}

impl Assembler {
    fn new() -> Self {
        Assembler { buf: Vec::new(), w: 0, h: 0 }
    }

    /// Apply one multi-strip payload (without the leading outerLen) onto the
    /// persistent buffer. Returns per-frame stats, or None on a malformed frame.
    fn apply(&mut self, payload: &[u8]) -> Option<FrameStats> {
        if payload.len() < 5 {
            return None;
        }
        let w = rd_u16_be(payload, 0);
        let h = rd_u16_be(payload, 2);
        let n = payload[4] as usize;
        if w == 0 || h == 0 || n == 0 {
            return None;
        }
        // A resolution change reallocates the buffer; the console always sends a
        // full keyframe on the first frame at a new size, so it gets fully painted.
        if w != self.w || h != self.h || self.buf.len() != w * h {
            self.buf = vec![0u32; w * h];
            self.w = w;
            self.h = h;
        }

        let mut off = 5;
        let mut skipped = 0;
        for _ in 0..n {
            if off + 5 > payload.len() {
                return None;
            }
            let strip_y = rd_u16_be(payload, off);
            let _strip_h = rd_u16_be(payload, off + 2);
            let strip_type = payload[off + 4];
            off += 5;
            match strip_type {
                STRIP_TYPE_UNCHANGED => {
                    skipped += 1; // leave this region of the persistent buffer alone
                }
                STRIP_TYPE_JPEG => {
                    if off + 4 > payload.len() {
                        return None;
                    }
                    let jlen = rd_u32_be(payload, off);
                    off += 4;
                    if off + jlen > payload.len() {
                        return None;
                    }
                    if !blit_strip(&payload[off..off + jlen], &mut self.buf, w, h, strip_y) {
                        return None;
                    }
                    off += jlen;
                }
                other => {
                    eprintln!("unknown strip type {other:#04x}; reconnecting");
                    return None;
                }
            }
        }
        Some(FrameStats { strips: n, skipped })
    }

    /// A display snapshot of the current persistent buffer.
    fn snapshot(&self) -> Frame {
        Frame { width: self.w, height: self.h, buffer: self.buf.clone() }
    }
}

/// Read and validate the protocol handshake. Returns the native (TV) resolution,
/// or Err on a magic/version mismatch so the caller refuses the stream instead of
/// misparsing it.
fn read_handshake(stream: &mut TcpStream) -> std::io::Result<(usize, usize)> {
    let mut hs = [0u8; 9];
    stream.read_exact(&mut hs)?;
    if &hs[0..4] != STREAM_MAGIC {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "bad stream header id {:02x?} (old/incompatible console?)",
                &hs[0..4]
            ),
        ));
    }
    if hs[4] != PROTOCOL_VERSION {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "console protocol v{}, this viewer needs v{PROTOCOL_VERSION}",
                hs[4]
            ),
        ));
    }
    let native_w = ((hs[5] as usize) << 8) | hs[6] as usize;
    let native_h = ((hs[7] as usize) << 8) | hs[8] as usize;
    if native_w == 0 || native_h == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stream header dimensions are zero",
        ));
    }
    Ok((native_w, native_h))
}

/// Read multi-strip frames until the socket errors. Each frame is applied onto a
/// persistent buffer (UNCHANGED strips kept), then a snapshot overwrites the
/// single shared slot (older undisplayed frames are dropped). A per-second line
/// of effective FPS / bytes-per-frame / % strips skipped is logged to stderr.
fn read_frames(mut stream: TcpStream, shared: &Shared) {
    let mut asm = Assembler::new();
    // Rolling 1-second instrumentation window.
    let mut win_start = Instant::now();
    let mut win_frames = 0u32;
    let mut win_bytes = 0u64; // outerLen bytes actually received on the wire
    let mut win_strips = 0u64;
    let mut win_skipped = 0u64;
    loop {
        if shared.shutdown.load(Ordering::Relaxed) {
            return;
        }
        let len = match read_u32_be(&mut stream) {
            Ok(l) => l as usize,
            Err(e) => {
                eprintln!("stream ended: {e}");
                return;
            }
        };
        if len == 0 || len > MAX_FRAME_BYTES {
            eprintln!("bad frame length {len}; reconnecting");
            return;
        }
        let mut payload = vec![0u8; len];
        if let Err(e) = stream.read_exact(&mut payload) {
            eprintln!("stream ended mid-frame: {e}");
            return;
        }
        match asm.apply(&payload) {
            Some(stats) => {
                *shared.latest.lock().unwrap() = Some(asm.snapshot()); // drops previous undisplayed
                win_frames += 1;
                win_bytes += len as u64;
                win_strips += stats.strips as u64;
                win_skipped += stats.skipped as u64;
            }
            None => return, // malformed frame -> drop the connection and reconnect
        }

        let elapsed = win_start.elapsed();
        if elapsed >= Duration::from_secs(1) && win_frames > 0 {
            let fps = win_frames as f64 / elapsed.as_secs_f64();
            let kb_per_frame = (win_bytes as f64 / win_frames as f64) / 1024.0;
            let skip_pct = if win_strips > 0 {
                win_skipped as f64 * 100.0 / win_strips as f64
            } else {
                0.0
            };
            eprintln!(
                "viewer: {fps:.1} fps | {kb_per_frame:.1} KB/frame | {skip_pct:.0}% strips skipped | {}x{}",
                asm.w, asm.h
            );
            win_start = Instant::now();
            win_frames = 0;
            win_bytes = 0;
            win_strips = 0;
            win_skipped = 0;
        }
    }
}

/// Connect (and auto-reconnect) to the console, reading frames into `shared`.
fn reader_thread(addr: String, shared: Arc<Shared>) {
    while !shared.shutdown.load(Ordering::Relaxed) {
        match TcpStream::connect(&addr) {
            Ok(mut stream) => {
                stream.set_nodelay(true).ok();
                // Validate the protocol handshake before anything else; refuse a
                // mismatched/old console rather than misparsing its frames.
                let (nw, nh) = match read_handshake(&mut stream) {
                    Ok(dims) => dims,
                    Err(e) => {
                        eprintln!("stream setup with {addr} failed: {e}");
                        std::thread::sleep(Duration::from_millis(1000));
                        continue;
                    }
                };
                *shared.native.lock().unwrap() = Some((nw, nh));
                // Stash a write clone so the UI thread can send control bytes.
                if let Ok(w) = stream.try_clone() {
                    *shared.tx.lock().unwrap() = Some(w);
                }
                println!("connected to {addr} (protocol v{PROTOCOL_VERSION}, native {nw}x{nh})");
                read_frames(stream, &shared);
                *shared.tx.lock().unwrap() = None;
            }
            Err(e) => {
                eprintln!("connect to {addr} failed: {e}");
            }
        }
        if shared.shutdown.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(500)); // before retry
    }
}

fn main() {
    let addr = std::env::args().nth(1).unwrap_or_else(|| {
        eprintln!("usage: wiiu-tv-viewer <console-ip[:port]>");
        std::process::exit(2);
    });
    let addr = if addr.contains(':') {
        addr
    } else {
        format!("{addr}:{DEFAULT_PORT}")
    };

    let shared = Arc::new(Shared {
        latest: Mutex::new(None),
        shutdown: AtomicBool::new(false),
        tx: Mutex::new(None),
        native: Mutex::new(None),
    });

    {
        let addr = addr.clone();
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || reader_thread(addr, shared));
    }

    println!("controls:  1 Performance   2 Balanced   3 Quality");
    println!("           A toggle auto-quality   Up/Down nudge quality   Esc quit");
    println!("waiting for first frame from {addr} ...");
    // Block until the first frame arrives so we have something to show.
    let first = loop {
        if let Some(f) = shared.latest.lock().unwrap().take() {
            break f;
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    // We resample to the native size ourselves and feed minifb a buffer that
    // exactly matches the window, so minifb never runs its (Wayland-buggy) scaler.
    let make_window = |nw: usize, nh: usize| -> Window {
        let mut w = Window::new(
            "Wii U TV stream",
            nw,
            nh,
            WindowOptions {
                resize: false,
                scale: Scale::X1,
                scale_mode: ScaleMode::Stretch,
                ..WindowOptions::default()
            },
        )
        .expect("failed to create window");
        w.set_target_fps(60);
        w
    };

    // Window is sized to the native resolution from the handshake (set before any
    // frame). The encoded resolution changes with the band, but we always resample
    // up to native, so the window stays a fixed size and is never recreated on a
    // band change (which previously also tripped a minifb/Wayland cleanup warning).
    let (mut nat_w, mut nat_h) = shared
        .native
        .lock()
        .unwrap()
        .unwrap_or((first.width, first.height));
    let mut window = make_window(nat_w, nat_h);

    let mut current = first;
    let mut scaled: Vec<u32> = Vec::new();
    let mut auto_on = true; // mirrors the console default; A toggles it
    while window.is_open() && !window.is_key_down(Key::Escape) {
        // Handle control keys (edge-triggered) and send them upstream.
        for key in window.get_keys_pressed(KeyRepeat::No) {
            match key {
                Key::Key1 => {
                    send_ctrl(&shared, CTRL_MODE_PERFORMANCE);
                    println!("-> Performance mode");
                }
                Key::Key2 => {
                    send_ctrl(&shared, CTRL_MODE_BALANCED);
                    println!("-> Balanced mode");
                }
                Key::Key3 => {
                    send_ctrl(&shared, CTRL_MODE_QUALITY);
                    println!("-> Quality mode");
                }
                Key::A => {
                    auto_on = !auto_on;
                    send_ctrl(&shared, if auto_on { CTRL_AUTO_ON } else { CTRL_AUTO_OFF });
                    println!("-> auto-quality {}", if auto_on { "ON" } else { "OFF (pinned)" });
                }
                Key::Up => {
                    auto_on = false;
                    send_ctrl(&shared, CTRL_QUALITY_UP);
                    println!("-> quality up (pinned)");
                }
                Key::Down => {
                    auto_on = false;
                    send_ctrl(&shared, CTRL_QUALITY_DOWN);
                    println!("-> quality down (pinned)");
                }
                _ => {}
            }
        }

        if let Some(f) = shared.latest.lock().unwrap().take() {
            current = f;
        }
        // Native resolution only changes if we reconnect to a different console;
        // recreate the window in that (rare) case.
        if let Some((nw, nh)) = *shared.native.lock().unwrap() {
            if nw != nat_w || nh != nat_h {
                nat_w = nw;
                nat_h = nh;
                window = make_window(nat_w, nat_h);
            }
        }
        resample(&current.buffer, current.width, current.height, nat_w, nat_h, &mut scaled);
        window
            .update_with_buffer(&scaled, nat_w, nat_h)
            .expect("failed to update window");
    }

    shared.shutdown.store(true, Ordering::Relaxed);
}
