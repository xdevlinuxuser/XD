//! xd - a lightweight systemd-inspired Linux init system (PID 1) written in Rust.
//!
//! Features:
//!   * Unit files (/etc/xd/units/*.unit) with [Unit], [Service], [Install]
//!   * Dependency ordering (After= / Requires=) with cycle-safe topological sort
//!   * Process supervision with Restart=always|on-failure|no and RestartSec=
//!   * Per-service log capture (/run/xd/logs/<unit>.log)
//!   * Unix socket control plane (/run/xd/xd.sock) for `xdctl`
//!   * Backward compatibility with /etc/xd/rc, /etc/xd/services/onboot, /etc/xd/shutdown

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{self, SigmaskHow, Signal};
use nix::sys::wait::{self, WaitPidFlag, WaitStatus};
use nix::unistd::{self, Pid};

use xd_init::unit::{
    is_enabled, load_all_units, logs_dir, normalize_name, resolve_order, run_dir, set_enabled,
    sock_path, RestartPolicy, ServiceType, Unit,
};

const RC_SCRIPT: &str = "/etc/xd/rc";
const SHUTDOWN_SCRIPT: &str = "/etc/xd/shutdown";

static RUNNING: AtomicBool = AtomicBool::new(true);
static BOOT_LOG_BUF: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PowerAction {
    Halt,
    Reboot,
    PowerOff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitState {
    Inactive,
    Active,
    Failed,
}

impl UnitState {
    fn as_str(&self) -> &'static str {
        match self {
            UnitState::Inactive => "inactive",
            UnitState::Active => "active",
            UnitState::Failed => "failed",
        }
    }
}

struct RuntimeInfo {
    state: UnitState,
    pid: Option<i32>,
    started_at: Option<Instant>,
    restarts: u32,
    last_exit: Option<i32>,
    manual_stop: bool,
}

impl Default for RuntimeInfo {
    fn default() -> Self {
        Self {
            state: UnitState::Inactive,
            pid: None,
            started_at: None,
            restarts: 0,
            last_exit: None,
            manual_stop: false,
        }
    }
}

enum Event {
    Signal(Signal),
    Control {
        cmd: String,
        reply: Sender<String>,
    },
    RestartUnit(String),
}

struct Supervisor {
    units: BTreeMap<String, Unit>,
    runtime: BTreeMap<String, RuntimeInfo>,
    boot_time: Instant,
    power_action: PowerAction,
    tx: Sender<Event>,
}

impl Supervisor {
    fn new(tx: Sender<Event>) -> Self {
        Self {
            units: BTreeMap::new(),
            runtime: BTreeMap::new(),
            boot_time: Instant::now(),
            power_action: PowerAction::PowerOff,
            tx,
        }
    }

    fn reload_units(&mut self) {
        let loaded = load_all_units();
        for name in loaded.keys() {
            self.runtime.entry(name.clone()).or_default();
        }
        self.units = loaded;
        log(&format!("loaded {} unit(s)", self.units.len()));
    }

    fn start_enabled_units(&mut self) {
        let enabled: Vec<String> = self
            .units
            .keys()
            .filter(|name| is_enabled(name))
            .cloned()
            .collect();

        if enabled.is_empty() {
            log("no enabled units found");
            return;
        }

        let order = resolve_order(&enabled, &self.units);
        log(&format!("starting {} unit(s): {}", order.len(), order.join(", ")));
        for name in order {
            if let Err(e) = self.start_unit(&name) {
                log(&format!("error starting {}: {}", name, e));
            }
        }
        let _ = fs::write(run_dir().join("boot.done"), b"1\n");
    }

    fn resolve_unit_name(&self, query: &str) -> Result<String, String> {
        let norm = normalize_name(query);
        if self.units.contains_key(&norm) {
            return Ok(norm);
        }
        let matches: Vec<String> = self
            .units
            .keys()
            .filter(|k| k.starts_with(&norm))
            .cloned()
            .collect();
        match matches.len() {
            1 => Ok(matches[0].clone()),
            0 => Err(format!("unit '{}' not found", query)),
            _ => Err(format!(
                "ambiguous unit '{}', matches: {}",
                query,
                matches.join(", ")
            )),
        }
    }

