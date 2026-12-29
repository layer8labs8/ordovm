//! Stage 1: Parallel CI/CD Test Runner powered by OrdoVM MicroVM & Hardware Dirty-Page Resets.

pub mod junit;

use ordovm_image::build_guestd_initramfs;
use ordovm_proto::{GuestRequest, GuestResponse, TestCaseOutcome, TestStatus};
use ordovm_vmm::{DiskSource, MicroVm, MicroVmConfig, VmmError};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CiError {
    #[error("VMM error: {0}")]
    Vmm(#[from] VmmError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("worker process failed: {0}")]
    WorkerFailed(String),
}

/// Specification for a single CI test case inside an OrdoVM MicroVM.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CiTestSpec {
    /// Execute a command inside the guest and assert exit code + optional stdout substring.
    Exec {
        classname: String,
        name: String,
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        expected_exit: i32,
        expected_stdout_contains: Option<String>,
        #[serde(default = "default_case_timeout_ms")]
        timeout_ms: u64,
    },
    /// Install an APK inside Mini-Android, run `am instrument`, and verify 0 failures / 0 crashes.
    AndroidInstrumentation {
        classname: String,
        name: String,
        apk_path: String,
        runner: String,
        #[serde(default)]
        args: Vec<(String, String)>,
        #[serde(default = "default_case_timeout_ms")]
        timeout_ms: u64,
    },
}

fn default_case_timeout_ms() -> u64 {
    15_000
}

/// Complete configuration for a CI suite run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CiSuiteConfig {
    pub suite_name: String,
    pub kernel_path: PathBuf,
    pub guestd_path: PathBuf,
    pub disk_image: Option<PathBuf>,
    #[serde(default = "default_ram_mib")]
    pub ram_mib: usize,
    #[serde(default = "default_true")]
    pub reset_between_tests: bool,
    pub cases: Vec<CiTestSpec>,
}

fn default_ram_mib() -> usize {
    256
}

fn default_true() -> bool {
    true
}

/// Detailed benchmark & outcome summary of a CI run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CiRunSummary {
    pub suite_name: String,
    pub workers: usize,
    pub boot_ms: u64,
    pub snapshot_resident_mib: f64,
    pub reset_count: usize,
    pub avg_reset_us: u64,
    pub guest_ram_used_kb: u64,
    pub total_ms: u64,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub cases: Vec<TestCaseOutcome>,
}

impl CiRunSummary {
    pub fn all_passed(&self) -> bool {
        self.failed == 0
    }
}

