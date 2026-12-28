//! RUST ENGINE pill: live CPU% and RAM of this process, plus session uptime.

use std::sync::Mutex;
use std::time::Instant;

use serde::Serialize;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

#[derive(Debug, Clone, Serialize)]
pub struct Telemetry {
    pub cpu_percent: f32,
    pub ram_bytes: u64,
    pub system_ram_bytes: u64,
    pub uptime_secs: u64,
    pub cores: usize,
}

pub struct TelemetrySampler {
    sys: Mutex<System>,
    pid: Pid,
    started: Instant,
}

impl Default for TelemetrySampler {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetrySampler {
    pub fn new() -> Self {
        let mut sys = System::new();
        sys.refresh_memory();
        sys.refresh_cpu_all();
        Self { sys: Mutex::new(sys), pid: Pid::from_u32(std::process::id()), started: Instant::now() }
    }

    pub fn uptime_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// CPU% is averaged over the time since the previous call, normalized to
    /// all cores (so 100% = every core busy).
    pub fn sample(&self) -> Telemetry {
        let mut sys = self.sys.lock().unwrap_or_else(|p| p.into_inner());
        sys.refresh_memory();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[self.pid]),
            true,
            ProcessRefreshKind::nothing().with_cpu().with_memory(),
        );
        let cores = sys.cpus().len().max(1);
        let (cpu, ram) = sys
            .process(self.pid)
            .map(|p| (p.cpu_usage() / cores as f32, p.memory()))
            .unwrap_or((0.0, 0));
        Telemetry {
            cpu_percent: cpu,
            ram_bytes: ram,
            system_ram_bytes: sys.total_memory(),
            uptime_secs: self.uptime_secs(),
            cores,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_own_process() {
        let t = TelemetrySampler::new();
        let s = t.sample();
        assert!(s.ram_bytes > 0, "own RSS should be visible");
        assert!(s.cpu_percent >= 0.0);
    }
}