    fn start_unit(&mut self, name: &str) -> Result<String, String> {
        let unit = self
            .units
            .get(name)
            .cloned()
            .ok_or_else(|| format!("unit '{}' not found", name))?;

        let rt = self.runtime.entry(name.to_string()).or_default();
        if rt.state == UnitState::Active {
            return Ok(format!("{} is already active (pid {})", name, rt.pid.unwrap_or(0)));
        }
        rt.manual_stop = false;

        // Start required dependencies first if not active
        for req in &unit.requires {
            if self.units.contains_key(req) {
                let req_active = self
                    .runtime
                    .get(req)
                    .map(|r| r.state == UnitState::Active)
                    .unwrap_or(false);
                if !req_active {
                    let _ = self.start_unit(req);
                }
            }
        }

        let is_interactive = is_interactive_unit(&unit);
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(&unit.exec_start);
        if let Some(wd) = &unit.working_dir {
            cmd.current_dir(wd);
        }
        for (k, v) in &unit.environment {
            cmd.env(k, v);
        }

        if is_interactive {
            cmd.stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
        } else {
            let _ = fs::create_dir_all(logs_dir());
            let log_file = logs_dir().join(format!("{}.log", unit.name));
            match OpenOptions::new().create(true).append(true).open(&log_file) {
                Ok(f) => {
                    let f_err = f.try_clone().unwrap_or_else(|_| {
                        OpenOptions::new().create(true).append(true).open(&log_file).unwrap()
                    });
                    cmd.stdin(Stdio::null())
                        .stdout(Stdio::from(f))
                        .stderr(Stdio::from(f_err));
                }
                Err(_) => {
                    cmd.stdin(Stdio::null())
                        .stdout(Stdio::inherit())
                        .stderr(Stdio::inherit());
                }
            }
        }

        match unit.service_type {
            ServiceType::Oneshot => {
                log(&format!("running oneshot unit {}", unit.name));
                match cmd.status() {
                    Ok(status) => {
                        let code = status.code().unwrap_or(1);
                        let rt = self.runtime.entry(name.to_string()).or_default();
                        rt.last_exit = Some(code);
                        rt.pid = None;
                        if status.success() {
                            rt.state = UnitState::Active;
                            rt.started_at = Some(Instant::now());
                            Ok(format!("started oneshot {}", name))
                        } else {
                            rt.state = UnitState::Failed;
                            Err(format!("oneshot {} exited with {}", name, code))
                        }
                    }
                    Err(e) => {
                        let rt = self.runtime.entry(name.to_string()).or_default();
                        rt.state = UnitState::Failed;
                        Err(format!("failed to run {}: {}", name, e))
                    }
                }
            }
            ServiceType::Simple => match cmd.spawn() {
                Ok(child) => {
                    let pid = child.id() as i32;
                    let rt = self.runtime.entry(name.to_string()).or_default();
                    rt.state = UnitState::Active;
                    rt.pid = Some(pid);
                    rt.started_at = Some(Instant::now());
                    log(&format!("started {} (pid {})", name, pid));
                    Ok(format!("started {} (pid {})", name, pid))
                }
                Err(e) => {
                    let rt = self.runtime.entry(name.to_string()).or_default();
                    rt.state = UnitState::Failed;
                    Err(format!("failed to start {}: {}", name, e))
                }
            },
        }
    }

    fn stop_unit(&mut self, name: &str) -> Result<String, String> {
        let unit = self
            .units
            .get(name)
            .cloned()
            .ok_or_else(|| format!("unit '{}' not found", name))?;

        let rt = self.runtime.entry(name.to_string()).or_default();
        rt.manual_stop = true;

        if rt.state != UnitState::Active {
            return Ok(format!("{} is already inactive", name));
        }

        if let Some(exec_stop) = &unit.exec_stop {
            let _ = Command::new("sh")
                .arg("-c")
                .arg(exec_stop)
                .stdin(Stdio::null())
                .status();
        }

        if let Some(pid) = rt.pid {
            let _ = signal::kill(Pid::from_raw(pid), Signal::SIGTERM);
        }

        rt.state = UnitState::Inactive;
        rt.pid = None;
        log(&format!("stopped {}", name));
        Ok(format!("stopped {}", name))
    }

