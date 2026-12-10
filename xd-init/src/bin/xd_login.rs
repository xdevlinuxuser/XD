//! xd-login - minimal real-time login binary for XD Linux.

use std::env;
use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::Command;

use nix::unistd::{setgid, setuid, Gid, Uid};

struct UserEntry {
    name: String,
    password: String,
    uid: u32,
    gid: u32,
    home: String,
    shell: String,
}

fn load_users() -> Vec<UserEntry> {
    let mut users = Vec::new();
    let Ok(content) = fs::read_to_string("/etc/xd/users") else {
        return users;
    };
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 6 {
            if let (Ok(uid), Ok(gid)) = (parts[2].parse::<u32>(), parts[3].parse::<u32>()) {
                users.push(UserEntry {
                    name: parts[0].to_string(),
                    password: parts[1].to_string(),
                    uid,
                    gid,
                    home: parts[4].to_string(),
                    shell: parts[5].to_string(),
                });
            }
        }
    }
    users
}

fn read_line_trimmed(prompt: &str, echo: bool) -> io::Result<String> {
    print!("{}", prompt);
    io::stdout().flush()?;

    let fd = io::stdin().as_raw_fd();
    let mut orig: nix::libc::termios = unsafe { std::mem::zeroed() };
    let changed = if !echo && unsafe { nix::libc::tcgetattr(fd, &mut orig) } == 0 {
        let mut noecho = orig;
        noecho.c_lflag &= !nix::libc::ECHO;
        unsafe {
            nix::libc::tcsetattr(fd, nix::libc::TCSANOW, &noecho);
        }
        true
    } else {
        false
    };

    let mut input = String::new();
    let res = io::stdin().lock().read_line(&mut input);

    if changed {
        unsafe {
            nix::libc::tcsetattr(fd, nix::libc::TCSANOW, &orig);
        }
        println!();
    }

    res?;
    Ok(input.trim_end_matches(&['\r', '\n'][..]).to_string())
}

fn main() {
    let hostname = fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "xd-linux".to_string());

    print!("\x1b[2J\x1b[H");
    let _ = io::stdout().flush();

    if let Ok(motd) = fs::read_to_string("/etc/motd") {
        print!("{}", motd);
    }

    let users = load_users();
    loop {
        let Ok(username) = read_line_trimmed(&format!("{} login: ", hostname), true) else {
            std::thread::sleep(std::time::Duration::from_secs(1));
            continue;
        };
        if username.is_empty() {
            continue;
        }
        let Ok(password) = read_line_trimmed("Password: ", false) else {
            continue;
        };

        if let Some(u) = users.iter().find(|u| u.name == username && u.password == password) {
            let _ = fs::create_dir_all(&u.home);
            env::set_var("HOME", &u.home);
            env::set_var("USER", &u.name);
            env::set_var("LOGNAME", &u.name);
            env::set_var("SHELL", &u.shell);
            env::set_var("PATH", "/sbin:/bin:/usr/sbin:/usr/bin");

            let _ = setgid(Gid::from_raw(u.gid));
            let _ = setuid(Uid::from_raw(u.uid));

            let err = Command::new(&u.shell)
                .arg("-l")
                .current_dir(&u.home)
                .exec();
            eprintln!("xd-login: failed to exec {}: {}", u.shell, err);
            std::process::exit(1);
        } else {
            println!("Login incorrect\n");
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
}
