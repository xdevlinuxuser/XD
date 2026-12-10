//! runit-init - signal PID 1 (runit) to halt/poweroff (0) or reboot (6).

use std::env;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::process;

use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;

fn touch_exec(path: &str) {
    let _ = fs::write(path, b"");
    let _ = fs::set_permissions(path, Permissions::from_mode(0o100));
}

fn main() {
    let arg = env::args().nth(1).unwrap_or_default();
    let _ = fs::create_dir_all("/run/runit");

    match arg.as_str() {
        "0" | "poweroff" | "halt" => {
            let _ = fs::remove_file("/run/runit/reboot");
            let _ = fs::remove_file("/etc/runit/reboot");
            touch_exec("/run/runit/stopit");
            let _ = signal::kill(Pid::from_raw(1), Signal::SIGCONT);
        }
        "6" | "reboot" => {
            touch_exec("/run/runit/reboot");
            touch_exec("/run/runit/stopit");
            let _ = signal::kill(Pid::from_raw(1), Signal::SIGCONT);
        }
        _ => {
            eprintln!("Usage: runit-init <0|6|poweroff|reboot>");
            process::exit(100);
        }
    }
}
