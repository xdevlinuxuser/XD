//! xd-bootimg - pure Rust custom boot image processor for XD Linux.
//!
//! Decodes GIF (static & animated), BMP, PPM (P6), and TGA, and generates:
//!   - GRUB2 24-bit uncompressed TGA background (--tga)
//!   - XD Framebuffer animated/static splash (--fb)
//!   - 24-bit ANSI half-block console splash (--ansi)

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

struct Frame {
    delay_ms: u32,
    rgba: Vec<u8>,
}

struct ImageData {
    width: u32,
    height: u32,
    frames: Vec<Frame>,
}

fn read_u16_le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn read_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn resize_nearest(rgba: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut out = vec![0u8; (dw * dh * 4) as usize];
    for y in 0..dh {
        let sy = (y * sh) / dh;
        for x in 0..dw {
            let sx = (x * sw) / dw;
            let sp = ((sy * sw + sx) * 4) as usize;
            let dp = ((y * dw + x) * 4) as usize;
            out[dp..dp + 4].copy_from_slice(&rgba[sp..sp + 4]);
        }
    }
    out
}

fn composite_on_bg(rgba: &[u8], w: u32, h: u32, cw: u32, ch: u32) -> Vec<u8> {
    let (scaled, sw, sh) = if w > cw || h > ch {
        let scale = (cw as f64 / w as f64).min(ch as f64 / h as f64);
        let nw = (w as f64 * scale).max(1.0) as u32;
        let nh = (h as f64 * scale).max(1.0) as u32;
        (resize_nearest(rgba, w, h, nw, nh), nw, nh)
    } else {
        (rgba.to_vec(), w, h)
    };

    let mut canvas = vec![0u8; (cw * ch * 4) as usize];
    for px in canvas.chunks_exact_mut(4) {
        px[0] = 13;
        px[1] = 17;
        px[2] = 23;
        px[3] = 255;
    }

    let ox = (cw - sw) / 2;
    let oy = (ch - sh) / 2;
    for y in 0..sh {
        for x in 0..sw {
            let sp = ((y * sw + x) * 4) as usize;
            let dp = (((oy + y) * cw + (ox + x)) * 4) as usize;
            let a = scaled[sp + 3] as u32;
            if a == 255 {
                canvas[dp..dp + 4].copy_from_slice(&scaled[sp..sp + 4]);
            } else if a > 0 {
                let inv = 255 - a;
                canvas[dp] = ((scaled[sp] as u32 * a + canvas[dp] as u32 * inv) / 255) as u8;
                canvas[dp + 1] =
                    ((scaled[sp + 1] as u32 * a + canvas[dp + 1] as u32 * inv) / 255) as u8;
                canvas[dp + 2] =
                    ((scaled[sp + 2] as u32 * a + canvas[dp + 2] as u32 * inv) / 255) as u8;
                canvas[dp + 3] = 255;
            }
        }
    }
    canvas
}

// ---------------------------------------------------------------------------
// GIF87a / GIF89a Decoder
// ---------------------------------------------------------------------------
fn lzw_decode(min_code_size: u8, data: &[u8], expected_len: usize) -> Vec<u8> {
    let clear_code = 1usize << min_code_size;
    let end_code = clear_code + 1;
    let mut code_size = (min_code_size + 1) as usize;
    let mut next_code = end_code + 1;
    let mut max_code = 1usize << code_size;

    let mut table: HashMap<usize, Vec<u8>> = (0..clear_code).map(|i| (i, vec![i as u8])).collect();
    let mut out = Vec::with_capacity(expected_len);

    let mut bit_buf: u32 = 0;
    let mut bit_cnt: usize = 0;
    let mut pos: usize = 0;
    let mut prev: Option<Vec<u8>> = None;

    let next_bits = |n: usize,
                     bit_buf: &mut u32,
                     bit_cnt: &mut usize,
                     pos: &mut usize|
     -> Option<usize> {
        while *bit_cnt < n {
            if *pos >= data.len() {
                return None;
            }
            *bit_buf |= (data[*pos] as u32) << *bit_cnt;
            *bit_cnt += 8;
            *pos += 1;
        }
        let val = (*bit_buf & ((1u32 << n) - 1)) as usize;
        *bit_buf >>= n;
        *bit_cnt -= n;
        Some(val)
    };

    while let Some(code) = next_bits(code_size, &mut bit_buf, &mut bit_cnt, &mut pos) {
        if code == end_code {
            break;
        }
        if code == clear_code {
            code_size = (min_code_size + 1) as usize;
            next_code = end_code + 1;
            max_code = 1usize << code_size;
            table = (0..clear_code).map(|i| (i, vec![i as u8])).collect();
            prev = None;
            continue;
        }

        let entry = if let Some(e) = table.get(&code) {
            e.clone()
        } else if code == next_code {
            let Some(ref p) = prev else { break };
            let mut e = p.clone();
            e.push(p[0]);
            e
        } else {
            break;
        };

        out.extend_from_slice(&entry);
        if out.len() >= expected_len {
            break;
        }

        if let Some(ref p) = prev {
            if next_code < 4096 {
                let mut new_entry = p.clone();
                new_entry.push(entry[0]);
                table.insert(next_code, new_entry);
                next_code += 1;
                if next_code == max_code && code_size < 12 {
                    code_size += 1;
                    max_code = 1usize << code_size;
                }
            }
        }
        prev = Some(entry);
    }

    out.resize(expected_len, 0);
    out
}

