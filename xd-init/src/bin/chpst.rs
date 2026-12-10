//! chpst - runit's process state wrapper recoded in Rust.

use std::env;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{self, Command};

use nix::unistd::{chroot, setgid, setuid, setsid, Gid, Uid};

fn parse_uid_gid(spec: &str) -> Option<(u32, Option<u32>)> {
    let (u, g) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };
    let uid = if let Ok(n) = u.parse::<u32>() {
        n
    } else {
        let passwd = fs::read_to_string("/etc/passwd").ok()?;
        passwd
            .lines()
            .find_map(|l| {
                let p: Vec<&str> = l.split(':').collect();
                if p.len() >= 3 && p[0] == u {
                    p[2].parse::<u32>().ok()
                } else {
                    None
                }
            })?
    };
    let gid = g.and_then(|gs| gs.parse::<u32>().ok());
    Some((uid, gid))
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0usize;
    let mut user_spec: Option<String> = None;
    let mut chdir_path: Option<String> = None;
    let mut chroot_path: Option<String> = None;
    let mut env_dir: Option<String> = None;
    let mut new_session = false;

    while i < args.len() {
        match args[i].as_str() {
            "-u" if i + 1 < args.len() => {
                user_spec = Some(args[i + 1].clone());
                i += 2;
            }
            "-C" if i + 1 < args.len() => {
                chdir_path = Some(args[i + 1].clone());
                i += 2;
            }
            "-/" if i + 1 < args.len() => {
                chroot_path = Some(args[i + 1].clone());
                i += 2;
            }
            "-e" if i + 1 < args.len() => {
                env_dir = Some(args[i + 1].clone());
                i += 2;
            }
            "-P" => {
                new_session = true;
                i += 1;
            }
            "--" => {
                i += 1;
                break;
            }
            a if a.starts_with('-') => {
                i += 1;
            }
            _ => break,
        }
    }

    if i >= args.len() {
        eprintln!("Usage: chpst [-P] [-u user[:gid]] [-C dir] [-/ root] [-e envdir] prog [args...]");
        process::exit(100);
    }

    if new_session {
        let _ = setsid();
    }
    if let Some(root) = chroot_path {
        if let Err(e) = chroot(Path::new(&root)) {
            eprintln!("chpst: chroot {}: {}", root, e);
            process::exit(111);
        }
        let _ = env::set_current_dir("/");
    }
    if let Some(dir) = chdir_path {
        if let Err(e) = env::set_current_dir(&dir) {
            eprintln!("chpst: chdir {}: {}", dir, e);
            process::exit(111);
        }
    }
    if let Some(edir) = env_dir {
        if let Ok(entries) = fs::read_dir(&edir) {
            for e in entries.flatten() {
                if let Some(k) = e.file_name().to_str() {
                    if let Ok(v) = fs::read_to_string(e.path()) {
                        env::set_var(k, v.lines().next().unwrap_or("").trim());
                    }
                }
            }
        }
    }
    if let Some(spec) = user_spec {
        if let Some((uid, gid)) = parse_uid_gid(&spec) {
            if let Some(g) = gid {
                let _ = setgid(Gid::from_raw(g));
            }
            let _ = setuid(Uid::from_raw(uid));
        } else {
            eprintln!("chpst: unknown user '{}'", spec);
            process::exit(111);
        }
    }

    let err = Command::new(&args[i]).args(&args[i + 1..]).exec();
    eprintln!("chpst: exec {}: {}", args[i], err);
    process::exit(111);
}
