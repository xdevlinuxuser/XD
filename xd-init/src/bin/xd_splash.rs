//! xd-splash - renders /etc/xd/splash.fb centered on /dev/fb0 (animated GIF support)
//! or falls back to /etc/xd/splash.ansi on text/serial consoles.
//!
//! Pressing ESC during boot switches immediately to real-time colored boot logs.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

const FBIOGET_VSCREENINFO: nix::libc::c_ulong = 0x4600;
const FBIOGET_FSCREENINFO: nix::libc::c_ulong = 0x4602;

#[repr(C)]
struct FbVarScreenInfo {
    xres: u32,
    yres: u32,
    xres_virtual: u32,
    yres_virtual: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    grayscale: u32,
    _rest: [u8; 128],
}

#[repr(C)]
struct FbFixScreenInfo {
    id: [u8; 16],
    smem_start: usize,
    smem_len: u32,
    _pad1: u32,
    type_: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16,
    ypanstep: u16,
    ywrapstep: u16,
    _pad2: u16,
    line_length: u32,
    _rest: [u8; 64],
}

struct RawTerminal {
    _file: Option<fs::File>,
    fd: i32,
    orig: Option<nix::libc::termios>,
    orig_flags: i32,
}

impl RawTerminal {
    fn enter() -> Self {
        let file = OpenOptions::new().read(true).open("/dev/console").ok();
        let fd = file
            .as_ref()
            .map(|f| f.as_raw_fd())
            .unwrap_or_else(|| std::io::stdin().as_raw_fd());
        let orig_flags = unsafe { nix::libc::fcntl(fd, nix::libc::F_GETFL) };
        unsafe {
            nix::libc::fcntl(fd, nix::libc::F_SETFL, orig_flags | nix::libc::O_NONBLOCK);
        }

        let mut term: nix::libc::termios = unsafe { std::mem::zeroed() };
        let orig = if unsafe { nix::libc::tcgetattr(fd, &mut term) } == 0 {
            let saved = term;
            term.c_lflag &= !(nix::libc::ICANON | nix::libc::ECHO);
            term.c_cc[nix::libc::VMIN] = 0;
            term.c_cc[nix::libc::VTIME] = 0;
            unsafe {
                nix::libc::tcsetattr(fd, nix::libc::TCSANOW, &term);
            }
            Some(saved)
        } else {
            None
        };

        Self {
            _file: file,
            fd,
            orig,
            orig_flags,
        }
    }

    fn esc_pressed(&self) -> bool {
        let mut buf = [0u8; 16];
        let n = unsafe {
            nix::libc::read(
                self.fd,
                buf.as_mut_ptr() as *mut nix::libc::c_void,
                buf.len(),
            )
        };
        if n > 0 {
            buf[..n as usize].contains(&0x1b)
        } else {
            false
        }
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        if let Some(ref saved) = self.orig {
            unsafe {
                nix::libc::tcsetattr(self.fd, nix::libc::TCSANOW, saved);
            }
        }
        if self.orig_flags >= 0 {
            unsafe {
                nix::libc::fcntl(self.fd, nix::libc::F_SETFL, self.orig_flags);
            }
        }
    }
}

fn print_colored_boot_line(line: &str) {
    let lower = line.to_ascii_lowercase();
    if lower.contains("error") || lower.contains("failed") {
        println!("  \x1b[1;31m[FAILED]\x1b[0m \x1b[31m{}\x1b[0m", line);
    } else if lower.contains("started")
        || lower.contains("listening")
        || lower.contains("loaded")
        || lower.contains("entering")
    {
        println!("  \x1b[1;32m[  OK  ]\x1b[0m {}", line);
    } else {
        println!("  \x1b[1;36m[ INFO ]\x1b[0m \x1b[36m{}\x1b[0m", line);
    }
}

fn show_realtime_boot_logs() {
    print!("\x1b[2J\x1b[H");
    println!("\x1b[1;36m=== XD Linux Real-Time Boot Logs (ESC) ===\x1b[0m\n");

    if let Ok(out) = Command::new("dmesg").output() {
        let txt = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = txt.lines().collect();
        let start = lines.len().saturating_sub(15);
        for line in &lines[start..] {
            println!("  \x1b[90m{}\x1b[0m", line);
        }
        println!();
    }

    let boot_log = Path::new("/run/xd/boot.log");
    let boot_done = Path::new("/run/xd/boot.done");
    let mut offset: u64 = 0;
    let start = Instant::now();

    while start.elapsed() < Duration::from_secs(5) {
        if let Ok(f) = fs::File::open(boot_log) {
            let mut reader = BufReader::new(f);
            if reader.seek(SeekFrom::Start(offset)).is_ok() {
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line) {
                    if n == 0 {
                        break;
                    }
                    offset += n as u64;
                    print_colored_boot_line(line.trim_end());
                    line.clear();
                }
            }
        }
        let _ = std::io::stdout().flush();
        if boot_done.exists() && start.elapsed() >= Duration::from_millis(900) {
            break;
        }
        thread::sleep(Duration::from_millis(60));
    }

    println!("\n\x1b[1;32m[  OK  ]\x1b[0m Boot complete.");
    let _ = std::io::stdout().flush();
    thread::sleep(Duration::from_millis(600));
}

fn read_u32_le(r: &mut impl Read) -> Option<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