    fn on_child_exit(&mut self, pid: i32, code: i32) {
        let mut exited_name: Option<String> = None;
        for (name, rt) in &mut self.runtime {
            if rt.pid == Some(pid) {
                rt.pid = None;
                rt.last_exit = Some(code);
                rt.state = if code == 0 {
                    UnitState::Inactive
                } else {
                    UnitState::Failed
                };
                exited_name = Some(name.clone());
                break;
            }
        }

        let Some(name) = exited_name else {
            return;
        };

        log(&format!("unit {} (pid {}) exited with {}", name, pid, code));

        if !RUNNING.load(Ordering::SeqCst) {
            return;
        }

        let manual = self
            .runtime
            .get(&name)
            .map(|r| r.manual_stop)
            .unwrap_or(false);
        if manual {
            return;
        }

        let Some(unit) = self.units.get(&name) else {
            return;
        };

        let should_restart = match unit.restart {
            RestartPolicy::Always => true,
            RestartPolicy::OnFailure => code != 0,
            RestartPolicy::No => false,
        };

        if should_restart {
            if let Some(rt) = self.runtime.get_mut(&name) {
                rt.restarts += 1;
            }
            let delay = unit.restart_sec;
            let tx = self.tx.clone();
            let uname = name.clone();
            thread::spawn(move || {
                if delay > 0 {
                    thread::sleep(Duration::from_secs(delay));
                }
                let _ = tx.send(Event::RestartUnit(uname));
            });
        }
    }

    fn handle_control(&mut self, raw_cmd: &str) -> String {
        let parts: Vec<&str> = raw_cmd.trim().split_whitespace().collect();
        if parts.is_empty() {
            return "ERR empty command".to_string();
        }
        let op = parts[0].to_ascii_uppercase();
        let arg1 = parts.get(1).copied();
        let arg2 = parts.get(2).copied();

        match op.as_str() {
            "STATUS" => {
                if let Some(q) = arg1 {
                    match self.resolve_unit_name(q) {
                        Ok(name) => format!("OK\n{}", self.format_unit_detail(&name)),
                        Err(e) => format!("ERR {}", e),
                    }
                } else {
                    format!("OK\n{}", self.format_status_table())
                }
            }
            "LIST" => format!("OK\n{}", self.format_status_table()),
            "START" => match arg1 {
                Some(q) => match self.resolve_unit_name(q) {
                    Ok(name) => match self.start_unit(&name) {
                        Ok(msg) => format!("OK\n{}", msg),
                        Err(e) => format!("ERR {}", e),
                    },
                    Err(e) => format!("ERR {}", e),
                },
                None => "ERR usage: start <unit>".to_string(),
            },
            "STOP" => match arg1 {
                Some(q) => match self.resolve_unit_name(q) {
                    Ok(name) => match self.stop_unit(&name) {
                        Ok(msg) => format!("OK\n{}", msg),
                        Err(e) => format!("ERR {}", e),
                    },
                    Err(e) => format!("ERR {}", e),
                },
                None => "ERR usage: stop <unit>".to_string(),
            },
            "RESTART" => match arg1 {
                Some(q) => match self.resolve_unit_name(q) {
                    Ok(name) => {
                        let _ = self.stop_unit(&name);
                        thread::sleep(Duration::from_millis(100));
                        match self.start_unit(&name) {
                            Ok(msg) => format!("OK\nrestarted: {}", msg),
                            Err(e) => format!("ERR {}", e),
                        }
                    }
                    Err(e) => format!("ERR {}", e),
                },
                None => "ERR usage: restart <unit>".to_string(),
            },
            "ENABLE" => match arg1 {
                Some(q) => match self.resolve_unit_name(q) {
                    Ok(name) => match set_enabled(&name, true) {
                        Ok(()) => format!("OK\nenabled {}", name),
                        Err(e) => format!("ERR {}", e),
                    },
                    Err(e) => format!("ERR {}", e),
                },
                None => "ERR usage: enable <unit>".to_string(),
            },
            "DISABLE" => match arg1 {
                Some(q) => match self.resolve_unit_name(q) {
                    Ok(name) => match set_enabled(&name, false) {
                        Ok(()) => format!("OK\ndisabled {}", name),
                        Err(e) => format!("ERR {}", e),
                    },
                    Err(e) => format!("ERR {}", e),
                },
                None => "ERR usage: disable <unit>".to_string(),
            },
            "RELOAD" => {
                self.reload_units();
                format!("OK\nreloaded {} unit(s)", self.units.len())
            }
            "TREE" => format!("OK\n{}", self.format_tree()),
            "BOOTLOG" => {
                let n: usize = arg1.and_then(|s| s.parse().ok()).unwrap_or(50);
                let path = run_dir().join("boot.log");
                let out = fs::read_to_string(&path)
                    .map(|c| {
                        let lines: Vec<&str> = c.lines().collect();
                        let start = lines.len().saturating_sub(n);
                        let mut s = lines[start..].join("\n");
                        if !s.is_empty() {
                            s.push('\n');
                        }
                        s
                    })
                    .unwrap_or_default();
                format!("OK\n{}", out)
            }
            "LOGS" => match arg1 {
                Some(q) => match self.resolve_unit_name(q) {
                    Ok(name) => {
                        let n: usize = arg2.and_then(|s| s.parse().ok()).unwrap_or(30);
                        format!("OK\n{}", read_tail_logs(&name, n))
                    }
                    Err(e) => format!("ERR {}", e),
                },
                None => "ERR usage: logs <unit> [lines]".to_string(),
            },
            "POWER" => {
                let action = match arg1.unwrap_or("poweroff") {
                    "reboot" => PowerAction::Reboot,
                    "halt" => PowerAction::Halt,
                    _ => PowerAction::PowerOff,
                };
                self.power_action = action;
                RUNNING.store(false, Ordering::SeqCst);
                format!("OK\ninitiating {:?}", action)
            }
            _ => format!("ERR unknown command '{}'", op),
        }
    }

