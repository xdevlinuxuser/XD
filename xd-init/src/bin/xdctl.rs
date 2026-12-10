//! xdctl - systemd-style control CLI for xd (runit by xdev).
//!
//! Controls runit's /var/service/* and /etc/sv/* directly with systemd-like
//! commands (`status`, `start`, `stop`, `restart`, `enable`, `disable`, `logs`,
//! `bootlog`, `list-units`, `poweroff`, `reboot`).

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io::IsTerminal;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

use xd_init::runit_proto::{RunState, SuperviseStatus};

const SV_AVAIL: &str = "/etc/sv";
const SV_ACTIVE: &str = "/var/service";

const COMMANDS: &[&str] = &[
    "status",
    "list",
    "list-units",
    "start",
    "stop",
    "restart",
    "reload",
    "enable",
    "disable",
    "logs",
    "journal",
    "bootlog",
    "is-active",
    "is-enabled",
    "poweroff",
    "reboot",
    "halt",
    "help",
];

fn normalize_unit(raw: &str) -> String {
    let s = raw.trim();
    s.strip_suffix(".service")
        .or_else(|| s.strip_suffix(".unit"))
        .unwrap_or(s)
        .to_string()
}

fn discover_services() -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    for dir in [SV_AVAIL, SV_ACTIVE] {
        if let Ok(entries) = fs::read_dir(dir) {
            for e in entries.flatten() {
                if let Some(name) = e.file_name().to_str() {
                    if !name.starts_with('.') && e.path().is_dir() {
                        set.insert(name.to_string());
                    }
                }
            }
        }
    }
    set
}

fn resolve_service(query: &str) -> Result<String, String> {
    let norm = normalize_unit(query);
    let all = discover_services();
    if all.contains(&norm) {
        return Ok(norm);
    }
    let matches: Vec<String> = all.into_iter().filter(|n| n.starts_with(&norm)).collect();
    match matches.len() {
        1 => Ok(matches[0].clone()),
        0 => Err(format!("Unit {}.service could not be found.", norm)),
        _ => Err(format!("Ambiguous unit '{}': {}", norm, matches.join(", "))),
    }
}

fn supervise_dir(name: &str) -> PathBuf {
    let sup = Path::new(SV_ACTIVE).join(name).join("supervise");
    if let Ok(t) = fs::read_link(&sup) {
        return t;
    }
    sup
}

fn read_status(name: &str) -> Option<SuperviseStatus> {
    let bytes = fs::read(supervise_dir(name).join("status")).ok()?;
    SuperviseStatus::from_bytes(&bytes)
}

fn is_enabled(name: &str) -> bool {
    Path::new(SV_ACTIVE).join(name).exists()
}

fn use_color() -> bool {
    std::io::stdout().is_terminal() && env::var("NO_COLOR").is_err()
}

fn dot(state: Option<&SuperviseStatus>) -> &'static str {
    let c = use_color();
    match state.map(|s| s.state) {
        Some(RunState::Run) => {
            if c { "\x1b[32m●\x1b[0m" } else { "●" }
        }
        Some(RunState::Finish) => {
            if c { "\x1b[33m●\x1b[0m" } else { "●" }
        }
        _ => {
            if c { "\x1b[90m○\x1b[0m" } else { "○" }
        }
    }
}

fn cmd_list() {
    let all = discover_services();
    println!(
        "  {:<24} {:<10} {:<10} {:<8} {}",
        "UNIT", "LOAD", "ACTIVE", "PID", "SUB"
    );
    for name in &all {
        let enabled = is_enabled(name);
        let st = read_status(name);
        let (active, sub, pid) = match st.as_ref() {
            Some(s) if s.state == RunState::Run => (
                "active",
                if s.paused { "paused" } else { "running" },
                s.pid.to_string(),
            ),
            Some(s) if s.state == RunState::Finish => ("deactivating", "finish", s.pid.to_string()),
            _ => ("inactive", "dead", "-".to_string()),
        };
        let load = if enabled { "loaded" } else { "disabled" };
        println!(
            "{} {:<24} {:<10} {:<10} {:<8} {}",
            dot(st.as_ref()),
            format!("{}.service", name),
            load,
            active,
            pid,
            sub
        );
    }
    println!("\n{} loaded units listed. (xd by xdev)", all.len());
}

