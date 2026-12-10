//! runsv - starts and monitors a service directory (and optional log/ service).

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use nix::sys::signal::{self, Signal};
use nix::sys::stat::Mode;
use nix::unistd::{self, Pid};

use xd_init::runit_proto::{RunState, SuperviseStatus};

static EXIT_NOW: AtomicBool = AtomicBool::new(false);

fn ensure_fifo(path: &Path) {
    if !path.exists() {
        let _ = unistd::mkfifo(path, Mode::from_bits_truncate(0o600));
    }
}

fn open_nonblock_rw(path: &Path) -> Option<fs::File> {
    OpenOptions::new().read(true).write(true).open(path).ok().map(|f| {
        let fd = f.as_raw_fd();
        unsafe {
            let flags = nix::libc::fcntl(fd, nix::libc::F_GETFL);
            nix::libc::fcntl(fd, nix::libc::F_SETFL, flags | nix::libc::O_NONBLOCK);
        }
        f
    })
}

fn supervise_dir_for(svc_dir: &Path) -> PathBuf {
    let sup = svc_dir.join("supervise");
    if let Ok(target) = fs::read_link(&sup) {
        if let Some(p) = target.parent() {
            let _ = fs::create_dir_all(p);
        }
        let _ = fs::create_dir_all(&target);
        return target;
    }
    let _ = fs::create_dir_all(&sup);
    sup
}