    fn format_status_table(&self) -> String {
        let up = self.boot_time.elapsed().as_secs();
        let active_count = self
            .runtime
            .values()
            .filter(|r| r.state == UnitState::Active)
            .count();
        let failed_count = self
            .runtime
            .values()
            .filter(|r| r.state == UnitState::Failed)
            .count();

        let mut out = format!(
            "xd-init  uptime: {}s  units: {} total, {} active, {} failed\n\n",
            up,
            self.units.len(),
            active_count,
            failed_count
        );
        out.push_str(&format!(
            "{:<18} {:<10} {:<8} {:<8} {}\n",
            "UNIT", "STATE", "ENABLED", "PID", "DESCRIPTION"
        ));
        out.push_str(&"-".repeat(72));
        out.push('\n');

        for (name, unit) in &self.units {
            let rt = self.runtime.get(name);
            let state = rt.map(|r| r.state).unwrap_or(UnitState::Inactive);
            let dot = match state {
                UnitState::Active => "●",
                UnitState::Failed => "×",
                UnitState::Inactive => "○",
            };
            let enabled = if is_enabled(name) { "yes" } else { "no" };
            let pid_str = rt
                .and_then(|r| r.pid)
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string());
            out.push_str(&format!(
                "{} {:<16} {:<10} {:<8} {:<8} {}\n",
                dot,
                name,
                state.as_str(),
                enabled,
                pid_str,
                unit.description
            ));
        }
        out
    }

    fn format_unit_detail(&self, name: &str) -> String {
        let unit = &self.units[name];
        let rt = self.runtime.get(name);
        let state = rt.map(|r| r.state).unwrap_or(UnitState::Inactive);
        let enabled = if is_enabled(name) { "enabled" } else { "disabled" };
        let pid_str = rt
            .and_then(|r| r.pid)
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string());
        let uptime_str = rt
            .and_then(|r| r.started_at)
            .filter(|_| state == UnitState::Active)
            .map(|t| format!("{}s", t.elapsed().as_secs()))
            .unwrap_or_else(|| "-".to_string());
        let restarts = rt.map(|r| r.restarts).unwrap_or(0);

        let mut out = format!(
            "● {} - {}\n  Loaded: {} ({})\n  Active: {} (pid: {}, uptime: {}, restarts: {})\n  ExecStart: {}\n",
            unit.name,
            unit.description,
            unit.path.display(),
            enabled,
            state.as_str(),
            pid_str,
            uptime_str,
            restarts,
            unit.exec_start
        );
        if !unit.after.is_empty() {
            out.push_str(&format!("  After: {}\n", unit.after.join(", ")));
        }
        let logs = read_tail_logs(name, 8);
        if !logs.is_empty() {
            out.push_str("\nRecent Logs:\n");
            out.push_str(&logs);
        }
        out
    }

    fn format_tree(&self) -> String {
        let mut out = String::from("default.target\n");
        let names: Vec<String> = self.units.keys().cloned().collect();
        let order = resolve_order(&names, &self.units);
        for (i, name) in order.iter().enumerate() {
            let branch = if i + 1 == order.len() { "└─" } else { "├─" };
            let state = self
                .runtime
                .get(name)
                .map(|r| r.state.as_str())
                .unwrap_or("inactive");
            let deps = self
                .units
                .get(name)
                .map(|u| u.after.join(", "))
                .unwrap_or_default();
            if deps.is_empty() {
                out.push_str(&format!("{} {} [{}]\n", branch, name, state));
            } else {
                out.push_str(&format!("{} {} [{}] (after: {})\n", branch, name, state, deps));
            }
        }
        out
    }

    fn stop_all_services(&mut self) {
        let active: Vec<String> = self
            .runtime
            .iter()
            .filter(|(_, r)| r.state == UnitState::Active)
            .map(|(n, _)| n.clone())
            .collect();
        for name in active.into_iter().rev() {
            let _ = self.stop_unit(&name);
        }
    }
}