/// Run a CI test suite inside a single hardware-accelerated MicroVM, capturing a post-boot
/// snapshot once and executing `< 50 ms` Hardware Dirty-Page Resets between every test case.
pub fn run_suite_single_vm(cfg: &CiSuiteConfig) -> Result<CiRunSummary, CiError> {
    let suite_t0 = Instant::now();
    let kernel_bytes = fs::read(&cfg.kernel_path)?;
    let guestd_bytes = fs::read(&cfg.guestd_path)?;
    let initrd = build_guestd_initramfs(&guestd_bytes, &[]);

    let mut disks = Vec::new();
    if let Some(ref disk_path) = cfg.disk_image {
        disks.push(DiskSource::File {
            path: disk_path.clone(),
            read_only: false,
            id: "ordovm-ci-disk".into(),
        });
    } else {
        let mut mem_disk = vec![0u8; 64 * 1024];
        mem_disk[..13].copy_from_slice(b"ORDOVM-CI-VDA");
        disks.push(DiskSource::Memory {
            bytes: mem_disk,
            read_only: false,
            id: "ordovm-ci-vda".into(),
        });
    }

    let mut vm = MicroVm::new(MicroVmConfig {
        ram_mib: cfg.ram_mib,
        enable_local_apic: true,
        echo_serial_stdout: false,
        enable_virtio_console: true,
        enable_virtio_net: true,
        enable_virtio_input: true,
        enable_virtio_gpu: true,
        disks,
        ..Default::default()
    })?;

    vm.load_linux(
        &kernel_bytes,
        Some(&initrd),
        "console=ttyS0 nokaslr no_timer_check lpj=4000000 quiet panic=-1",
    )?;
    // Immediately free host heap copies of kernel & initramfs (~20 MiB saved per CI worker!).
    drop(kernel_bytes);
    drop(guestd_bytes);
    drop(initrd);

    let boot_report = vm.run_until(
        Duration::from_secs(10),
        Some("RPC_LISTENING"),
    )?;
    if !boot_report
        .serial_output
        .contains("RPC_LISTENING")
    {
        return Err(CiError::WorkerFailed(format!(
            "guestd failed to reach RPC_LISTENING (stop={})",
            boot_report.stop_reason
        )));
    }

    // Warm ping & read baseline guest `/proc/meminfo`.
    let _ = vm.rpc_call(GuestRequest::Ping { seq: 1 }, Duration::from_secs(3))?;
    let guest_ram_used_kb = match vm.rpc_call(GuestRequest::GuestMetrics, Duration::from_secs(3))? {
        GuestResponse::Metrics(m) => m.mem_used_kb,
        _ => 0,
    };

    // Capture live base snapshot once after boot for sub-5ms per-test Dirty-Page Resets!
    let base_snap = vm.capture_snapshot()?;
    let snapshot_resident_mib =
        base_snap.ram.resident_bytes() as f64 / (1024.0 * 1024.0);

    let mut outcomes = Vec::with_capacity(cfg.cases.len());
    let mut total_reset_us = 0u64;
    let mut reset_count = 0usize;

    for (idx, spec) in cfg.cases.iter().enumerate() {
        if cfg.reset_between_tests && idx > 0 {
            let rm = vm.restore_snapshot_dirty(&base_snap)?;
            total_reset_us += rm.elapsed_us;
            reset_count += 1;
        }

        let case_t0 = Instant::now();
        match spec {
            CiTestSpec::Exec {
                classname,
                name,
                program,
                args,
                expected_exit,
                expected_stdout_contains,
                timeout_ms,
            } => {
                let resp = vm.rpc_call(
                    GuestRequest::Exec {
                        program: program.clone(),
                        args: args.clone(),
                        timeout_ms: *timeout_ms,
                    },
                    Duration::from_millis(*timeout_ms),
                );
                let duration_ms = case_t0.elapsed().as_millis() as u64;
                match resp {
                    Ok(GuestResponse::ExecResult {
                        exit_code,
                        stdout,
                        stderr,
                        ..
                    }) => {
                        let exit_ok = exit_code == *expected_exit;
                        let stdout_ok = expected_stdout_contains
                            .as_deref()
                            .map(|needle| stdout.contains(needle))
                            .unwrap_or(true);
                        if exit_ok && stdout_ok {
                            outcomes.push(TestCaseOutcome {
                                classname: classname.clone(),
                                name: name.clone(),
                                status: TestStatus::Passed,
                                duration_ms,
                                failure_message: None,
                                stdout,
                            });
                        } else {
                            let msg = format!(
                                "exit={exit_code} (expected {expected_exit}), stdout={stdout:?}, stderr={stderr:?}"
                            );
                            outcomes.push(TestCaseOutcome {
                                classname: classname.clone(),
                                name: name.clone(),
                                status: TestStatus::Failed,
                                duration_ms,
                                failure_message: Some(msg),
                                stdout,
                            });
                        }
                    }
                    Ok(other) => {
                        outcomes.push(TestCaseOutcome {
                            classname: classname.clone(),
                            name: name.clone(),
                            status: TestStatus::Failed,
                            duration_ms,
                            failure_message: Some(format!("unexpected guest response: {other:?}")),
                            stdout: String::new(),
                        });
                    }
                    Err(e) => {
                        outcomes.push(TestCaseOutcome {
                            classname: classname.clone(),
                            name: name.clone(),
                            status: TestStatus::TimedOut,
                            duration_ms,
                            failure_message: Some(e.to_string()),
                            stdout: String::new(),
                        });
                    }
                }
            }
            CiTestSpec::AndroidInstrumentation {
                classname,
                name,
                apk_path,
                runner,
                args,
                timeout_ms,
            } => {
                let _ = vm.rpc_call(
                    GuestRequest::InstallApk {
                        path: apk_path.clone(),
                        grant_permissions: true,
                    },
                    Duration::from_millis(*timeout_ms),
                );
                let resp = vm.rpc_call(
                    GuestRequest::RunInstrumentation {
                        runner: runner.clone(),
                        args: args.clone(),
                        timeout_ms: *timeout_ms,
                    },
                    Duration::from_millis(*timeout_ms),
                );
                let duration_ms = case_t0.elapsed().as_millis() as u64;
                match resp {
                    Ok(GuestResponse::InstrumentationResult {
                        cases,
                        failed,
                        raw_output,
                        ..
                    }) => {
                        if cases.is_empty() {
                            outcomes.push(TestCaseOutcome {
                                classname: classname.clone(),
                                name: name.clone(),
                                status: if failed == 0 {
                                    TestStatus::Passed
                                } else {
                                    TestStatus::Failed
                                },
                                duration_ms,
                                failure_message: if failed == 0 {
                                    None
                                } else {
                                    Some(raw_output.clone())
                                },
                                stdout: raw_output,
                            });
                        } else {
                            outcomes.extend(cases);
                        }
                    }
                    Ok(GuestResponse::Error { code, message }) => {
                        outcomes.push(TestCaseOutcome {
                            classname: classname.clone(),
                            name: name.clone(),
                            status: TestStatus::Failed,
                            duration_ms,
                            failure_message: Some(format!("{code}: {message}")),
                            stdout: String::new(),
                        });
                    }
                    Ok(other) => {
                        outcomes.push(TestCaseOutcome {
                            classname: classname.clone(),
                            name: name.clone(),
                            status: TestStatus::Failed,
                            duration_ms,
                            failure_message: Some(format!("unexpected response: {other:?}")),
                            stdout: String::new(),
                        });
                    }
                    Err(e) => {
                        outcomes.push(TestCaseOutcome {
                            classname: classname.clone(),
                            name: name.clone(),
                            status: TestStatus::TimedOut,
                            duration_ms,
                            failure_message: Some(e.to_string()),
                            stdout: String::new(),
                        });
                    }
                }
            }
        }
    }

    let passed = outcomes
        .iter()
        .filter(|c| c.status == TestStatus::Passed)
        .count();
    let failed = outcomes
        .iter()
        .filter(|c| {
            matches!(
                c.status,
                TestStatus::Failed | TestStatus::Crashed | TestStatus::TimedOut
            )
        })
        .count();
    let skipped = outcomes
        .iter()
        .filter(|c| c.status == TestStatus::Skipped)
        .count();

    Ok(CiRunSummary {
        suite_name: cfg.suite_name.clone(),
        workers: 1,
        boot_ms: boot_report.elapsed_ms,
        snapshot_resident_mib,
        reset_count,
        avg_reset_us: if reset_count > 0 {
            total_reset_us / (reset_count as u64)
        } else {
            0
        },
        guest_ram_used_kb,
        total_ms: suite_t0.elapsed().as_millis() as u64,
        passed,
        failed,
        skipped,
        cases: outcomes,
    })
}

