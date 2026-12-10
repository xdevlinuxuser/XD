//! Unit file parser, dependency resolver, and enabled-state helpers.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub fn units_dir() -> PathBuf {
    env::var("XD_UNITS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/etc/xd/units"))
}

pub fn enabled_dir() -> PathBuf {
    units_dir().join("enabled")
}

pub fn run_dir() -> PathBuf {
    env::var("XD_RUN_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/run/xd"))
}

pub fn sock_path() -> PathBuf {
    env::var("XD_SOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|_| run_dir().join("xd.sock"))
}

pub fn logs_dir() -> PathBuf {
    run_dir().join("logs")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceType {
    Simple,
    Oneshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartPolicy {
    No,
    Always,
    OnFailure,
}

#[derive(Debug, Clone)]
pub struct Unit {
    pub name: String,
    pub path: PathBuf,
    pub description: String,
    pub after: Vec<String>,
    pub requires: Vec<String>,
    pub service_type: ServiceType,
    pub exec_start: String,
    pub exec_stop: Option<String>,
    pub working_dir: Option<String>,
    pub environment: Vec<(String, String)>,
    pub restart: RestartPolicy,
    pub restart_sec: u64,
    pub wanted_by: Vec<String>,
}

/// Normalize a unit name: strip `.unit` or `.service` suffix.
pub fn normalize_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(s) = trimmed.strip_suffix(".unit") {
        s.to_string()
    } else if let Some(s) = trimmed.strip_suffix(".service") {
        s.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Parse a single `.unit` or `.service` file.
pub fn parse_unit_file(path: &Path) -> Result<Unit, String> {
    let content = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;

    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("invalid unit filename: {}", path.display()))?;

    let mut unit = Unit {
        name: normalize_name(stem),
        path: path.to_path_buf(),
        description: String::new(),
        after: Vec::new(),
        requires: Vec::new(),
        service_type: ServiceType::Simple,
        exec_start: String::new(),
        exec_stop: None,
        working_dir: None,
        environment: Vec::new(),
        restart: RestartPolicy::No,
        restart_sec: 2,
        wanted_by: Vec::new(),
    };

    let mut section = String::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_ascii_lowercase();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();

        match (section.as_str(), key.as_str()) {
            ("unit", "description") => unit.description = val.to_string(),
            ("unit", "after") => {
                unit.after.extend(
                    val.split_whitespace()
                        .map(normalize_name)
                        .filter(|s| !s.is_empty()),
                );
            }
            ("unit", "requires") => {
                unit.requires.extend(
                    val.split_whitespace()
                        .map(normalize_name)
                        .filter(|s| !s.is_empty()),
                );
            }
            ("service", "type") => {
                unit.service_type = match val.to_ascii_lowercase().as_str() {
                    "oneshot" => ServiceType::Oneshot,
                    _ => ServiceType::Simple,
                };
            }
            ("service", "execstart") => unit.exec_start = val.to_string(),
            ("service", "execstop") => {
                if !val.is_empty() {
                    unit.exec_stop = Some(val.to_string());
                }
            }
            ("service", "workingdirectory") => {
                if !val.is_empty() {
                    unit.working_dir = Some(val.to_string());
                }
            }
            ("service", "environment") => {
                if let Some((ek, ev)) = val.split_once('=') {
                    unit.environment
                        .push((ek.trim().to_string(), ev.trim().to_string()));
                }
            }
            ("service", "restart") => {
                unit.restart = match val.to_ascii_lowercase().as_str() {
                    "always" => RestartPolicy::Always,
                    "on-failure" | "on_failure" => RestartPolicy::OnFailure,
                    _ => RestartPolicy::No,
                };
            }
            ("service", "restartsec") => {
                if let Ok(secs) = val.parse::<u64>() {
                    unit.restart_sec = secs;
                }
            }
            ("install", "wantedby") => {
                unit.wanted_by.extend(
                    val.split_whitespace()
                        .map(normalize_name)
                        .filter(|s| !s.is_empty()),
                );
            }
            _ => {}
        }
    }

    if unit.exec_start.is_empty() {
        return Err(format!("unit {} missing ExecStart", unit.name));
    }

    Ok(unit)
}

/// Load all `.unit` and `.service` files from `units_dir()`.
pub fn load_all_units() -> BTreeMap<String, Unit> {
    let mut units = BTreeMap::new();
    let dir = units_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return units;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext != "unit" && ext != "service" {
            continue;
        }
        if let Ok(u) = parse_unit_file(&path) {
            units.insert(u.name.clone(), u);
        }
    }
    units
}

pub fn is_enabled(name: &str) -> bool {
    let norm = normalize_name(name);
    enabled_dir().join(&norm).exists()
}

pub fn set_enabled(name: &str, enable: bool) -> Result<(), String> {
    let norm = normalize_name(name);
    let ed = enabled_dir();
    let marker = ed.join(&norm);
    if enable {
        fs::create_dir_all(&ed).map_err(|e| format!("mkdir {}: {}", ed.display(), e))?;
        fs::write(&marker, b"enabled\n")
            .map_err(|e| format!("write {}: {}", marker.display(), e))?;
    } else if marker.exists() {
        fs::remove_file(&marker).map_err(|e| format!("remove {}: {}", marker.display(), e))?;
    }
    Ok(())
}

/// Topologically sort unit names respecting `After=` and `Requires=` dependencies.
/// Cycles are broken gracefully so PID 1 never deadlocks.
pub fn resolve_order(targets: &[String], units: &BTreeMap<String, Unit>) -> Vec<String> {
    let mut visited = HashSet::new();
    let mut visiting = HashSet::new();
    let mut order = Vec::new();

    fn dfs(
        name: &str,
        units: &BTreeMap<String, Unit>,
        visited: &mut HashSet<String>,
        visiting: &mut HashSet<String>,
        order: &mut Vec<String>,
    ) {
        if visited.contains(name) || visiting.contains(name) {
            return;
        }
        let Some(u) = units.get(name) else {
            return;
        };
        visiting.insert(name.to_string());
        for dep in u.after.iter().chain(u.requires.iter()) {
            dfs(dep, units, visited, visiting, order);
        }
        visiting.remove(name);
        visited.insert(name.to_string());
        order.push(name.to_string());
    }

    for t in targets {
        dfs(t, units, &mut visited, &mut visiting, &mut order);
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_order() {
        let mut units = BTreeMap::new();
        units.insert(
            "a".into(),
            Unit {
                name: "a".into(),
                path: PathBuf::from("a.unit"),
                description: "".into(),
                after: vec!["b".into()],
                requires: vec![],
                service_type: ServiceType::Simple,
                exec_start: "true".into(),
                exec_stop: None,
                working_dir: None,
                environment: vec![],
                restart: RestartPolicy::No,
                restart_sec: 1,
                wanted_by: vec![],
            },
        );
        units.insert(
            "b".into(),
            Unit {
                name: "b".into(),
                path: PathBuf::from("b.unit"),
                description: "".into(),
                after: vec![],
                requires: vec![],
                service_type: ServiceType::Oneshot,
                exec_start: "true".into(),
                exec_stop: None,
                working_dir: None,
                environment: vec![],
                restart: RestartPolicy::No,
                restart_sec: 1,
                wanted_by: vec![],
            },
        );
        let order = resolve_order(&["a".into(), "b".into()], &units);
        assert_eq!(order, vec!["b", "a"]);
    }
}