fn is_interactive_unit(unit: &Unit) -> bool {
    unit.name == "getty"
        || unit.name.starts_with("tty")
        || unit.exec_start.contains("/dev/console")
        || unit.exec_start.contains("getty")
}

fn read_tail_logs(name: &str, lines: usize) -> String {
    let path = logs_dir().join(format!("{}.log", name));
    let Ok(content) = fs::read_to_string(&path) else {
        return String::new();
    };
    let all: Vec<&str> = content.lines().collect();
    let start = all.len().saturating_sub(lines);
    let mut out = all[start..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

fn main() -> ! {
    let is_pid1 = unistd::getpid() == Pid::from_raw(1);
    if !is_pid1 && env::var("XD_TEST").is_err() {
        eprintln!("xd: not running as PID 1. Use `xdctl` to control xd, or XD_TEST=1 to test.");
        std::process::exit(2);
    }

    log("xd init starting");

    // ---- Signal setup ------------------------------------------------------
    let (tx, rx) = mpsc::channel::<Event>();
    {
        let sig_tx = tx.clone();
        thread::spawn(move || {
            let mut sigset = signal::SigSet::empty();
            sigset.add(Signal::SIGCHLD);
            sigset.add(Signal::SIGTERM);
            sigset.add(Signal::SIGINT);
            sigset.add(Signal::SIGUSR1);
            sigset.add(Signal::SIGUSR2);
            let _ = signal::sigprocmask(SigmaskHow::SIG_BLOCK, Some(&sigset), None);
            while let Ok(sig) = sigset.wait() {
                if sig_tx.send(Event::Signal(sig)).is_err() {
                    break;
                }
            }
        });
    }

    let mut main_set = signal::SigSet::empty();
    main_set.add(Signal::SIGCHLD);
    main_set.add(Signal::SIGTERM);
    main_set.add(Signal::SIGINT);
    main_set.add(Signal::SIGUSR1);
    main_set.add(Signal::SIGUSR2);
    let _ = signal::sigprocmask(SigmaskHow::SIG_BLOCK, Some(&main_set), None);

    // ---- Phase 1: mount essential virtual filesystems & run /etc/xd/rc ---
    if is_pid1 {
        mount_early_fs();
        let _ = fs::create_dir_all(run_dir());
        flush_boot_log_buf();
    }
    if is_pid1 || env::var("XD_SKIP_RC").is_err() {
        run_rc(RC_SCRIPT);
    }

    // ---- Phase 2: start control socket listener ----------------------------
    let _ = fs::create_dir_all(run_dir());
    let _ = fs::create_dir_all(logs_dir());
    flush_boot_log_buf();
    let sp = sock_path();
    let _ = fs::remove_file(&sp);
    if let Ok(listener) = UnixListener::bind(&sp) {
        let sock_tx = tx.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() {
                    let (rtx, rrx) = mpsc::channel::<String>();
                    if sock_tx
                        .send(Event::Control {
                            cmd: line,
                            reply: rtx,
                        })
                        .is_ok()
                    {
                        if let Ok(resp) = rrx.recv_timeout(Duration::from_secs(5)) {
                            let mut w = &stream;
                            let _ = w.write_all(resp.as_bytes());
                        }
                    }
                }
            }
        });
        log(&format!("listening on {}", sp.display()));
    } else {
        log(&format!("warning: failed to bind {}", sp.display()));
    }

    // ---- Phase 3: load & start units ---------------------------------------
    let mut sup = Supervisor::new(tx.clone());
    sup.reload_units();
    sup.start_enabled_units();

    log("xd init: entering main event loop");

    // ---- Phase 4: main event loop ------------------------------------------
    while RUNNING.load(Ordering::SeqCst) {
        match rx.recv() {
            Ok(Event::Signal(sig)) => match sig {
                Signal::SIGCHLD => reap_children(&mut sup),
                Signal::SIGTERM => {
                    log("received SIGTERM: halting");
                    sup.power_action = PowerAction::Halt;
                    RUNNING.store(false, Ordering::SeqCst);
                }
                Signal::SIGINT => {
                    log("received SIGINT: rebooting");
                    sup.power_action = PowerAction::Reboot;
                    RUNNING.store(false, Ordering::SeqCst);
                }
                Signal::SIGUSR1 => {
                    log("received SIGUSR1: reloading units");
                    sup.reload_units();
                    sup.start_enabled_units();
                }
                Signal::SIGUSR2 => {}
                _ => {}
            },
            Ok(Event::Control { cmd, reply }) => {
                let resp = sup.handle_control(&cmd);
                let _ = reply.send(resp);
            }
            Ok(Event::RestartUnit(name)) => {
                if RUNNING.load(Ordering::SeqCst) {
                    let manual = sup
                        .runtime
                        .get(&name)
                        .map(|r| r.manual_stop)
                        .unwrap_or(false);
                    if !manual {
                        log(&format!("restarting unit {}", name));
                        let _ = sup.start_unit(&name);
                    }
                }
            }
            Err(_) => break,
        }
    }

    // ---- Phase 5: clean shutdown -------------------------------------------
    sup.stop_all_services();
    shutdown(sup.power_action, is_pid1);
    std::process::exit(0);
}