fn cmd_status_one(name: &str) {
    let enabled = if is_enabled(name) { "enabled" } else { "disabled" };
    let st = read_status(name);
    let unit_path = Path::new(SV_AVAIL).join(name);
    let (active_str, pid_str, uptime_str) = match st.as_ref() {
        Some(s) if s.state == RunState::Run => (
            "active (running)".to_string(),
            s.pid.to_string(),
            format!("{}s", s.timestamp_secs()),
        ),
        Some(s) if s.state == RunState::Finish => (
            "deactivating (finish)".to_string(),
            s.pid.to_string(),
            format!("{}s", s.timestamp_secs()),
        ),
        Some(s) => (
            "inactive (dead)".to_string(),
            "-".to_string(),
            format!("{}s ago", s.timestamp_secs()),
        ),
        None => ("inactive (dead)".to_string(), "-".to_string(), "-".to_string()),
    };

    println!("{} {}.service - runit service ({})", dot(st.as_ref()), name, name);
    println!("     Loaded: loaded ({}/run; {})", unit_path.display(), enabled);
    println!("     Active: {} (uptime: {})", active_str, uptime_str);
    println!("   Main PID: {}", pid_str);

    let log_file = supervise_dir(name).join("service.log");
    if let Ok(content) = fs::read_to_string(&log_file) {
        let lines: Vec<&str> = content.lines().collect();
        if !lines.is_empty() {
            println!();
            for l in &lines[lines.len().saturating_sub(8)..] {
                println!("  {}", l);
            }
        }
    }
}

fn run_sv(verb: &str, name: &str) -> i32 {
    Command::new("/sbin/sv")
        .arg(verb)
        .arg(name)
        .status()
        .map(|s| s.code().unwrap_or(1))
        .unwrap_or(1)
}

