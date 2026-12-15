//! Host and GPU telemetry with a VRAM fit pre-check.
//!
//! Nothing is invented: when `nvidia-smi` or the Windows host probe fails the
//! field is absent and `available` is false, so the app can render an explicit
//! "offline" state instead of stale numbers.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;

use crate::error::GatewayError;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct GpuSample {
    pub index: u32,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    pub memory_total_mib: u64,
    pub memory_used_mib: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub utilization_pct: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature_c: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power_w: Option<f64>,
}

impl GpuSample {
    pub fn free_mib(&self) -> u64 {
        self.memory_total_mib.saturating_sub(self.memory_used_mib)
    }

    pub fn oversubscribed_by(&self, required_mib: u64) -> u64 {
        required_mib.saturating_sub(self.free_mib())
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HostMetrics {
    pub total_mib: u64,
    pub available_mib: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_load_pct: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TelemetrySnapshot {
    pub available: bool,
    pub detail: String,
    pub gpus: Vec<GpuSample>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<HostMetrics>,
    pub aggregate_total_mib: u64,
    pub aggregate_used_mib: u64,
    pub aggregate_free_mib: u64,
}

impl TelemetrySnapshot {
    fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            available: false,
            detail: detail.into(),
            gpus: Vec::new(),
            host: None,
            aggregate_total_mib: 0,
            aggregate_used_mib: 0,
            aggregate_free_mib: 0,
        }
    }

    fn from_samples(
        detail: impl Into<String>,
        gpus: Vec<GpuSample>,
        host: Option<HostMetrics>,
    ) -> Self {
        let aggregate_total_mib = gpus.iter().map(|gpu| gpu.memory_total_mib).sum();
        let aggregate_used_mib = gpus.iter().map(|gpu| gpu.memory_used_mib).sum();
        Self {
            available: !gpus.is_empty(),
            detail: detail.into(),
            aggregate_total_mib,
            aggregate_used_mib,
            aggregate_free_mib: aggregate_total_mib.saturating_sub(aggregate_used_mib),
            gpus,
            host,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct VramPlan {
    pub target_gpu: Option<u32>,
    pub required_mib: u64,
    pub free_mib: u64,
    pub fits: bool,
    pub oversubscribed_mib: u64,
    pub reason: String,
}

/// Parse `nvidia-smi --query-gpu=index,name,uuid,memory.total,memory.used,utilization.gpu,temperature.gpu,power.draw --format=csv,noheader,nounits`.
///
/// Card names can contain commas, so the numeric tail is parsed from the end
/// and a `GPU-…` UUID pins the name/uuid split.
pub fn parse_nvidia_smi(text: &str) -> Vec<GpuSample> {
    let mut samples = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.to_ascii_lowercase().starts_with("index") {
            continue;
        }
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        if parts.len() < 8 {
            continue;
        }
        let Some(index) = parts[0].parse::<u32>().ok() else {
            continue;
        };
        let tail = &parts[parts.len() - 5..];
        let Some(memory_total_mib) = parse_u64(tail[0]) else {
            continue;
        };
        let Some(memory_used_mib) = parse_u64(tail[1]) else {
            continue;
        };
        let head = &parts[1..parts.len() - 5];
        let (uuid, name) = match head.len() {
            0 => (None, "unknown GPU".to_string()),
            1 => (None, head[0].to_string()),
            _ if head[head.len() - 1].starts_with("GPU-") => (
                Some(head[head.len() - 1].to_string()),
                head[..head.len() - 1].join(", "),
            ),
            _ => (None, head.join(", ")),
        };
        samples.push(GpuSample {
            index,
            name,
            uuid,
            memory_total_mib,
            memory_used_mib,
            utilization_pct: parse_u64(tail[2]).map(|value| value as u32),
            temperature_c: parse_i64(tail[3]).map(|value| value as i32),
            power_w: parse_f64(tail[4]),
        });
    }
    samples
}

fn parse_u64(value: &str) -> Option<u64> {
    value.trim().parse().ok()
}

fn parse_i64(value: &str) -> Option<i64> {
    value.trim().parse().ok()
}

fn parse_f64(value: &str) -> Option<f64> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("[n/a]") || value.eq_ignore_ascii_case("n/a") {
        return None;
    }
    value.parse().ok()
}

/// Run one bounded host command. The runner is a trait so tests never shell out.
#[async_trait]
pub trait CommandRunner: Send + Sync {
    async fn run(&self, program: &str, args: &[String]) -> Result<String, GatewayError>;
}

#[derive(Debug, Default, Clone)]
pub struct ProcessRunner;

#[async_trait]
impl CommandRunner for ProcessRunner {
    async fn run(&self, program: &str, args: &[String]) -> Result<String, GatewayError> {
        let output = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::process::Command::new(program)
                .args(args)
                .stdin(std::process::Stdio::null())
                .output(),
        )
        .await
        .map_err(|_| GatewayError::Timeout(format!("{program} did not finish in time")))??;
        if !output.status.success() {
            return Err(GatewayError::Unavailable(format!(
                "{program} exited with {}",
                output.status
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

#[async_trait]
pub trait TelemetrySource: Send + Sync {
    async fn snapshot(&self) -> TelemetrySnapshot;
    async fn plan_vram(&self, required_mib: u64, target_gpu: Option<u32>) -> VramPlan;
}

#[derive(Clone)]
pub struct SystemTelemetry {
    runner: Arc<dyn CommandRunner>,
}

impl SystemTelemetry {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }

    pub fn host_defaults() -> Self {
        Self::new(Arc::new(ProcessRunner))
    }

    async fn gpus(&self) -> Result<Vec<GpuSample>, GatewayError> {
        let args = [
            "--query-gpu=index,name,uuid,memory.total,memory.used,utilization.gpu,temperature.gpu,power.draw",
            "--format=csv,noheader,nounits",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let text = self.runner.run("nvidia-smi", &args).await?;
        Ok(parse_nvidia_smi(&text))
    }

    async fn host(&self) -> Result<HostMetrics, GatewayError> {
        if !cfg!(windows) {
            return Err(GatewayError::Unsupported(
                "host memory probe is Windows-only in this build".into(),
            ));
        }
        let script = "$os=Get-CimInstance Win32_OperatingSystem; $cpu=(Get-CimInstance Win32_Processor | Measure-Object -Property LoadPercentage -Average).Average; \"$($os.TotalVisibleMemorySize) $($os.FreePhysicalMemory) $cpu\"";
        let text = self
            .runner
            .run(
                "powershell.exe",
                &[
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-Command".to_string(),
                    script.to_string(),
                ],
            )
            .await?;
        let mut parts = text.split_whitespace();
        let total_kib = parts.next().and_then(|value| value.parse::<u64>().ok());
        let free_kib = parts.next().and_then(|value| value.parse::<u64>().ok());
        let cpu = parts.next().and_then(|value| value.parse::<f64>().ok());
        match (total_kib, free_kib) {
            (Some(total), Some(free)) => Ok(HostMetrics {
                total_mib: total / 1024,
                available_mib: free / 1024,
                cpu_load_pct: cpu.map(|value| value.round() as u32),
            }),
            _ => Err(GatewayError::Unavailable(
                "host memory probe returned no numbers".into(),
            )),
        }
    }
}

#[async_trait]
impl TelemetrySource for SystemTelemetry {
    async fn snapshot(&self) -> TelemetrySnapshot {
        let host = self.host().await.ok();
        match self.gpus().await {
            Ok(gpus) if !gpus.is_empty() => TelemetrySnapshot::from_samples(
                format!("{} GPU(s) reported by nvidia-smi", gpus.len()),
                gpus,
                host,
            ),
            Ok(_) => TelemetrySnapshot::unavailable("nvidia-smi reported no GPUs"),
            Err(err) => TelemetrySnapshot::unavailable(err.to_string()),
        }
    }

    async fn plan_vram(&self, required_mib: u64, target_gpu: Option<u32>) -> VramPlan {
        let snapshot = self.snapshot().await;
        plan_vram_from(&snapshot, required_mib, target_gpu)
    }
}

pub fn plan_vram_from(
    snapshot: &TelemetrySnapshot,
    required_mib: u64,
    target_gpu: Option<u32>,
) -> VramPlan {
    let candidate = match target_gpu {
        Some(index) => snapshot.gpus.iter().find(|gpu| gpu.index == index),
        None => snapshot.gpus.iter().max_by_key(|gpu| gpu.free_mib()),
    };
    match candidate {
        Some(gpu) => {
            let free_mib = gpu.free_mib();
            let fits = free_mib >= required_mib;
            VramPlan {
                target_gpu: Some(gpu.index),
                required_mib,
                free_mib,
                fits,
                oversubscribed_mib: gpu.oversubscribed_by(required_mib),
                reason: if fits {
                    format!(
                        "{} MiB fits in {} MiB free on GPU {}",
                        required_mib, free_mib, gpu.index
                    )
                } else {
                    format!(
                        "needs {} MiB but only {} MiB is free on GPU {}",
                        required_mib, free_mib, gpu.index
                    )
                },
            }
        }
        None => VramPlan {
            target_gpu,
            required_mib,
            free_mib: 0,
            fits: false,
            oversubscribed_mib: required_mib,
            reason: match target_gpu {
                Some(index) => format!("GPU {index} is not present on this host"),
                None => "no GPU telemetry is available to place the model".to_string(),
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use std::sync::Mutex;

    #[test]
    fn parses_three_card_host_inventory() {
        let text = "0, NVIDIA GeForce RTX 3090, GPU-11111111-1111-1111-1111-111111111111, 24576, 2048, 12, 45, 120.45\n\
1, NVIDIA GeForce RTX 3090, GPU-22222222-2222-2222-2222-222222222222, 24576, 512, 0, 38, 95.10\n\
2, NVIDIA GeForce RTX 4070, GPU-33333333-3333-3333-3333-333333333333, 12282, 1024, 3, 41, [N/A]\n";
        let gpus = parse_nvidia_smi(text);
        assert_eq!(gpus.len(), 3);
        assert_eq!(gpus[0].index, 0);
        assert_eq!(gpus[0].name, "NVIDIA GeForce RTX 3090");
        assert_eq!(gpus[0].free_mib(), 22528);
        assert_eq!(gpus[1].utilization_pct, Some(0));
        assert_eq!(gpus[2].memory_total_mib, 12282);
        assert_eq!(gpus[2].power_w, None);
    }

    #[test]
    fn ignores_headers_blank_lines_and_junk() {
        let text = "index, name, uuid, memory.total, memory.used\n\nnot a row\n0, GPU, GPU-x, 1024, 512, 1, 30, 10\n";
        let gpus = parse_nvidia_smi(text);
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].memory_used_mib, 512);
    }

    fn snapshot_with(free: u64) -> TelemetrySnapshot {
        TelemetrySnapshot::from_samples(
            "fixture",
            vec![GpuSample {
                index: 0,
                name: "RTX 3090".into(),
                uuid: None,
                memory_total_mib: free,
                memory_used_mib: 0,
                utilization_pct: Some(0),
                temperature_c: Some(40),
                power_w: None,
            }],
            None,
        )
    }

    #[test]
    fn vram_plan_flags_oversubscription() {
        let snapshot = snapshot_with(24_576);
        let fits = plan_vram_from(&snapshot, 20_000, Some(0));
        assert!(fits.fits);
        assert_eq!(fits.free_mib, 24_576);

        let overflow = plan_vram_from(&snapshot, 32_000, Some(0));
        assert!(!overflow.fits);
        assert_eq!(overflow.oversubscribed_mib, 7_424);
    }

    #[cfg(windows)]
    struct FakeRunner {
        gpus: String,
        host: String,
        calls: Mutex<Vec<String>>,
    }

    #[cfg(windows)]
    #[async_trait]
    impl CommandRunner for FakeRunner {
        async fn run(&self, program: &str, _args: &[String]) -> Result<String, GatewayError> {
            self.calls.lock().unwrap().push(program.to_string());
            match program {
                "nvidia-smi" => Ok(self.gpus.clone()),
                _ => Ok(self.host.clone()),
            }
        }
    }

    #[tokio::test]
    #[cfg(windows)]
    async fn snapshot_combines_gpu_and_host_without_inventing_values() {
        let runner = Arc::new(FakeRunner {
            gpus: "0, RTX 3090, GPU-a, 24576, 1024, 4, 44, 90\n".into(),
            host: "67108864 33554432 17\n".into(),
            calls: Mutex::new(Vec::new()),
        });
        let telemetry = SystemTelemetry::new(runner.clone());
        let snapshot = telemetry.snapshot().await;
        assert!(snapshot.available);
        assert_eq!(snapshot.aggregate_total_mib, 24_576);
        assert_eq!(snapshot.aggregate_free_mib, 23_552);
        #[cfg(windows)]
        {
            assert_eq!(snapshot.host.as_ref().map(|h| h.total_mib), Some(65536));
            assert_eq!(
                snapshot.host.as_ref().and_then(|h| h.cpu_load_pct),
                Some(17)
            );
        }

        let plan = telemetry.plan_vram(30_000, Some(0)).await;
        assert!(!plan.fits);
        assert!(runner
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call == "nvidia-smi"));
    }
}
