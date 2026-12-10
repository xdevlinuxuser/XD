//! xdctl - smart control CLI for the xd init system.

use std::env;
use std::io::IsTerminal;
use std::process;

use xd_init::proto::{send_command, Response};

const COMMANDS: &[&str] = &[
    "status", "list", "start", "stop", "restart", "enable", "disable", "reload", "logs",
    "bootlog", "tree", "poweroff", "reboot", "halt", "help",
];

fn resolve_command(raw: &str) -> Result<&'static str, String> {
    let lower = raw.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "st" | "s" => "status",
        "ls" | "list-units" => "list",
        "rs" => "restart",
        "en" => "enable",
        "dis" => "disable",
        "daemon-reload" => "reload",
        "log" | "journal" => "logs",
        "tr" | "list-dependencies" => "tree",
        "-h" | "--help" => "help",
        other => other,
    };

    if let Some(&cmd) = COMMANDS.iter().find(|&&c| c == canonical) {
        return Ok(cmd);
    }

    // Unambiguous prefix match
    let prefixes: Vec<&'static str> = COMMANDS
        .iter()
        .copied()
        .filter(|c| c.starts_with(canonical))
        .collect();
    if prefixes.len() == 1 {
        return Ok(prefixes[0]);
    }

    // Fuzzy suggestion via edit distance
    let best = COMMANDS
        .iter()
        .copied()
        .min_by_key(|c| levenshtein(canonical, c))
        .unwrap_or("help");
    if levenshtein(canonical, best) <= 2 {
        Err(format!("unknown command '{}'. Did you mean '{}'?", raw, best))
    } else {
        Err(format!("unknown command '{}'. Run 'xdctl help'.", raw))
    }
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut dp = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in 0..=a.len() {
        dp[i][0] = i;
    }
    for j in 0..=b.len() {
        dp[0][j] = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            dp[i][j] = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
        }
    }
    dp[a.len()][b.len()]
}

fn print_help() {
    println!(
        "\
xdctl - control the xd init system

USAGE:
    xdctl [COMMAND] [ARGS...]

COMMANDS:
    status [unit]       Show system overview or detailed unit status (default)
    list                List all units and their states
    start <unit>        Start a unit (and its required dependencies)
    stop <unit>         Stop a running unit
    restart <unit>      Restart a unit
    enable <unit>       Enable a unit to start on boot
    disable <unit>      Disable a unit from starting on boot
    reload              Reload unit files from /etc/xd/units
    logs <unit> [N]     Show last N lines of unit logs (default 30)
    bootlog [N]         Show last N lines of boot log (default 50)
    tree                Show unit dependency tree
    poweroff            Shut down and power off the system
    reboot              Shut down and reboot the system
    halt                Halt the system

ALIASES:
    st/s -> status   ls -> list   rs -> restart   en -> enable   dis -> disable
    Unique command & unit prefixes are also resolved automatically (e.g. `xdctl st heart`)."
    );
}

fn colorize(text: &str) -> String {
    if !std::io::stdout().is_terminal() || env::var("NO_COLOR").is_ok() {
        return text.to_string();
    }
    text.replace("● ", "\x1b[32m●\x1b[0m ")
        .replace("× ", "\x1b[31m×\x1b[0m ")
        .replace("○ ", "\x1b[90m○\x1b[0m ")
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let raw_cmd = args.first().map(|s| s.as_str()).unwrap_or("status");

    let cmd = match resolve_command(raw_cmd) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("xdctl: {}", e);
            process::exit(2);
        }
    };

    if cmd == "help" {
        print_help();
        return;
    }

    let wire = match cmd {
        "status" => match args.get(1) {
            Some(u) => format!("STATUS {}", u),
            None => "STATUS".to_string(),
        },
        "list" => "LIST".to_string(),
        "reload" => "RELOAD".to_string(),
        "tree" => "TREE".to_string(),
        "poweroff" => "POWER poweroff".to_string(),
        "reboot" => "POWER reboot".to_string(),
        "halt" => "POWER halt".to_string(),
        "start" | "stop" | "restart" | "enable" | "disable" => {
            let Some(u) = args.get(1) else {
                eprintln!("xdctl: '{}' requires a <unit> argument", cmd);
                process::exit(2);
            };
            format!("{} {}", cmd.to_ascii_uppercase(), u)
        }
        "logs" => {
            let Some(u) = args.get(1) else {
                eprintln!("xdctl: 'logs' requires a <unit> argument");
                process::exit(2);
            };
            let n = args.get(2).map(|s| s.as_str()).unwrap_or("30");
            format!("LOGS {} {}", u, n)
        }
        "bootlog" => {
            let n = args.get(1).map(|s| s.as_str()).unwrap_or("50");
            format!("BOOTLOG {}", n)
        }
        _ => unreachable!(),
    };

    match send_command(&wire) {
        Ok(Response::Ok(body)) => {
            print!("{}", colorize(&body));
        }
        Ok(Response::Err(msg)) => {
            eprintln!("xdctl: error: {}", msg);
            process::exit(1);
        }
        Err(e) => {
            eprintln!("xdctl: {}", e);
            process::exit(1);
        }
    }
}
