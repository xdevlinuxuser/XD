//! Shared runit `supervise/status` 20-byte binary format and TAI64N helpers.

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const STATUS_LEN: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Down = 0,
    Run = 1,
    Finish = 2,
}

#[derive(Debug, Clone)]
pub struct SuperviseStatus {
    pub tai64n: [u8; 12],
    pub pid: i32,
    pub paused: bool,
    pub want: u8, // b'u' or b'd'
    pub got_term: bool,
    pub state: RunState,
}

impl SuperviseStatus {
    pub fn now_tai64n() -> [u8; 12] {
        let mut out = [0u8; 12];
        let d = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let secs = 4611686018427387914u64.wrapping_add(d.as_secs());
        let nanos = d.subsec_nanos();
        out[..8].copy_from_slice(&secs.to_be_bytes());
        out[8..12].copy_from_slice(&nanos.to_be_bytes());
        out
    }

    pub fn timestamp_secs(&self) -> u64 {
        let mut b = [0u8; 8];
        b.copy_from_slice(&self.tai64n[..8]);
        let tai = u64::from_be_bytes(b);
        let now_tai = 4611686018427387914u64.wrapping_add(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        );
        now_tai.saturating_sub(tai)
    }

    pub fn to_bytes(&self) -> [u8; STATUS_LEN] {
        let mut buf = [0u8; STATUS_LEN];
        buf[..12].copy_from_slice(&self.tai64n);
        buf[12..16].copy_from_slice(&(self.pid as u32).to_le_bytes());
        buf[16] = if self.paused { 1 } else { 0 };
        buf[17] = self.want;
        buf[18] = if self.got_term { 1 } else { 0 };
        buf[19] = self.state as u8;
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < STATUS_LEN {
            return None;
        }
        let mut tai64n = [0u8; 12];
        tai64n.copy_from_slice(&buf[..12]);
        let pid = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]) as i32;
        let paused = buf[16] != 0;
        let want = buf[17];
        let got_term = buf[18] != 0;
        let state = match buf[19] {
            1 => RunState::Run,
            2 => RunState::Finish,
            _ => RunState::Down,
        };
        Some(Self {
            tai64n,
            pid,
            paused,
            want,
            got_term,
            state,
        })
    }

    pub fn write_to(&self, supervise_dir: &Path) {
        let tmp = supervise_dir.join("status.new");
        let dst = supervise_dir.join("status");
        if fs::write(&tmp, self.to_bytes()).is_ok() {
            let _ = fs::rename(&tmp, &dst);
        }
        let pid_str = if self.pid > 0 {
            format!("{}\n", self.pid)
        } else {
            String::new()
        };
        let _ = fs::write(supervise_dir.join("pid"), pid_str);
        let stat_str = match self.state {
            RunState::Run if self.paused => "run, paused\n",
            RunState::Run => "run\n",
            RunState::Finish => "finish\n",
            RunState::Down => "down\n",
        };
        let _ = fs::write(supervise_dir.join("stat"), stat_str);
    }
}
