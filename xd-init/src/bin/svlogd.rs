//! svlogd - runit's service logging daemon recoded in Rust.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

fn timestamp_prefix() -> String {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("[{}.{:06}] ", d.as_secs(), d.subsec_micros())
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut timestamp = false;
    let mut dirs = Vec::new();

    for a in args {
        if a == "-t" || a == "-tt" || a == "-ttt" {
            timestamp = true;
        } else if !a.starts_with('-') {
            dirs.push(PathBuf::from(a));
        }
    }

    if dirs.is_empty() {
        eprintln!("Usage: svlogd [-tt] <log-dir...>");
        process::exit(100);
    }

    let max_size: u64 = 1_000_000;
    for d in &dirs {
        let _ = fs::create_dir_all(d);
    }

    let stdin = io::stdin();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let out = if timestamp {
            format!("{}{}\n", timestamp_prefix(), line)
        } else {
            format!("{}\n", line)
        };

        for d in &dirs {
            let cur = d.join("current");
            if let Ok(meta) = fs::metadata(&cur) {
                if meta.len() > max_size {
                    let rot = d.join(format!(
                        "@{}.s",
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs()
                    ));
                    let _ = fs::rename(&cur, rot);
                }
            }
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&cur) {
                let _ = f.write_all(out.as_bytes());
            }
        }
    }
}