fn resolve_command(raw: &str) -> Result<&'static str, String> {
    let lower = raw.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "st" | "s" => "status",
        "ls" => "list-units",
        "rs" => "restart",
        "en" => "enable",
        "dis" => "disable",
        "log" => "logs",
        "-h" | "--help" => "help",
        other => other,
    };
    if let Some(&c) = COMMANDS.iter().find(|&&x| x == canonical) {
        return Ok(c);
    }
    let prefixes: Vec<&'static str> = COMMANDS
        .iter()
        .copied()
        .filter(|c| c.starts_with(canonical))
        .collect();
    if prefixes.len() == 1 {
        return Ok(prefixes[0]);
    }
    Err(format!("unknown command '{}'. Run 'xdctl help'.", raw))
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let raw = args.first().map(|s| s.as_str()).unwrap_or("list-units");
    let cmd = match resolve_command(raw) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("xdctl: {}", e);
            process::exit(2);
        }
    };

    match cmd {
        "help" => {
            println!(
                "\
xdctl - systemd-style control for xd by xdev

USAGE:
    xdctl [COMMAND] [UNIT...]

COMMANDS:
    list-units          List all runit services in systemd format (default)
    status [unit]       Show detailed status of a service (or all services)
    start <unit>        Start a service via `sv start`
    stop <unit>         Stop a service via `sv stop`
    restart <unit>      Restart a service via `sv restart`
    reload <unit>       Send HUP via `sv reload`
    enable <unit>       Enable service (/var/service/<unit> -> /etc/sv/<unit>)
    disable <unit>      Disable service (remove /var/service/<unit>)
    is-active <unit>    Check if service is active
    is-enabled <unit>   Check if service is enabled
    logs <unit> [N]     Show last N lines of service log
    bootlog [N]         Show last N lines of boot log
    poweroff / halt     Power off via `runit-init 0`
    reboot              Reboot via `runit-init 6`"
            );
        }
        "list" | "list-units" => cmd_list(),
        "status" => {
            if let Some(q) = args.get(1) {
                match resolve_service(q) {
                    Ok(n) => cmd_status_one(&n),
                    Err(e) => {
                        eprintln!("xdctl: {}", e);
                        process::exit(1);
                    }
                }
            } else {
                cmd_list();
            }
        }
        "start" | "stop" | "restart" | "reload" => {
            let Some(q) = args.get(1) else {
                eprintln!("xdctl: '{}' requires a unit", cmd);
                process::exit(2);
            };
            match resolve_service(q) {
                Ok(n) => process::exit(run_sv(cmd, &n)),
                Err(e) => {
                    eprintln!("xdctl: {}", e);
                    process::exit(1);
                }
            }
        }
        "enable" => {
            let Some(q) = args.get(1) else {
                eprintln!("xdctl: 'enable' requires a unit");
                process::exit(2);
            };
            match resolve_service(q) {
                Ok(n) => {
                    let src = Path::new(SV_AVAIL).join(&n);
                    let dst = Path::new(SV_ACTIVE).join(&n);
                    if !dst.exists() {
                        let _ = fs::create_dir_all(SV_ACTIVE);
                        if let Err(e) = symlink(&src, &dst) {
                            eprintln!("xdctl: failed to enable {}: {}", n, e);
                            process::exit(1);
                        }
                    }
                    println!("Created symlink {} -> {}.", dst.display(), src.display());
                }
                Err(e) => {
                    eprintln!("xdctl: {}", e);
                    process::exit(1);
                }
            }
        }
        "disable" => {
            let Some(q) = args.get(1) else {
                eprintln!("xdctl: 'disable' requires a unit");
                process::exit(2);
            };
            match resolve_service(q) {
                Ok(n) => {
                    let dst = Path::new(SV_ACTIVE).join(&n);
                    if dst.exists() {
                        let _ = fs::remove_file(&dst);
                        println!("Removed {}.", dst.display());
                    }
                }
                Err(e) => {
                    eprintln!("xdctl: {}", e);
                    process::exit(1);
                }
            }
        }
        "is-active" => {
            let Some(q) = args.get(1) else { process::exit(2); };
            if let Ok(n) = resolve_service(q) {
                if let Some(st) = read_status(&n) {
                    if st.state == RunState::Run {
                        println!("active");
                        process::exit(0);
                    }
                }
            }
            println!("inactive");
            process::exit(3);
        }
        "is-enabled" => {
            let Some(q) = args.get(1) else { process::exit(2); };
            if let Ok(n) = resolve_service(q) {
                if is_enabled(&n) {
                    println!("enabled");
                    process::exit(0);
                }
            }
            println!("disabled");
            process::exit(1);
        }
        "logs" | "journal" => {
            let Some(q) = args.get(1) else {
                eprintln!("xdctl: '{}' requires a unit", cmd);
                process::exit(2);
            };
            let n_lines: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(30);
            match resolve_service(q) {
                Ok(n) => {
                    let log_file = supervise_dir(&n).join("service.log");
                    if let Ok(c) = fs::read_to_string(&log_file) {
                        let lines: Vec<&str> = c.lines().collect();
                        for l in &lines[lines.len().saturating_sub(n_lines)..] {
                            println!("{}", l);
                        }
                    }
                }
                Err(e) => {
                    eprintln!("xdctl: {}", e);
                    process::exit(1);
                }
            }
        }
        "bootlog" => {
            let n_lines: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(50);
            if let Ok(c) = fs::read_to_string("/run/xd/boot.log") {
                let lines: Vec<&str> = c.lines().collect();
                for l in &lines[lines.len().saturating_sub(n_lines)..] {
                    println!("{}", l);
                }
            }
        }
        "poweroff" | "halt" => {
            let _ = Command::new("/sbin/runit-init").arg("0").status();
        }
        "reboot" => {
            let _ = Command::new("/sbin/runit-init").arg("6").status();
        }
        _ => {}
    }
}
