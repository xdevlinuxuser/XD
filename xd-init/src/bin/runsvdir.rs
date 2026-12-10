//! runsvdir - starts and monitors a collection of runsv(8) processes.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use nix::sys::signal::{self, Signal};
use nix::unistd::{self, Pid};

static EXIT_FLAG: AtomicBool = AtomicBool::new(false);

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut use_setsid = false;
    let mut dir_arg: Option<String> = None;

    for a in &args {
        if a == "-P" {
            use_setsid = true;
        } else if dir_arg.is_none() {
            dir_arg = Some(a.clone());
        }
    }

    let Some(dir_str) = dir_arg else {
        eprintln!("Usage: runsvdir [-P] <dir>");
        process::exit(100);
    };
    let svc_dir = PathBuf::from(dir_str);

    // Handle SIGTERM / SIGHUP gracefully
    unsafe {
        let _ = signal::signal(Signal::SIGTERM, signal::SigHandler::Handler(handle_term));
        let _ = signal::signal(Signal::SIGHUP, signal::SigHandler::Handler(handle_term));
    }

    let mut children: HashMap<String, Child> = HashMap::new();

    while !EXIT_FLAG.load(Ordering::SeqCst) {
        // Reap any exited runsv children
        let mut exited = Vec::new();
        for (name, child) in &mut children {
            if let Ok(Some(_)) = child.try_wait() {
                exited.push(name.clone());
            }
        }
        for name in exited {
            children.remove(&name);
        }

        // Scan service directory
        let mut active_names = Vec::new();
        if let Ok(entries) = fs::read_dir(&svc_dir) {
            for entry in entries.flatten() {
                let fname = entry.file_name().to_string_lossy().to_string();
                if fname.starts_with('.') {
                    continue;
                }
                let p = entry.path();
                if p.is_dir() {
                    active_names.push((fname, p));
                }
            }
        }

        // Stop removed services
        let to_remove: Vec<String> = children
            .keys()
            .filter(|k| !active_names.iter().any(|(n, _)| n == *k))
            .cloned()
            .collect();
        for name in to_remove {
            if let Some(mut c) = children.remove(&name) {
                let _ = signal::kill(Pid::from_raw(c.id() as i32), Signal::SIGTERM);
                let _ = c.wait();
            }
        }

        // Start new services
        for (name, path) in active_names {
            if !children.contains_key(&name) && Path::new(&path).join("run").exists() {
                let mut cmd = Command::new("/sbin/runsv");
                cmd.arg(&path);
                if use_setsid {
                    unsafe {
                        cmd.pre_exec(|| {
                            let _ = unistd::setsid();
                            Ok(())
                        });
                    }
                }
                if let Ok(child) = cmd.spawn() {
                    children.insert(name, child);
                }
            }
        }

        for _ in 0..20 {
            if EXIT_FLAG.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    // Shutdown: terminate all runsv children
    for (_, mut c) in children {
        let _ = signal::kill(Pid::from_raw(c.id() as i32), Signal::SIGTERM);
        let _ = c.wait();
    }
}

extern "C" fn handle_term(_: i32) {
    EXIT_FLAG.store(true, Ordering::SeqCst);
}
