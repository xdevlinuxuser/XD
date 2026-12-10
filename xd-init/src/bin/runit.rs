//! runit - PID 1 init recoded in Rust (3-stage boot: /etc/runit/1, 2, 3).

use std::env;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use nix::sys::signal::{self, SigmaskHow, Signal};
use nix::sys::wait::{self, WaitPidFlag, WaitStatus};
use nix::unistd::{self, Pid};

const STAGE1: &str = "/etc/runit/1";
const STAGE2: &str = "/etc/runit/2";
const STAGE3: &str = "/etc/runit/3";
const CTRLCADEL: &str = "/etc/runit/ctrlaltdel";

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

fn boot_log(msg: &str) {
    let _ = fs::create_dir_all("/run/xd");
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open("/run/xd/boot.log")
    {
        let _ = writeln!(f, "{}", msg);
    }
}

fn mount_early_fs() {
    let mounts = [
        ("proc", "/proc", "proc"),
        ("sysfs", "/sys", "sysfs"),
        ("devtmpfs", "/dev", "devtmpfs"),
        ("tmpfs", "/run", "tmpfs"),
        ("tmpfs", "/tmp", "tmpfs"),
    ];
    for (src, target, fstype) in mounts {
        let _ = fs::create_dir_all(target);
        if let (Ok(s), Ok(t), Ok(f)) = (
            CString::new(src),
            CString::new(target),
            CString::new(fstype),
        ) {
            unsafe {
                nix::libc::mount(s.as_ptr(), t.as_ptr(), f.as_ptr(), 0, std::ptr::null());
            }
        }
    }
    let _ = fs::create_dir_all("/run/runit");
    let _ = fs::create_dir_all("/run/xd");
    boot_log("Mounted /proc, /sys, /dev, /run, /tmp.");
}

fn is_exec(path: &str) -> bool {
    fs::metadata(path)
        .map(|m| (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn check_stopit() -> bool {
    is_exec("/run/runit/stopit") || is_exec("/etc/runit/stopit")
}

fn check_reboot() -> bool {
    is_exec("/run/runit/reboot") || is_exec("/etc/runit/reboot")
}

fn run_stage_wait(script: &str, name: &str) {
    if !Path::new(script).exists() {
        return;
    }
    boot_log(&format!("Starting runit {} ({})...", name, script));
    match Command::new("/bin/sh")
        .arg(script)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
    {
        Ok(s) if s.success() => boot_log(&format!("Started runit {} ({}).", name, script)),
        Ok(s) => boot_log(&format!("Failed runit {} (exit {:?}).", name, s.code())),
        Err(e) => boot_log(&format!("Error running {}: {}", script, e)),
    }
}

fn main() -> ! {
    let is_pid1 = unistd::getpid() == Pid::from_raw(1);
    if !is_pid1 && env::var("RUNIT_TEST").is_err() {
        eprintln!("runit: must be run as PID 1 (use `runit-init` to signal PID 1).");
        std::process::exit(111);
    }

    if is_pid1 {
        mount_early_fs();
    }

    let mut sigset = signal::SigSet::empty();
    sigset.add(Signal::SIGCHLD);
    sigset.add(Signal::SIGCONT);
    sigset.add(Signal::SIGINT);
    sigset.add(Signal::SIGTERM);
    let _ = signal::sigprocmask(SigmaskHow::SIG_BLOCK, Some(&sigset), None);

    // ---- Stage 1: system initialization & splash ---------------------------
    run_stage_wait(STAGE1, "stage 1");

    // ---- Stage 2: service supervision (runsvdir) ---------------------------
    boot_log("Starting runit stage 2 (runsvdir)...");
    let mut stage2_pid: Option<i32> = None;
    if Path::new(STAGE2).exists() {
        if let Ok(child) = Command::new("/bin/sh")
            .arg(STAGE2)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
        {
            stage2_pid = Some(child.id() as i32);
            boot_log(&format!("Started runsvdir stage 2 (pid {}).", child.id()));
        }
    }
    let _ = fs::write("/run/xd/boot.done", b"1\n");

    // ---- Main PID 1 loop ---------------------------------------------------
    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        if let Ok(sig) = sigset.wait() {
            match sig {
                Signal::SIGCHLD => {
                    loop {
                        match wait::waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
                            Ok(WaitStatus::Exited(pid, _))
                            | Ok(WaitStatus::Signaled(pid, _, _)) => {
                                if Some(pid.as_raw()) == stage2_pid && !STOP_REQUESTED.load(Ordering::SeqCst) {
                                    // Restart stage 2 if it exited unexpectedly
                                    if let Ok(child) = Command::new("/bin/sh").arg(STAGE2).spawn() {
                                        stage2_pid = Some(child.id() as i32);
                                    }
                                }
                            }
                            Ok(WaitStatus::StillAlive) | Err(_) => break,
                            _ => {}
                        }
                    }
                }
                Signal::SIGCONT => {
                    if check_stopit() {
                        STOP_REQUESTED.store(true, Ordering::SeqCst);
                    }
                }
                Signal::SIGINT => {
                    if Path::new(CTRLCADEL).exists() {
                        run_stage_wait(CTRLCADEL, "ctrlaltdel");
                    }
                    if check_stopit() {
                        STOP_REQUESTED.store(true, Ordering::SeqCst);
                    }
                }
                Signal::SIGTERM => {
                    STOP_REQUESTED.store(true, Ordering::SeqCst);
                }
                _ => {}
            }
        }
    }

    // ---- Stage 3: clean shutdown -------------------------------------------
    if let Some(pid) = stage2_pid {
        let _ = signal::kill(Pid::from_raw(pid), Signal::SIGTERM);
        thread::sleep(Duration::from_millis(200));
    }
    run_stage_wait(STAGE3, "stage 3");

    if !is_pid1 {
        std::process::exit(0);
    }

    let do_reboot = check_reboot();
    unsafe {
        nix::libc::sync();
        if do_reboot {
            nix::libc::reboot(nix::libc::LINUX_REBOOT_CMD_RESTART);
        } else {
            nix::libc::reboot(nix::libc::LINUX_REBOOT_CMD_POWER_OFF);
        }
    }

    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}
