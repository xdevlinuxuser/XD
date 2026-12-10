//! sv - control and manage services monitored by runsv(8), recoded in Rust.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::{Duration, Instant};

use xd_init::runit_proto::{RunState, SuperviseStatus};

fn resolve_service(arg: &str) -> PathBuf {
    let p = Path::new(arg);
    if p.is_absolute() || arg.contains('/') {
        return p.to_path_buf();
    }
    let svdir = env::var("SVDIR").unwrap_or_else(|_| "/var/service".to_string());
    PathBuf::from(svdir).join(arg)
}

fn supervise_path(svc: &Path) -> PathBuf {
    let sup = svc.join("supervise");
    if let Ok(target) = fs::read_link(&sup) {
        return target;
    }
    sup
}

fn read_status(svc: &Path) -> Option<SuperviseStatus> {
    let bytes = fs::read(supervise_path(svc).join("status")).ok()?;
    SuperviseStatus::from_bytes(&bytes)
}

fn send_ctrl(svc: &Path, byte: u8) -> Result<(), String> {
    let ctrl = supervise_path(svc).join("control");
    let mut f = OpenOptions::new()
        .write(true)
        .open(&ctrl)
        .map_err(|e| format!("unable to open {}: {}", ctrl.display(), e))?;
    f.write_all(&[byte])
        .map_err(|e| format!("write {}: {}", ctrl.display(), e))
}

fn print_status(svc: &Path) -> i32 {
    let name = svc.file_name().and_then(|s| s.to_str()).unwrap_or("?");
    let Some(st) = read_status(svc) else {
        println!("fail: {}: unable to read supervise/status", name);
        return 1;
    };
    let secs = st.timestamp_secs();
    match st.state {
        RunState::Run => {
            let paused = if st.paused { ", paused" } else { "" };
            let want = if st.want == b'd' { ", want down" } else { "" };
            println!("run: {}: (pid {}) {}s{}{}", name, st.pid, secs, paused, want);
            0
        }
        RunState::Finish => {
            println!("finish: {}: (pid {}) {}s", name, st.pid, secs);
            0
        }
        RunState::Down => {
            let want = if st.want == b'u' { ", want up" } else { "" };
            println!("down: {}: {}s, normally up{}", name, secs, want);
            0
        }
    }
}

fn wait_for(svc: &Path, want_up: bool, timeout_secs: u64) -> i32 {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(timeout_secs) {
        if let Some(st) = read_status(svc) {
            if want_up && st.state == RunState::Run && st.pid > 0 {
                return print_status(svc);
            }
            if !want_up && st.state == RunState::Down {
                return print_status(svc);
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    println!("timeout: {}:", svc.display());
    1
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("Usage: sv [-w sec] <command> <service...>");
        process::exit(100);
    }

    let mut wait_secs = 7u64;
    let mut idx = 0usize;
    if args[0] == "-w" && args.len() >= 4 {
        wait_secs = args[1].parse().unwrap_or(7);
        idx = 2;
    }

    let cmd = args[idx].as_str();
    let services = &args[idx + 1..];
    let mut exit_code = 0;

    for s in services {
        let svc = resolve_service(s);
        let rc = match cmd {
            "status" | "check" => print_status(&svc),
            "up" => send_ctrl(&svc, b'u').map(|_| 0).unwrap_or(1),
            "down" => send_ctrl(&svc, b'd').map(|_| 0).unwrap_or(1),
            "once" => send_ctrl(&svc, b'o').map(|_| 0).unwrap_or(1),
            "pause" => send_ctrl(&svc, b'p').map(|_| 0).unwrap_or(1),
            "cont" => send_ctrl(&svc, b'c').map(|_| 0).unwrap_or(1),
            "hup" => send_ctrl(&svc, b'h').map(|_| 0).unwrap_or(1),
            "alarm" => send_ctrl(&svc, b'a').map(|_| 0).unwrap_or(1),
            "interrupt" => send_ctrl(&svc, b'i').map(|_| 0).unwrap_or(1),
            "quit" => send_ctrl(&svc, b'q').map(|_| 0).unwrap_or(1),
            "1" => send_ctrl(&svc, b'1').map(|_| 0).unwrap_or(1),
            "2" => send_ctrl(&svc, b'2').map(|_| 0).unwrap_or(1),
            "term" => send_ctrl(&svc, b't').map(|_| 0).unwrap_or(1),
            "kill" => send_ctrl(&svc, b'k').map(|_| 0).unwrap_or(1),
            "exit" => send_ctrl(&svc, b'x').map(|_| 0).unwrap_or(1),
            "start" => {
                if let Err(e) = send_ctrl(&svc, b'u') {
                    eprintln!("sv: {}", e);
                    1
                } else {
                    wait_for(&svc, true, wait_secs)
                }
            }
            "stop" => {
                if let Err(e) = send_ctrl(&svc, b'd') {
                    eprintln!("sv: {}", e);
                    1
                } else {
                    wait_for(&svc, false, wait_secs)
                }
            }
            "force-stop" => {
                let _ = send_ctrl(&svc, b'd');
                let r = wait_for(&svc, false, wait_secs);
                if r != 0 {
                    let _ = send_ctrl(&svc, b'k');
                }
                r
            }
            "restart" | "force-restart" => {
                let _ = send_ctrl(&svc, b't');
                let _ = send_ctrl(&svc, b'u');
                wait_for(&svc, true, wait_secs)
            }
            "reload" | "force-reload" => {
                if let Err(e) = send_ctrl(&svc, b'h') {
                    eprintln!("sv: {}", e);
                    1
                } else {
                    print_status(&svc)
                }
            }
            other => {
                eprintln!("sv: unknown command '{}'", other);
                100
            }
        };
        if rc != 0 {
            exit_code = rc;
        }
    }

    process::exit(exit_code);
}