fn read_subblocks(raw: &[u8], mut pos: usize) -> (Vec<u8>, usize) {
    let mut buf = Vec::new();
    while pos < raw.len() {
        let sz = raw[pos] as usize;
        pos += 1;
        if sz == 0 {
            break;
        }
        let end = (pos + sz).min(raw.len());
        buf.extend_from_slice(&raw[pos..end]);
        pos = end;
    }
    (buf, pos)
}

fn decode_gif(raw: &[u8]) -> Result<ImageData, String> {
    if raw.len() < 13 || (&raw[..6] != b"GIF87a" && &raw[..6] != b"GIF89a") {
        return Err("not a valid GIF file".into());
    }
    let w = read_u16_le(raw, 6) as u32;
    let h = read_u16_le(raw, 8) as u32;
    let packed = raw[10];
    let mut pos = 13usize;

    let gct = if packed & 0x80 != 0 {
        let gct_size = 1usize << ((packed & 0x07) + 1);
        let end = pos + 3 * gct_size;
        if end > raw.len() {
            return Err("truncated GIF global color table".into());
        }
        let slice = &raw[pos..end];
        pos = end;
        Some(slice)
    } else {
        None
    };

    let mut canvas = vec![0u8; (w * h * 4) as usize];
    for px in canvas.chunks_exact_mut(4) {
        px.copy_from_slice(&[13, 17, 23, 255]);
    }

    let mut frames = Vec::new();
    let mut delay_ms: u32 = 80;
    let mut trans_idx: Option<u8> = None;
    let mut disposal: u8 = 0;

    while pos < raw.len() {
        let blk = raw[pos];
        pos += 1;
        if blk == 0x3B {
            break;
        } else if blk == 0x21 {
            if pos >= raw.len() {
                break;
            }
            let label = raw[pos];
            pos += 1;
            let (ext_data, next_pos) = read_subblocks(raw, pos);
            pos = next_pos;
            if label == 0xF9 && ext_data.len() >= 4 {
                let flags = ext_data[0];
                disposal = (flags >> 2) & 0x07;
                let has_trans = (flags & 0x01) != 0;
                let d_cs = read_u16_le(&ext_data, 1) as u32;
                delay_ms = if d_cs > 0 { (d_cs * 10).max(30) } else { 80 };
                trans_idx = if has_trans { Some(ext_data[3]) } else { None };
            }
        } else if blk == 0x2C {
            if pos + 9 > raw.len() {
                break;
            }
            let ix = read_u16_le(raw, pos) as u32;
            let iy = read_u16_le(raw, pos + 2) as u32;
            let iw = read_u16_le(raw, pos + 4) as u32;
            let ih = read_u16_le(raw, pos + 6) as u32;
            let ipacked = raw[pos + 8];
            pos += 9;

            let lct = if ipacked & 0x80 != 0 {
                let lct_size = 1usize << ((ipacked & 0x07) + 1);
                let end = pos + 3 * lct_size;
                if end > raw.len() {
                    break;
                }
                let slice = &raw[pos..end];
                pos = end;
                Some(slice)
            } else {
                gct
            };

            let interlaced = (ipacked & 0x40) != 0;
            if pos >= raw.len() {
                break;
            }
            let min_lzw = raw[pos];
            pos += 1;
            let (comp, next_pos) = read_subblocks(raw, pos);
            pos = next_pos;

            let mut indices = lzw_decode(min_lzw, &comp, (iw * ih) as usize);
            if interlaced {
                let mut deint = vec![0u8; (iw * ih) as usize];
                let mut row_idx = 0usize;
                for (start, step) in [(0, 8), (4, 8), (2, 4), (1, 2)] {
                    let mut y = start;
                    while y < ih as usize {
                        let dst = y * iw as usize;
                        let src = row_idx * iw as usize;
                        deint[dst..dst + iw as usize]
                            .copy_from_slice(&indices[src..src + iw as usize]);
                        row_idx += 1;
                        y += step;
                    }
                }
                indices = deint;
            }

            let prev_canvas = if disposal == 3 {
                Some(canvas.clone())
            } else {
                None
            };

            for y in 0..ih {
                let cy = iy + y;
                if cy >= h {
                    continue;
                }
                for x in 0..iw {
                    let cx = ix + x;
                    if cx >= w {
                        continue;
                    }
                    let idx = indices[(y * iw + x) as usize];
                    if trans_idx == Some(idx) {
                        continue;
                    }
                    if let Some(ct) = lct {
                        let ci = idx as usize * 3;
                        if ci + 2 < ct.len() {
                            let dp = ((cy * w + cx) * 4) as usize;
                            canvas[dp] = ct[ci];
                            canvas[dp + 1] = ct[ci + 1];
                            canvas[dp + 2] = ct[ci + 2];
                            canvas[dp + 3] = 255;
                        }
                    }
                }
            }

            frames.push(Frame {
                delay_ms,
                rgba: canvas.clone(),
            });

            if disposal == 2 {
                for y in 0..ih {
                    let cy = iy + y;
                    if cy < h {
                        for x in 0..iw {
                            let cx = ix + x;
                            if cx < w {
                                let dp = ((cy * w + cx) * 4) as usize;
                                canvas[dp..dp + 4].copy_from_slice(&[13, 17, 23, 255]);
                            }
                        }
                    }
                }
            } else if disposal == 3 {
                if let Some(prev) = prev_canvas {
                    canvas = prev;
                }
            }

            delay_ms = 80;
            trans_idx = None;
            disposal = 0;
        } else {
            break;
        }
    }

    if frames.is_empty() {
        return Err("GIF contained no frames".into());
    }
    Ok(ImageData {
        width: w,
        height: h,
        frames,
    })
}