fn clear_fb(fb: &mut fs::File, vinfo: &FbVarScreenInfo, stride: usize, bpp: usize) {
    let row_bytes = vinfo.xres as usize * bpp;
    let mut bg_row = vec![0u8; row_bytes];
    for px in bg_row.chunks_exact_mut(bpp) {
        px[0] = 23; // B (#0d1117)
        px[1] = 17; // G
        px[2] = 13; // R
        if bpp == 4 {
            px[3] = 255;
        }
    }
    for row in 0..vinfo.yres as usize {
        let pos = row * stride;
        if fb.seek(SeekFrom::Start(pos as u64)).is_ok() {
            let _ = fb.write_all(&bg_row);
        }
    }
}

fn try_framebuffer_splash(fb_path: &str, splash_path: &str, term: &RawTerminal) -> (bool, bool) {
    if !Path::new(fb_path).exists() || !Path::new(splash_path).exists() {
        return (false, false);
    }

    let Ok(mut f) = fs::File::open(splash_path) else {
        return (false, false);
    };
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() || &magic != b"XDFB" {
        return (false, false);
    }

    let Some(w) = read_u32_le(&mut f) else { return (false, false) };
    let Some(h) = read_u32_le(&mut f) else { return (false, false) };
    let Some(frames) = read_u32_le(&mut f) else { return (false, false) };
    if w == 0 || h == 0 || frames == 0 {
        return (false, false);
    }

    let Ok(mut fb) = OpenOptions::new().read(true).write(true).open(fb_path) else {
        return (false, false);
    };

    let fd = fb.as_raw_fd();
    let mut vinfo: FbVarScreenInfo = unsafe { std::mem::zeroed() };
    let mut finfo: FbFixScreenInfo = unsafe { std::mem::zeroed() };
    unsafe {
        if nix::libc::ioctl(fd, FBIOGET_VSCREENINFO, &mut vinfo) < 0 {
            return (false, false);
        }
        if nix::libc::ioctl(fd, FBIOGET_FSCREENINFO, &mut finfo) < 0 {
            return (false, false);
        }
    }

    if vinfo.bits_per_pixel != 32 && vinfo.bits_per_pixel != 24 {
        return (false, false);
    }

    let bpp = (vinfo.bits_per_pixel / 8) as usize;
    let stride = if finfo.line_length > 0 {
        finfo.line_length as usize
    } else {
        vinfo.xres as usize * bpp
    };

    let x_off = (vinfo.xres.saturating_sub(w)) / 2;
    let y_off = (vinfo.yres.saturating_sub(h)) / 2;
    let frame_bytes = (w as usize) * (h as usize) * 4;

    let mut frame_buf = vec![0u8; frame_bytes];
    let mut all_frames: Vec<(u32, Vec<u8>)> = Vec::with_capacity(frames as usize);

    for _ in 0..frames {
        let Some(delay) = read_u32_le(&mut f) else { break };
        if f.read_exact(&mut frame_buf).is_err() {
            break;
        }
        all_frames.push((delay.max(30), frame_buf.clone()));
    }

    if all_frames.is_empty() {
        return (false, false);
    }

    // Clear console cursor/text and fill entire framebuffer with dark background
    print!("\x1b[2J\x1b[H\x1b[?25l");
    let _ = std::io::stdout().flush();
    clear_fb(&mut fb, &vinfo, stride, bpp);

    let loops = if all_frames.len() > 1 { 2 } else { 1 };
    for _ in 0..loops {
        for (delay_ms, pixels) in &all_frames {
            if term.esc_pressed() {
                print!("\x1b[?25h");
                return (true, true);
            }
            let draw_w = w.min(vinfo.xres.saturating_sub(x_off)) as usize;
            let draw_h = h.min(vinfo.yres.saturating_sub(y_off)) as usize;

            for row in 0..draw_h {
                let fb_pos = ((y_off as usize + row) * stride) + (x_off as usize * bpp);
                let src_pos = row * (w as usize) * 4;
                if fb.seek(SeekFrom::Start(fb_pos as u64)).is_ok() {
                    if bpp == 4 {
                        let _ = fb.write_all(&pixels[src_pos..src_pos + draw_w * 4]);
                    } else {
                        let mut line = Vec::with_capacity(draw_w * 3);
                        for col in 0..draw_w {
                            let p = src_pos + col * 4;
                            line.extend_from_slice(&pixels[p..p + 3]);
                        }
                        let _ = fb.write_all(&line);
                    }
                }
            }

            if all_frames.len() > 1 {
                let start = Instant::now();
                let wait = Duration::from_millis(*delay_ms as u64);
                while start.elapsed() < wait {
                    if term.esc_pressed() {
                        print!("\x1b[?25h");
                        return (true, true);
                    }
                    thread::sleep(Duration::from_millis(15));
                }
            }
        }
    }

    if all_frames.len() == 1 {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(1200) {
            if term.esc_pressed() {
                print!("\x1b[?25h");
                return (true, true);
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    print!("\x1b[?25h");
    (true, false)
}

fn main() {
    let term = RawTerminal::enter();
    let (fb_ok, esc) = try_framebuffer_splash("/dev/fb0", "/etc/xd/splash.fb", &term);

    if esc {
        drop(term);
        show_realtime_boot_logs();
        let _ = fs::write("/run/xd/splash.done", b"1\n");
        return;
    }

    if !fb_ok {
        if let Ok(ansi) = fs::read_to_string("/etc/xd/splash.ansi") {
            print!("\x1b[2J\x1b[H{}", ansi);
            let _ = std::io::stdout().flush();
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(1500) {
                if term.esc_pressed() {
                    drop(term);
                    show_realtime_boot_logs();
                    let _ = fs::write("/run/xd/splash.done", b"1\n");
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    let _ = fs::write("/run/xd/splash.done", b"1\n");
}
