//! Phase 3 live viewer for the SwipSwapMeStream Wii U plugin.
//!
//! Connects to the console (TCP 7766), receives a stream of length-prefixed
//! JPEG frames, decodes them and shows a live window.
//!
//! Multi-strip wire protocol (console -> PC), repeated per frame:
//!   [4 bytes BE] outerLen (number of bytes that follow)
//!   [2 bytes BE] full frame width W
//!   [2 bytes BE] full frame height H
//!   [1 byte    ] strip count N
//!   then N times:
//!     [2 bytes BE] strip Y offset (row in the full frame)
//!     [2 bytes BE] strip height
//!     [4 bytes BE] jpeg length
//!     [jpeg bytes] a complete baseline JPEG (W x stripHeight)
//!
//! The console splits each frame into N horizontal strips and JPEG-encodes them
//! in parallel across its CPU cores; we decode each strip and blit it into the
//! full frame buffer at its row offset.
//!
//! Usage:
//!   wiiu-tv-viewer <console-ip[:port]>
//!
//! Design notes (these prevent the OOM/freeze seen earlier):
//!   - Exactly ONE frame is held between the reader and UI threads (latest
//!     wins, older frames are dropped). Memory is bounded regardless of UI
//!     stalls, so the socket reader can never run memory away.
//!   - The window is created once and minifb scales each frame to it; we never
//!     recreate the window mid-stream.
//!   - The reader auto-reconnects, so launching a game on the console (which
//!     drops and reopens its server) recovers on its own.

use std::io::{Cursor, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use minifb::{Key, KeyRepeat, Scale, ScaleMode, Window, WindowOptions};

const DEFAULT_PORT: u16 = 7766;

// Control bytes sent back up the TCP link (must match capture.h CTRL_*).
const CTRL_MODE_PERFORMANCE: u8 = 0x01;
const CTRL_MODE_BALANCED: u8 = 0x02;
const CTRL_MODE_QUALITY: u8 = 0x03;
const CTRL_AUTO_ON: u8 = 0x10;
const CTRL_AUTO_OFF: u8 = 0x11;
const CTRL_QUALITY_UP: u8 = 0x20;
const CTRL_QUALITY_DOWN: u8 = 0x21;
// Integer upscale done by US (not minifb, whose Wayland scaler segfaults). The
// window is created at the upscaled size and updated with a matching buffer, so
// minifb only ever does a straight copy.
const UPSCALE: usize = 2;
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

/// Nearest-neighbour integer upscale of a packed-0RGB image into `out`.
fn upscale(src: &[u32], w: usize, h: usize, factor: usize, out: &mut Vec<u32>) {
    let ow = w * factor;
    out.resize(ow * h * factor, 0);
    for y in 0..h {
        let src_row = &src[y * w..y * w + w];
        for fy in 0..factor {
            let dst_row = &mut out[(y * factor + fy) * ow..(y * factor + fy) * ow + ow];
            for x in 0..w {
                let v = src_row[x];
                let base = x * factor;
                for fx in 0..factor {
                    dst_row[base + fx] = v;
                }
            }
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

/// Parse one multi-strip payload (without the leading outerLen) into a Frame.
fn decode_frame(payload: &[u8]) -> Option<Frame> {
    if payload.len() < 5 {
        return None;
    }
    let w = rd_u16_be(payload, 0);
    let h = rd_u16_be(payload, 2);
    let n = payload[4] as usize;
    if w == 0 || h == 0 || n == 0 {
        return None;
    }
    let mut buffer = vec![0u32; w * h];
    let mut off = 5;
    for _ in 0..n {
        if off + 8 > payload.len() {
            return None;
        }
        let strip_y = rd_u16_be(payload, off);
        let _strip_h = rd_u16_be(payload, off + 2);
        let jlen = rd_u32_be(payload, off + 4);
        off += 8;
        if off + jlen > payload.len() {
            return None;
        }
        if !blit_strip(&payload[off..off + jlen], &mut buffer, w, h, strip_y) {
            return None;
        }
        off += jlen;
    }
    Some(Frame { width: w, height: h, buffer })
}

/// Read multi-strip frames until the socket errors. Each decoded frame overwrites
/// the single shared slot (older undisplayed frames are dropped).
fn read_frames(mut stream: TcpStream, shared: &Shared) {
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
        if let Some(frame) = decode_frame(&payload) {
            *shared.latest.lock().unwrap() = Some(frame); // drops any previous undisplayed frame
        }
    }
}

/// Connect (and auto-reconnect) to the console, reading frames into `shared`.
fn reader_thread(addr: String, shared: Arc<Shared>) {
    while !shared.shutdown.load(Ordering::Relaxed) {
        match TcpStream::connect(&addr) {
            Ok(stream) => {
                stream.set_nodelay(true).ok();
                // Stash a write clone so the UI thread can send control bytes.
                if let Ok(w) = stream.try_clone() {
                    *shared.tx.lock().unwrap() = Some(w);
                }
                println!("connected to {addr}");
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
    });

    {
        let addr = addr.clone();
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || reader_thread(addr, shared));
    }

    println!("controls:  1 Performance   2 Balanced   3 Quality");
    println!("           A toggle auto-quality   Up/Down nudge quality   Esc quit");
    println!("waiting for first frame from {addr} ...");
    // Block until the first frame arrives so we know the window size.
    let first = loop {
        if let Some(f) = shared.latest.lock().unwrap().take() {
            break f;
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    // We upscale ourselves and always feed minifb a buffer that exactly matches
    // the window size, so minifb never runs its (Wayland-buggy) scaler.
    let make_window = |nw: usize, nh: usize| -> Window {
        let mut w = Window::new(
            "Wii U TV stream",
            nw * UPSCALE,
            nh * UPSCALE,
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

    let mut nw = first.width;
    let mut nh = first.height;
    let mut window = make_window(nw, nh);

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
        if current.width != nw || current.height != nh {
            nw = current.width;
            nh = current.height;
            window = make_window(nw, nh);
        }
        upscale(&current.buffer, nw, nh, UPSCALE, &mut scaled);
        window
            .update_with_buffer(&scaled, nw * UPSCALE, nh * UPSCALE)
            .expect("failed to update window");
    }

    shared.shutdown.store(true, Ordering::Relaxed);
}