// ---------------------------------------------------------------------------
// BMP & PPM Decoders
// ---------------------------------------------------------------------------
fn decode_bmp(raw: &[u8]) -> Result<ImageData, String> {
    if raw.len() < 54 || &raw[..2] != b"BM" {
        return Err("not a valid BMP file".into());
    }
    let offset = read_u32_le(raw, 10) as usize;
    let w = read_u32_le(raw, 18) as i32;
    let h_raw = read_u32_le(raw, 22) as i32;
    let bpp = read_u16_le(raw, 28);
    if w <= 0 || h_raw == 0 || (bpp != 24 && bpp != 32) {
        return Err(format!("unsupported BMP ({}x{}, {} bpp)", w, h_raw, bpp));
    }
    let top_down = h_raw < 0;
    let h = h_raw.unsigned_abs();
    let w = w as u32;
    let step = (bpp / 8) as usize;
    let row_pad = ((w as usize * step) + 3) & !3;

    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let src_y = if top_down { y } else { h - 1 - y };
        let srow = offset + src_y as usize * row_pad;
        for x in 0..w {
            let sp = srow + x as usize * step;
            let dp = ((y * w + x) * 4) as usize;
            if sp + 2 < raw.len() {
                rgba[dp] = raw[sp + 2];
                rgba[dp + 1] = raw[sp + 1];
                rgba[dp + 2] = raw[sp];
                rgba[dp + 3] = if step == 4 { raw[sp + 3] } else { 255 };
            }
        }
    }
    Ok(ImageData {
        width: w,
        height: h,
        frames: vec![Frame { delay_ms: 100, rgba }],
    })
}

