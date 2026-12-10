//! Minimal line-oriented IPC protocol between `xdctl` and `xd` (PID 1).

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use crate::unit::sock_path;

pub enum Response {
    Ok(String),
    Err(String),
}

/// Send a command line to the running `xd` daemon over the Unix socket.
pub fn send_command(cmd_line: &str) -> Result<Response, String> {
    let path = sock_path();
    let mut stream = UnixStream::connect(&path).map_err(|e| {
        format!(
            "cannot connect to xd daemon at {} ({}). Is xd running as PID 1?",
            path.display(),
            e
        )
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    stream
        .write_all(format!("{}\n", cmd_line.trim()).as_bytes())
        .map_err(|e| format!("failed to send command: {}", e))?;
    let _ = stream.shutdown(std::net::Shutdown::Write);

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .map_err(|e| format!("failed to read response: {}", e))?;

    let mut body = String::new();
    let _ = reader.read_to_string(&mut body);

    let status = status_line.trim_end_matches(&['\r', '\n'][..]);
    if status == "OK" {
        Ok(Response::Ok(body))
    } else if let Some(msg) = status.strip_prefix("ERR ") {
        Ok(Response::Err(msg.to_string()))
    } else if status.is_empty() {
        Err("empty response from xd daemon".to_string())
    } else {
        Ok(Response::Err(status.to_string()))
    }
}