/// Run a CI suite across `parallel_workers` isolated OS processes (1 WHPX/KVM MicroVM per process,
/// Firecracker security & Windows 10 WHPX multi-VM architecture) and merge all results.
pub fn run_suite_parallel(
    cfg: &CiSuiteConfig,
    parallel_workers: usize,
    worker_exe: &Path,
) -> Result<CiRunSummary, CiError> {
    let workers = parallel_workers.clamp(1, cfg.cases.len().max(1));
    if workers <= 1 {
        return run_suite_single_vm(cfg);
    }

    let t0 = Instant::now();
    // Round-robin shard test cases across workers.
    let mut shards: Vec<Vec<CiTestSpec>> = vec![Vec::new(); workers];
    for (i, case) in cfg.cases.iter().enumerate() {
        shards[i % workers].push(case.clone());
    }

    let tmp_root = std::env::temp_dir().join(format!("ordovm_ci_{}", std::process::id()));
    fs::create_dir_all(&tmp_root)?;

    let mut children = Vec::new();
    for (w_idx, shard) in shards.into_iter().enumerate() {
        if shard.is_empty() {
            continue;
        }
        let shard_cfg = CiSuiteConfig {
            suite_name: format!("{}#worker{}", cfg.suite_name, w_idx),
            kernel_path: cfg.kernel_path.clone(),
            guestd_path: cfg.guestd_path.clone(),
            disk_image: cfg.disk_image.clone(),
            ram_mib: cfg.ram_mib,
            reset_between_tests: cfg.reset_between_tests,
            cases: shard,
        };
        let cfg_path = tmp_root.join(format!("worker_{w_idx}_cfg.json"));
        let out_path = tmp_root.join(format!("worker_{w_idx}_out.json"));
        fs::write(&cfg_path, serde_json::to_vec_pretty(&shard_cfg)?)?;

        let child = Command::new(worker_exe)
            .args([
                "ci-worker",
                "--config",
                &cfg_path.to_string_lossy(),
                "--out",
                &out_path.to_string_lossy(),
            ])
            .spawn()?;
        children.push((w_idx, child, out_path));
    }

    let mut all_cases = Vec::new();
    let mut max_boot_ms = 0u64;
    let mut max_snap_mib = 0.0f64;
    let mut max_guest_kb = 0u64;
    let mut total_resets = 0usize;
    let mut weighted_reset_us = 0u64;

    for (w_idx, mut child, out_path) in children {
        let status = child.wait()?;
        if !status.success() {
            let _ = fs::remove_dir_all(&tmp_root);
            return Err(CiError::WorkerFailed(format!(
                "worker #{w_idx} exited with {status}"
            )));
        }
        let raw = fs::read(&out_path)?;
        let part: CiRunSummary = serde_json::from_slice(&raw)?;
        max_boot_ms = max_boot_ms.max(part.boot_ms);
        max_snap_mib = max_snap_mib.max(part.snapshot_resident_mib);
        max_guest_kb = max_guest_kb.max(part.guest_ram_used_kb);
        total_resets += part.reset_count;
        weighted_reset_us += part.avg_reset_us * (part.reset_count as u64);
        all_cases.extend(part.cases);
    }

    let _ = fs::remove_dir_all(&tmp_root);

    let passed = all_cases.iter().filter(|c| c.status == TestStatus::Passed).count();
    let failed = all_cases
        .iter()
        .filter(|c| {
            matches!(
                c.status,
                TestStatus::Failed | TestStatus::Crashed | TestStatus::TimedOut
            )
        })
        .count();
    let skipped = all_cases.iter().filter(|c| c.status == TestStatus::Skipped).count();

    Ok(CiRunSummary {
        suite_name: cfg.suite_name.clone(),
        workers,
        boot_ms: max_boot_ms,
        snapshot_resident_mib: max_snap_mib,
        reset_count: total_resets,
        avg_reset_us: if total_resets > 0 {
            weighted_reset_us / (total_resets as u64)
        } else {
            0
        },
        guest_ram_used_kb: max_guest_kb,
        total_ms: t0.elapsed().as_millis() as u64,
        passed,
        failed,
        skipped,
        cases: all_cases,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn junit_xml_escapes_and_formats_cleanly() {
        let xml = junit::render_junit_xml(
            "ordovm-ci",
            1250,
            &[
                TestCaseOutcome {
                    classname: "com.demo.BootTest".into(),
                    name: "test_vda_read".into(),
                    status: TestStatus::Passed,
                    duration_ms: 12,
                    failure_message: None,
                    stdout: "ok <tag> & \"q\"".into(),
                },
                TestCaseOutcome {
                    classname: "com.demo.BootTest".into(),
                    name: "test_fail".into(),
                    status: TestStatus::Failed,
                    duration_ms: 5,
                    failure_message: Some("expected 0 != 1".into()),
                    stdout: String::new(),
                },
            ],
        );
        assert!(xml.contains("tests=\"2\" failures=\"1\""));
        assert!(xml.contains("&lt;tag&gt; &amp; &quot;q&quot;"));
        assert!(xml.contains("<failure type=\"AssertionError\""));
    }

    #[test]
    fn ci_runner_executes_isolated_suite_with_dirty_page_resets() {
        let kernel = ordovm_vmm::paths::kernel();
        let guestd = ordovm_vmm::paths::guestd();
        if !kernel.exists() || !guestd.exists() {
            return;
        }
        let cfg = CiSuiteConfig {
            suite_name: "stage1-live-isolation".into(),
            kernel_path: kernel,
            guestd_path: guestd,
            disk_image: None,
            ram_mib: 256,
            reset_between_tests: true,
            cases: vec![
                CiTestSpec::Exec {
                    classname: "ordovm.VirtioBlk".into(),
                    name: "read_vda_signature".into(),
                    program: "builtin:blkread".into(),
                    args: vec!["/dev/vda".into()],
                    expected_exit: 0,
                    expected_stdout_contains: Some("ORDOVM-CI-VDA".into()),
                    timeout_ms: 3000,
                },
                CiTestSpec::Exec {
                    classname: "ordovm.Isolation".into(),
                    name: "mutate_tmp_state".into(),
                    program: "builtin:write".into(),
                    args: vec!["/tmp/leak.txt".into(), "SHOULD_NOT_SURVIVE".into()],
                    expected_exit: 0,
                    expected_stdout_contains: Some("ok".into()),
                    timeout_ms: 3000,
                },
                CiTestSpec::Exec {
                    classname: "ordovm.Isolation".into(),
                    name: "verify_dirty_page_reset_cleaned_leak".into(),
                    program: "builtin:cat".into(),
                    args: vec!["/tmp/leak.txt".into()],
                    expected_exit: 1, // Must NOT exist because Dirty-Page Reset wiped it!
                    expected_stdout_contains: None,
                    timeout_ms: 3000,
                },
            ],
        };

        let summary = run_suite_single_vm(&cfg).expect("CI run");
        println!(
            "=== STAGE 1 CI SUITE ===\npassed={}/{} | boot={}ms | avg_reset={}us | guest_ram={:.1} MiB | snap={:.1} MiB",
            summary.passed,
            summary.cases.len(),
            summary.boot_ms,
            summary.avg_reset_us,
            summary.guest_ram_used_kb as f64 / 1024.0,
            summary.snapshot_resident_mib
        );
        assert!(summary.all_passed());
        assert_eq!(summary.passed, 3);
        assert_eq!(summary.reset_count, 2);
        assert!(summary.avg_reset_us < 50_000);
    }

    #[test]
    fn junit_xml_handles_skipped_and_empty_suites_and_file_write() {
        use crate::junit::{render_junit_xml, write_junit_xml};
        let xml_empty = render_junit_xml("empty-suite", 0, &[]);
        assert!(xml_empty.contains("tests=\"0\" failures=\"0\" skipped=\"0\""));

        let outcomes = vec![
            TestCaseOutcome {
                classname: "pkg.A".into(),
                name: "skip_me".into(),
                status: TestStatus::Skipped,
                duration_ms: 0,
                failure_message: None,
                stdout: String::new(),
            },
            TestCaseOutcome {
                classname: "pkg.B".into(),
                name: "pass_me".into(),
                status: TestStatus::Passed,
                duration_ms: 42,
                failure_message: None,
                stdout: "line1\nline2".into(),
            },
        ];
        let path = std::env::temp_dir().join(format!("ordovm_junit_{}.xml", std::process::id()));
        write_junit_xml(&path, "mixed-suite", 42, &outcomes).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("skipped=\"1\""));
        assert!(content.contains("<skipped/>"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn suite_summary_all_passed_false_when_any_failed() {
        let s = CiRunSummary {
            suite_name: "s".into(),
            workers: 1,
            boot_ms: 50,
            snapshot_resident_mib: 50.0,
            reset_count: 1,
            avg_reset_us: 3000,
            guest_ram_used_kb: 32000,
            total_ms: 100,
            passed: 1,
            failed: 1,
            skipped: 0,
            cases: vec![],
        };
        assert!(!s.all_passed());
    }
}
