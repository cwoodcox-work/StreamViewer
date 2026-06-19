//! Phase 2 receiver for the SwipSwapMeStream Wii U plugin.
//!
//! Connects to the console (which listens on TCP 7766), reads one raw,
//! untiled TV frame plus a small header, converts it to RGBA8, and writes a
//! PNG. The console does NOT convert the pixel format, so we unpack here.
//!
//! Usage:
//!   wiiu-tv-receiver <console-ip[:port]> [--out FILE] [--be] [--bgr]
//!
//!   --out FILE   output PNG path (default: frame.png)
//!   --be         read each 32bpp pixel word as big-endian instead of little
//!   --bgr        swap the red and blue channels
//!
//! The console logs its own IP and port over UDP at startup, so read it there.
//! If colors look swapped or scrambled, try toggling --be / --bgr; this lets us
//! nail down the on-the-wire byte/bit order without recompiling.

use std::io::{Read, Write};
use std::net::TcpStream;

const WIRE_MAGIC: u32 = 0x5754_4656; // "WTFV"
const DEFAULT_PORT: u16 = 7766;

// GX2 surface formats we know how to unpack.
const GX2_FMT_R10G10B10A2: u32 = 0x19;
const GX2_FMT_RGBA8: u32 = 0x1a;

struct Header {
    width: u32,
    height: u32,
    pitch: u32,
    format: u32,
    bytes_per_pixel: u32,
    data_len: u32,
}

fn read_exact(stream: &mut TcpStream, buf: &mut [u8]) -> std::io::Result<()> {
    stream.read_exact(buf)
}

fn read_u32_be(stream: &mut TcpStream) -> std::io::Result<u32> {
    let mut b = [0u8; 4];
    read_exact(stream, &mut b)?;
    Ok(u32::from_be_bytes(b))
}

fn read_header(stream: &mut TcpStream) -> std::io::Result<Header> {
    let magic = read_u32_be(stream)?;
    if magic != WIRE_MAGIC {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("bad magic 0x{magic:08x} (expected 0x{WIRE_MAGIC:08x})"),
        ));
    }
    let version = read_u32_be(stream)?;
    let width = read_u32_be(stream)?;
    let height = read_u32_be(stream)?;
    let pitch = read_u32_be(stream)?;
    let format = read_u32_be(stream)?;
    let bytes_per_pixel = read_u32_be(stream)?;
    let data_len = read_u32_be(stream)?;
    println!(
        "header: v{version} {width}x{height} pitch={pitch} fmt=0x{format:x} bpp={bytes_per_pixel} bytes={data_len}"
    );
    Ok(Header {
        width,
        height,
        pitch,
        format,
        bytes_per_pixel,
        data_len,
    })
}

fn scale10_to_8(v: u32) -> u8 {
    // take the top 8 bits of the 10-bit channel
    (v >> 2) as u8
}

/// Convert the raw linear frame into a tightly packed width*height RGBA8 buffer.
fn convert(hdr: &Header, raw: &[u8], be: bool, bgr: bool) -> Vec<u8> {
    let w = hdr.width as usize;
    let h = hdr.height as usize;
    let stride_bytes = hdr.pitch as usize * hdr.bytes_per_pixel as usize;
    let mut out = vec![0u8; w * h * 4];

    for y in 0..h {
        let row = &raw[y * stride_bytes..];
        for x in 0..w {
            let off = x * 4;
            let word = [row[off], row[off + 1], row[off + 2], row[off + 3]];
            let (mut r, g, mut b, a);
            match hdr.format {
                GX2_FMT_R10G10B10A2 => {
                    let p = if be {
                        u32::from_be_bytes(word)
                    } else {
                        u32::from_le_bytes(word)
                    };
                    // RGB10_A2: R in the low 10 bits, A in the top 2.
                    r = scale10_to_8(p & 0x3ff);
                    g = scale10_to_8((p >> 10) & 0x3ff);
                    b = scale10_to_8((p >> 20) & 0x3ff);
                    a = 0xff; // 2-bit alpha is meaningless for viewing; force opaque
                }
                GX2_FMT_RGBA8 => {
                    if be {
                        r = word[3];
                        g = word[2];
                        b = word[1];
                    } else {
                        r = word[0];
                        g = word[1];
                        b = word[2];
                    }
                    a = 0xff;
                }
                other => {
                    panic!("unsupported GX2 format 0x{other:x}; only R10G10B10A2 (0x19) and RGBA8 (0x1a) are implemented");
                }
            }
            if bgr {
                std::mem::swap(&mut r, &mut b);
            }
            let o = (y * w + x) * 4;
            out[o] = r;
            out[o + 1] = g;
            out[o + 2] = b;
            out[o + 3] = a;
        }
    }
    out
}

fn write_png(path: &str, width: u32, height: u32, rgba: &[u8]) -> std::io::Result<()> {
    let file = std::fs::File::create(path)?;
    let w = std::io::BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    writer
        .write_image_data(rgba)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    Ok(())
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut addr: Option<String> = None;
    let mut out = "frame.png".to_string();
    let mut be = false;
    let mut bgr = false;

    while let Some(a) = args.next() {
        match a.as_str() {
            "--out" => out = args.next().expect("--out needs a value"),
            "--be" => be = true,
            "--bgr" => bgr = true,
            "-h" | "--help" => {
                eprintln!("usage: wiiu-tv-receiver <console-ip[:port]> [--out FILE] [--be] [--bgr]");
                return;
            }
            other => addr = Some(other.to_string()),
        }
    }

    let addr = addr.unwrap_or_else(|| {
        eprintln!("usage: wiiu-tv-receiver <console-ip[:port]> [--out FILE] [--be] [--bgr]");
        std::process::exit(2);
    });
    let addr = if addr.contains(':') {
        addr
    } else {
        format!("{addr}:{DEFAULT_PORT}")
    };

    println!("connecting to {addr} ...");
    let mut stream = TcpStream::connect(&addr).expect("failed to connect to console");
    stream.set_nodelay(true).ok();
    // Connecting arms the capture on the console side; nothing else to send.
    stream.flush().ok();

    let hdr = read_header(&mut stream).expect("failed to read header");

    if hdr.bytes_per_pixel != 4 {
        panic!("unexpected bytesPerPixel {} (only 32bpp handled)", hdr.bytes_per_pixel);
    }
    let mut raw = vec![0u8; hdr.data_len as usize];
    read_exact(&mut stream, &mut raw).expect("failed to read frame payload");
    println!("received {} bytes", raw.len());

    let rgba = convert(&hdr, &raw, be, bgr);
    write_png(&out, hdr.width, hdr.height, &rgba).expect("failed to write PNG");
    println!("wrote {out} ({}x{})", hdr.width, hdr.height);
}