fn main() {
    let Some(dir_str) = env::args().nth(1) else {
        eprintln!("Usage: runsv <service-dir>");
        process::exit(100);
    };
    let svc_dir = PathBuf::from(&dir_str);
    if !svc_dir.is_dir() {
        eprintln!("runsv: {} is not a directory", svc_dir.display());
        process::exit(111);
    }

    unsafe {
        let _ = signal::signal(Signal::SIGTERM, signal::SigHandler::Handler(handle_term));
        let _ = signal::signal(Signal::SIGINT, signal::SigHandler::Handler(handle_term));
    }

    let sup_dir = supervise_dir_for(&svc_dir);
    let control_fifo = sup_dir.join("control");
    let ok_fifo = sup_dir.join("ok");
    ensure_fifo(&control_fifo);
    ensure_fifo(&ok_fifo);

    let mut ctrl_file = open_nonblock_rw(&control_fifo);
    let _ok_file = open_nonblock_rw(&ok_fifo);

    let down_file = svc_dir.join("down");
    let mut want = if down_file.exists() { b'd' } else { b'u' };
    let mut once = false;

    let mut status = SuperviseStatus {
        tai64n: SuperviseStatus::now_tai64n(),
        pid: 0,
        paused: false,
        want,
        got_term: false,
        state: RunState::Down,
    };
    status.write_to(&sup_dir);

    let mut child: Option<Child> = None;

    // Optional log/run service
    let log_dir = svc_dir.join("log");
    let has_logger = log_dir.join("run").exists();
    let log_file_path = sup_dir.join("service.log");

    loop {
        if EXIT_NOW.load(Ordering::SeqCst) {
            want = b'd';
            status.want = b'd';
            if let Some(ref c) = child {
                let _ = signal::kill(Pid::from_raw(c.id() as i32), Signal::SIGTERM);
                status.got_term = true;
                status.write_to(&sup_dir);
            }
        }

        // Poll control FIFO
        if let Some(ref mut cf) = ctrl_file {
            let mut buf = [0u8; 32];
            if let Ok(n) = cf.read(&mut buf) {
                for &b in &buf[..n] {
                    match b {
                        b'u' => {
                            want = b'u';
                            once = false;
                            status.want = b'u';
                            status.write_to(&sup_dir);
                        }
                        b'd' => {
                            want = b'd';
                            once = false;
                            status.want = b'd';
                            if let Some(ref c) = child {
                                let _ = signal::kill(Pid::from_raw(c.id() as i32), Signal::SIGTERM);
                                status.got_term = true;
                            }
                            status.write_to(&sup_dir);
                        }
                        b'o' => {
                            want = b'd';
                            once = true;
                            status.want = b'd';
                            status.write_to(&sup_dir);
                        }
                        b'p' => {
                            if let Some(ref c) = child {
                                let _ = signal::kill(Pid::from_raw(c.id() as i32), Signal::SIGSTOP);
                                status.paused = true;
                                status.write_to(&sup_dir);
                            }
                        }
                        b'c' => {
                            if let Some(ref c) = child {
                                let _ = signal::kill(Pid::from_raw(c.id() as i32), Signal::SIGCONT);
                                status.paused = false;
                                status.write_to(&sup_dir);
                            }
                        }
                        b'h' => send_sig(&child, Signal::SIGHUP),
                        b'a' => send_sig(&child, Signal::SIGALRM),
                        b'i' => send_sig(&child, Signal::SIGINT),
                        b'q' => send_sig(&child, Signal::SIGQUIT),
                        b'1' => send_sig(&child, Signal::SIGUSR1),
                        b'2' => send_sig(&child, Signal::SIGUSR2),
                        b't' => {
                            if let Some(ref c) = child {
                                let _ = signal::kill(Pid::from_raw(c.id() as i32), Signal::SIGTERM);
                                status.got_term = true;
                                status.write_to(&sup_dir);
                            }
                        }
                        b'k' => send_sig(&child, Signal::SIGKILL),
                        b'x' => {
                            EXIT_NOW.store(true, Ordering::SeqCst);
                            want = b'd';
                            if let Some(ref c) = child {
                                let _ = signal::kill(Pid::from_raw(c.id() as i32), Signal::SIGTERM);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        // Check running child
        if let Some(ref mut c) = child {
            if let Ok(Some(exit_status)) = c.try_wait() {
                let code = exit_status.code().unwrap_or(0);
                child = None;
                status.pid = 0;
                status.paused = false;
                status.got_term = false;
                status.state = RunState::Down;
                status.tai64n = SuperviseStatus::now_tai64n();
                status.write_to(&sup_dir);

                let finish_script = svc_dir.join("finish");
                if finish_script.exists() {
                    status.state = RunState::Finish;
                    status.write_to(&sup_dir);
                    let _ = Command::new(&finish_script)
                        .arg(code.to_string())
                        .arg("0")
                        .current_dir(&svc_dir)
                        .status();
                    status.state = RunState::Down;
                    status.write_to(&sup_dir);
                }

                if EXIT_NOW.load(Ordering::SeqCst) {
                    break;
                }
                thread::sleep(Duration::from_millis(500));
            }
        }

        if EXIT_NOW.load(Ordering::SeqCst) && child.is_none() {
            break;
        }

        // Start child if wanted and not running
        if child.is_none() && (want == b'u' || once) && !EXIT_NOW.load(Ordering::SeqCst) {
            once = false;
            let run_script = svc_dir.join("run");
            if run_script.exists() {
                if let Ok(meta) = fs::metadata(&run_script) {
                    let mut perms = meta.permissions();
                    if (perms.mode() & 0o111) == 0 {
                        perms.set_mode(perms.mode() | 0o755);
                        let _ = fs::set_permissions(&run_script, perms);
                    }
                }
                let mut cmd = Command::new(&run_script);
                cmd.current_dir(&svc_dir);

                let is_console = svc_dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| n.contains("getty") || n.contains("login"))
                    .unwrap_or(false);

                if is_console {
                    cmd.stdin(Stdio::inherit())
                        .stdout(Stdio::inherit())
                        .stderr(Stdio::inherit());
                } else if has_logger || !is_console {
                    if let Ok(lf) = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&log_file_path)
                    {
                        let lf2 = lf.try_clone().unwrap_or_else(|_| {
                            OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(&log_file_path)
                                .unwrap()
                        });
                        cmd.stdin(Stdio::null())
                            .stdout(Stdio::from(lf))
                            .stderr(Stdio::from(lf2));
                    }
                }

                if let Ok(c) = cmd.spawn() {
                    status.pid = c.id() as i32;
                    status.state = RunState::Run;
                    status.paused = false;
                    status.got_term = false;
                    status.tai64n = SuperviseStatus::now_tai64n();
                    status.write_to(&sup_dir);
                    child = Some(c);
                } else {
                    thread::sleep(Duration::from_secs(1));
                }
            }
        }

        thread::sleep(Duration::from_millis(80));
    }
}

fn send_sig(child: &Option<Child>, sig: Signal) {
    if let Some(ref c) = child {
        let _ = signal::kill(Pid::from_raw(c.id() as i32), sig);
    }
}

extern "C" fn handle_term(_: i32) {
    EXIT_NOW.store(true, Ordering::SeqCst);
}