fn decode_ppm(raw: &[u8]) -> Result<ImageData, String> {
    if !raw.starts_with(b"P6") {
        return Err("only binary P6 PPM supported".into());
    }
    let mut pos = 2usize;
    let mut nums = Vec::new();
    while nums.len() < 3 && pos < raw.len() {
        while pos < raw.len() && raw[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos < raw.len() && raw[pos] == b'#' {
            while pos < raw.len() && raw[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        let start = pos;
        while pos < raw.len() && !raw[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let s = std::str::from_utf8(&raw[start..pos]).map_err(|_| "invalid PPM header")?;
        nums.push(s.parse::<u32>().map_err(|_| "invalid PPM number")?);
    }
    pos += 1;
    let (w, h) = (nums[0], nums[1]);
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for i in 0..(w * h) as usize {
        let sp = pos + i * 3;
        let dp = i * 4;
        if sp + 2 < raw.len() {
            rgba[dp] = raw[sp];
            rgba[dp + 1] = raw[sp + 1];
            rgba[dp + 2] = raw[sp + 2];
            rgba[dp + 3] = 255;
        }
    }
    Ok(ImageData {
        width: w,
        height: h,
        frames: vec![Frame { delay_ms: 100, rgba }],
    })
}

fn load_image(path: &Path) -> Result<ImageData, String> {
    let raw = fs::read(path).map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
    if raw.len() >= 6 && (&raw[..6] == b"GIF87a" || &raw[..6] == b"GIF89a") {
        decode_gif(&raw)
    } else if raw.len() >= 2 && &raw[..2] == b"BM" {
        decode_bmp(&raw)
    } else if raw.starts_with(b"P6") {
        decode_ppm(&raw)
    } else {
        Err(format!(
            "unsupported image format for {} (supported: .gif, .bmp, .ppm)",
            path.display()
        ))
    }
}

// ---------------------------------------------------------------------------
// Writers: TGA (GRUB2), XDFB (xd-splash), ANSI (serial/console)
// ---------------------------------------------------------------------------
fn write_tga(path: &Path, rgba: &[u8], w: u32, h: u32) -> Result<(), String> {
    let mut out = Vec::with_capacity(18 + (w * h * 3) as usize);
    out.extend_from_slice(&[0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    out.extend_from_slice(&(w as u16).to_le_bytes());
    out.extend_from_slice(&(h as u16).to_le_bytes());
    out.push(24);
    out.push(0x20); // top-left origin

    for px in rgba.chunks_exact(4) {
        out.push(px[2]);
        out.push(px[1]);
        out.push(px[0]);
    }
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    fs::write(path, out).map_err(|e| format!("write {}: {}", path.display(), e))
}

fn write_xdfb(path: &Path, frames: &[Frame], w: u32, h: u32) -> Result<(), String> {
    let mut out = Vec::with_capacity(16 + frames.len() * (4 + (w * h * 4) as usize));
    out.extend_from_slice(b"XDFB");
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    out.extend_from_slice(&(frames.len() as u32).to_le_bytes());

    for f in frames {
        out.extend_from_slice(&f.delay_ms.to_le_bytes());
        for px in f.rgba.chunks_exact(4) {
            out.push(px[2]);
            out.push(px[1]);
            out.push(px[0]);
            out.push(px[3]);
        }
    }
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    fs::write(path, out).map_err(|e| format!("write {}: {}", path.display(), e))
}

fn write_ansi(path: &Path, rgba: &[u8], w: u32, h: u32) -> Result<(), String> {
    let cols = 64u32;
    let rows_px = (((h as f64 / w as f64) * cols as f64) as u32 & !1).max(2);
    let scaled = resize_nearest(rgba, w, h, cols, rows_px);

    let mut out = String::new();
    for y in (0..rows_px - 1).step_by(2) {
        out.push_str("  ");
        for x in 0..cols {
            let tp = ((y * cols + x) * 4) as usize;
            let bp = (((y + 1) * cols + x) * 4) as usize;
            out.push_str(&format!(
                "\x1b[38;2;{};{};{};48;2;{};{};{}m▀",
                scaled[tp],
                scaled[tp + 1],
                scaled[tp + 2],
                scaled[bp],
                scaled[bp + 1],
                scaled[bp + 2]
            ));
        }
        out.push_str("\x1b[0m\n");
    }
    out.push_str("\n  \x1b[1;36mXD Linux\x1b[0m  —  lightweight Rust init (xd + xdctl)\n");
    out.push_str("  \x1b[90mPress ESC during boot to view live boot logs\x1b[0m\n");

    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    fs::write(path, out).map_err(|e| format!("write {}: {}", path.display(), e))
}

fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let (w, h) = s
        .split_once('x')
        .or_else(|| s.split_once('X'))
        .ok_or_else(|| format!("invalid size '{}', expected WxH", s))?;
    Ok((
        w.parse::<u32>().map_err(|_| "invalid width")?,
        h.parse::<u32>().map_err(|_| "invalid height")?,
    ))
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        eprintln!("Usage: xd-bootimg <image.{{gif,bmp,ppm}}> [--tga PATH] [--fb PATH] [--ansi PATH] [--grub-size 1024x768] [--fb-max 640x480]");
        process::exit(if args.is_empty() { 2 } else { 0 });
    }

    let img_path = PathBuf::from(&args[0]);
    let mut tga_path: Option<PathBuf> = None;
    let mut fb_path: Option<PathBuf> = None;
    let mut ansi_path: Option<PathBuf> = None;
    let mut grub_size = (1024u32, 768u32);
    let mut fb_max = (640u32, 480u32);

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--tga" if i + 1 < args.len() => {
                tga_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--fb" if i + 1 < args.len() => {
                fb_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--ansi" if i + 1 < args.len() => {
                ansi_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--grub-size" if i + 1 < args.len() => {
                grub_size = parse_size(&args[i + 1]).unwrap_or_else(|e| {
                    eprintln!("xd-bootimg: {}", e);
                    process::exit(2);
                });
                i += 2;
            }
            "--fb-max" if i + 1 < args.len() => {
                fb_max = parse_size(&args[i + 1]).unwrap_or_else(|e| {
                    eprintln!("xd-bootimg: {}", e);
                    process::exit(2);
                });
                i += 2;
            }
            other => {
                eprintln!("xd-bootimg: unknown argument '{}'", other);
                process::exit(2);
            }
        }
    }

    let img = load_image(&img_path).unwrap_or_else(|e| {
        eprintln!("xd-bootimg: {}", e);
        process::exit(1);
    });

    println!(
        "Loaded {} ({}x{}, {} frame(s))",
        img_path.display(),
        img.width,
        img.height,
        img.frames.len()
    );

    if let Some(p) = tga_path {
        let canvas = composite_on_bg(&img.frames[0].rgba, img.width, img.height, grub_size.0, grub_size.1);
        write_tga(&p, &canvas, grub_size.0, grub_size.1).unwrap();
        println!("Wrote GRUB2 splash: {} ({}x{})", p.display(), grub_size.0, grub_size.1);
    }

    if let Some(p) = fb_path {
        let scale = 1.0f64
            .min(fb_max.0 as f64 / img.width as f64)
            .min(fb_max.1 as f64 / img.height as f64);
        let fw = (img.width as f64 * scale).max(1.0) as u32;
        let fh = (img.height as f64 * scale).max(1.0) as u32;
        let scaled_frames: Vec<Frame> = img
            .frames
            .iter()
            .map(|f| Frame {
                delay_ms: f.delay_ms,
                rgba: if (fw, fh) == (img.width, img.height) {
                    f.rgba.clone()
                } else {
                    resize_nearest(&f.rgba, img.width, img.height, fw, fh)
                },
            })
            .collect();
        write_xdfb(&p, &scaled_frames, fw, fh).unwrap();
        println!(
            "Wrote framebuffer splash: {} ({}x{}, {} frame(s))",
            p.display(),
            fw,
            fh,
            scaled_frames.len()
        );
    }

    if let Some(p) = ansi_path {
        write_ansi(&p, &img.frames[0].rgba, img.width, img.height).unwrap();
        println!("Wrote ANSI splash: {}", p.display());
    }
}