fn reap_children(sup: &mut Supervisor) {
    loop {
        match wait::waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(pid, status)) => {
                sup.on_child_exit(pid.as_raw(), status);
            }
            Ok(WaitStatus::Signaled(pid, sig, _)) => {
                sup.on_child_exit(pid.as_raw(), 128 + sig as i32);
            }
            Ok(WaitStatus::StillAlive) => break,
            Ok(_) => {}
            Err(nix::errno::Errno::ECHILD) => break,
            Err(_) => break,
        }
    }
}

fn flush_boot_log_buf() {
    let path = run_dir().join("boot.log");
    if let Ok(mut buf) = BOOT_LOG_BUF.lock() {
        if !buf.is_empty() {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
                for line in buf.drain(..) {
                    let _ = f.write_all(line.as_bytes());
                }
            }
        }
    }
}

fn log(msg: &str) {
    let line = format!("xd: {}\n", msg);
    let boot_log = run_dir().join("boot.log");
    if run_dir().exists() {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&boot_log) {
            let _ = f.write_all(line.as_bytes());
        }
    } else if let Ok(mut buf) = BOOT_LOG_BUF.lock() {
        buf.push(line.clone());
    }
    if env::var("XD_VERBOSE").is_ok() {
        if std::io::stderr().write_all(line.as_bytes()).is_err()
            && Path::new("/dev/console").exists()
        {
            let _ = fs::write("/dev/console", line.as_bytes());
        }
    }
}

fn mount_early_fs() {
    use std::ffi::CString;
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
                nix::libc::mount(
                    s.as_ptr(),
                    t.as_ptr(),
                    f.as_ptr(),
                    0,
                    std::ptr::null(),
                );
            }
        }
    }
}

fn run_rc(path: &str) {
    if !Path::new(path).exists() {
        return;
    }
    log(&format!("running {}", path));
    let _ = Command::new("/bin/sh")
        .arg(path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status();
}

fn shutdown(action: PowerAction, is_pid1: bool) {
    log("xd init: shutting down");
    if Path::new(SHUTDOWN_SCRIPT).exists() {
        let _ = Command::new("sh")
            .arg(SHUTDOWN_SCRIPT)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status();
    }

    if !is_pid1 {
        log("test mode shutdown complete");
        std::process::exit(0);
    }

    unsafe {
        nix::libc::sync();
        match action {
            PowerAction::Reboot => {
                nix::libc::reboot(nix::libc::LINUX_REBOOT_CMD_RESTART);
            }
            PowerAction::PowerOff => {
                nix::libc::reboot(nix::libc::LINUX_REBOOT_CMD_POWER_OFF);
            }
            PowerAction::Halt => {
                nix::libc::reboot(nix::libc::LINUX_REBOOT_CMD_HALT);
            }
        }
    }

    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}
