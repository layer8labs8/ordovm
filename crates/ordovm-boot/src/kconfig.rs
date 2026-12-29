//! Kernel configuration inspection: extracts the embedded `.config` (`CONFIG_IKCONFIG`) from a
//! `bzImage` or `vmlinux` and checks whether the kernel can host an Android userspace on
//! OrdoVM's virtual hardware.

use std::collections::BTreeMap;
use std::io::Read;

use flate2::read::GzDecoder;

use crate::BootError;

const IKCFG_START: &[u8] = b"IKCFG_ST";
const IKCFG_END: &[u8] = b"IKCFG_ED";
const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b];

/// Parsed kernel `.config`: option name (without `CONFIG_`) -> value (`y`, `m`, `n`, string).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KernelConfig {
    options: BTreeMap<String, String>,
}

/// State of one kernel option as relevant for boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionState {
    BuiltIn,
    Module,
    Missing,
}

impl KernelConfig {
    /// Parse `.config` text (`CONFIG_X=y`, `# CONFIG_X is not set`).
    pub fn parse(text: &str) -> Self {
        let mut options = BTreeMap::new();
        for line in text.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("# CONFIG_") {
                if let Some(name) = rest.strip_suffix(" is not set") {
                    options.insert(name.to_string(), "n".to_string());
                }
            } else if let Some(rest) = line.strip_prefix("CONFIG_") {
                if let Some((name, value)) = rest.split_once('=') {
                    options.insert(name.to_string(), value.trim_matches('"').to_string());
                }
            }
        }
        Self { options }
    }

    pub fn len(&self) -> usize {
        self.options.len()
    }

    pub fn is_empty(&self) -> bool {
        self.options.is_empty()
    }

    /// All options as `(name, value)` in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.options.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn value(&self, name: &str) -> Option<&str> {
        self.options.get(name).map(String::as_str)
    }

    pub fn state(&self, name: &str) -> OptionState {
        match self.value(name) {
            Some("y") => OptionState::BuiltIn,
            Some("m") => OptionState::Module,
            Some("n") | None => OptionState::Missing,
            // Non-tristate values (numbers, strings) mean the option exists.
            Some(_) => OptionState::BuiltIn,
        }
    }
}

/// Decompress the protected-mode payload of a `bzImage` (or pass a raw `vmlinux` through).
pub fn decompress_vmlinux(image: &[u8]) -> Result<Vec<u8>, BootError> {
    if image.starts_with(b"\x7fELF") {
        return Ok(image.to_vec());
    }
    if image.len() < 0x250 || &image[0x202..0x206] != b"HdrS" {
        return Err(BootError::InvalidImage("neither a bzImage nor an ELF vmlinux".into()));
    }
    let setup_sects = match image[0x1f1] {
        0 => 4usize,
        n => n as usize,
    };
    let payload_offset = u32::from_le_bytes(image[0x248..0x24c].try_into().unwrap()) as usize;
    let payload_length = u32::from_le_bytes(image[0x24c..0x250].try_into().unwrap()) as usize;
    let start = (setup_sects + 1) * 512 + payload_offset;
    let payload = image
        .get(start..start.saturating_add(payload_length))
        .ok_or_else(|| BootError::InvalidImage("bzImage payload out of bounds".into()))?;

    let compression = match payload {
        p if p.starts_with(GZIP_MAGIC) => "gzip",
        p if p.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) => "zstd",
        p if p.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0x00]) => "xz",
        p if p.starts_with(b"BZh") => "bzip2",
        p if p.starts_with(&[0x02, 0x21, 0x4c, 0x18]) => "lz4",
        p if p.starts_with(&[0x5d, 0x00, 0x00]) => "lzma",
        p if p.starts_with(&[0x89, b'L', b'Z', b'O']) => "lzo",
        _ => "unknown",
    };
    if compression != "gzip" {
        return Err(BootError::InvalidImage(format!(
            "kernel payload uses {compression} compression; only gzip is supported for config inspection"
        )));
    }
    let mut out = Vec::with_capacity(payload_length * 4);
    // The payload may carry trailing bytes (e.g. the decompressed size); stop at stream end.
    GzDecoder::new(payload)
        .read_to_end(&mut out)
        .map_err(|e| BootError::InvalidImage(format!("gzip payload: {e}")))?;
    Ok(out)
}

/// Extract the embedded kernel configuration. `Ok(None)` means the kernel was built without
/// `CONFIG_IKCONFIG`.
pub fn extract_kernel_config(image: &[u8]) -> Result<Option<KernelConfig>, BootError> {
    Ok(kernel_config_text(image)?.map(|text| KernelConfig::parse(&text)))
}

/// The same as the file `.config` that the kernel was built with.
pub fn kernel_config_text(image: &[u8]) -> Result<Option<String>, BootError> {
    let vmlinux = decompress_vmlinux(image)?;
    let Some(start) = find(&vmlinux, IKCFG_START) else {
        return Ok(None);
    };
    let body = &vmlinux[start + IKCFG_START.len()..];
    let end = find(body, IKCFG_END).unwrap_or(body.len());
    let mut text = String::new();
    GzDecoder::new(&body[..end])
        .read_to_string(&mut text)
        .map_err(|e| BootError::InvalidImage(format!("embedded config: {e}")))?;
    Ok(Some(text))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// How important a kernel feature is for running Android on OrdoVM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// Android or OrdoVM cannot work without it.
    Required,
    /// Something important degrades or needs a workaround without it.
    Recommended,
}

/// One requirement: any of `options` satisfies it.
#[derive(Debug, Clone, Copy)]
pub struct Requirement {
    pub options: &'static [&'static str],
    pub need: Need,
    pub why: &'static str,
}

/// Kernel features an Android userspace (Redroid-style, booted as PID 1) needs on OrdoVM.
pub const ANDROID_REQUIREMENTS: &[Requirement] = &[
    Requirement { options: &["ANDROID_BINDER_IPC"], need: Need::Required, why: "binder IPC (servicemanager, every Android service)" },
    Requirement { options: &["ANDROID_BINDERFS"], need: Need::Required, why: "binderfs to create /dev/binder, hwbinder, vndbinder" },
    Requirement { options: &["MEMFD_CREATE"], need: Need::Required, why: "memfd shared memory (replaces ashmem on Android 12+)" },
    Requirement { options: &["SECCOMP_FILTER"], need: Need::Required, why: "seccomp filters installed by zygote and media services" },
    Requirement { options: &["DEVTMPFS"], need: Need::Required, why: "device nodes before Android ueventd starts" },
    Requirement { options: &["EXT4_FS"], need: Need::Required, why: "Android rootfs on the VirtIO-Blk disk" },
    Requirement { options: &["VIRTIO_MMIO"], need: Need::Required, why: "OrdoVM exposes every device over VirtIO-MMIO" },
    Requirement { options: &["VIRTIO_BLK"], need: Need::Required, why: "/dev/vda root disk" },
    Requirement { options: &["VIRTIO_CONSOLE"], need: Need::Required, why: "/dev/hvc0 host <-> ordovm-guestd RPC" },
    Requirement { options: &["TMPFS"], need: Need::Required, why: "/dev, /mnt and /apex mounts" },
    Requirement { options: &["CGROUPS"], need: Need::Required, why: "Android init and lmkd process groups" },
    Requirement { options: &["SECURITY_SELINUX"], need: Need::Recommended, why: "Android init expects SELinux (permissive mode is fine)" },
    Requirement { options: &["BPF_SYSCALL"], need: Need::Recommended, why: "netd / traffic accounting BPF programs (Android 12+)" },
    Requirement { options: &["CGROUP_BPF"], need: Need::Recommended, why: "BPF socket filters attached by netd" },
    Requirement { options: &["VIRTIO_NET"], need: Need::Recommended, why: "networking through the NAT engine" },
    Requirement { options: &["IP_MULTIPLE_TABLES"], need: Need::Recommended, why: "netd per-network IPv4 routing tables" },
    Requirement { options: &["IPV6_MULTIPLE_TABLES"], need: Need::Recommended, why: "netd per-network IPv6 policy rules (without them eth0 gets no route)" },
    Requirement { options: &["VIRTIO_INPUT"], need: Need::Recommended, why: "raw touch/keys fallback for AI agents" },
    Requirement { options: &["DRM_VIRTIO_GPU"], need: Need::Recommended, why: "virtio-gpu framebuffer (otherwise screencap only)" },
    Requirement { options: &["FUSE_FS"], need: Need::Recommended, why: "/sdcard emulated storage" },
    Requirement { options: &["NET_9P_VIRTIO"], need: Need::Recommended, why: "host shared folders (APK drop-in)" },
    Requirement { options: &["PSI"], need: Need::Recommended, why: "lmkd memory pressure events" },
    Requirement { options: &["IKCONFIG"], need: Need::Recommended, why: "lets this check run on future builds" },
];

/// Result of checking one requirement.
#[derive(Debug, Clone)]
pub struct RequirementResult {
    pub requirement: Requirement,
    /// Best state among the alternative options and the option that provided it.
    pub state: OptionState,
    pub option: &'static str,
}

/// Overall readiness of a kernel for Android on OrdoVM.
#[derive(Debug, Clone)]
pub struct AndroidReadiness {
    pub results: Vec<RequirementResult>,
}

impl AndroidReadiness {
    pub fn check(cfg: &KernelConfig) -> Self {
        let results = ANDROID_REQUIREMENTS
            .iter()
            .map(|req| {
                let mut best = (OptionState::Missing, req.options[0]);
                for &opt in req.options {
                    let st = cfg.state(opt);
                    let rank = |s: OptionState| match s {
                        OptionState::BuiltIn => 2,
                        OptionState::Module => 1,
                        OptionState::Missing => 0,
                    };
                    if rank(st) > rank(best.0) {
                        best = (st, opt);
                    }
                }
                RequirementResult {
                    requirement: *req,
                    state: best.0,
                    option: best.1,
                }
            })
            .collect();
        Self { results }
    }

    /// Required features that are completely absent.
    pub fn missing_required(&self) -> Vec<&RequirementResult> {
        self.results
            .iter()
            .filter(|r| r.requirement.need == Need::Required && r.state == OptionState::Missing)
            .collect()
    }

    /// Features only available as loadable modules (must be loaded before Android starts).
    pub fn modules_needed(&self) -> Vec<&RequirementResult> {
        self.results
            .iter()
            .filter(|r| r.state == OptionState::Module)
            .collect()
    }

    pub fn is_ready(&self) -> bool {
        self.missing_required().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    /// Build a minimal bzImage whose gzip payload is a fake vmlinux embedding `config`.
    fn fake_bzimage(config: &str) -> Vec<u8> {
        let mut vmlinux = b"\x7fELF-fake-kernel-text".to_vec();
        vmlinux.extend_from_slice(IKCFG_START);
        vmlinux.extend_from_slice(&gzip(config.as_bytes()));
        vmlinux.extend_from_slice(IKCFG_END);
        vmlinux.extend_from_slice(b"more-kernel-data");
        let payload = gzip(&vmlinux);

        let setup_sects = 1usize;
        let mut img = vec![0u8; (setup_sects + 1) * 512];
        img[0x1f1] = setup_sects as u8;
        img[0x202..0x206].copy_from_slice(b"HdrS");
        img[0x248..0x24c].copy_from_slice(&0u32.to_le_bytes());
        img[0x24c..0x250].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        img.extend_from_slice(&payload);
        img.extend_from_slice(&[0u8; 4]); // trailing decompressed-size field
        img
    }

    #[test]
    fn parses_values_modules_and_not_set_lines() {
        let cfg = KernelConfig::parse(
            "CONFIG_A=y\nCONFIG_B=m\n# CONFIG_C is not set\nCONFIG_D=\"str\"\nCONFIG_E=42\n",
        );
        assert_eq!(cfg.state("A"), OptionState::BuiltIn);
        assert_eq!(cfg.state("B"), OptionState::Module);
        assert_eq!(cfg.state("C"), OptionState::Missing);
        assert_eq!(cfg.state("Z"), OptionState::Missing);
        assert_eq!(cfg.value("D"), Some("str"));
        assert_eq!(cfg.state("E"), OptionState::BuiltIn);
    }

    #[test]
    fn extracts_embedded_config_from_bzimage() {
        let img = fake_bzimage("CONFIG_ANDROID_BINDER_IPC=m\nCONFIG_EXT4_FS=y\n");
        let cfg = extract_kernel_config(&img).unwrap().expect("config present");
        assert_eq!(cfg.state("ANDROID_BINDER_IPC"), OptionState::Module);
        assert_eq!(cfg.state("EXT4_FS"), OptionState::BuiltIn);
    }

    #[test]
    fn readiness_flags_missing_binder_and_module_only_features() {
        let without = KernelConfig::parse("CONFIG_EXT4_FS=y\nCONFIG_VIRTIO_MMIO=y\n");
        let r = AndroidReadiness::check(&without);
        assert!(!r.is_ready());
        assert!(r.missing_required().iter().any(|x| x.option == "ANDROID_BINDER_IPC"));

        let all_required: String = ANDROID_REQUIREMENTS
            .iter()
            .filter(|q| q.need == Need::Required)
            .map(|q| format!("CONFIG_{}=y\n", q.options[0]))
            .collect::<String>()
            .replace("CONFIG_ANDROID_BINDER_IPC=y", "CONFIG_ANDROID_BINDER_IPC=m");
        let r = AndroidReadiness::check(&KernelConfig::parse(&all_required));
        assert!(r.is_ready());
        assert_eq!(r.modules_needed().len(), 1);
    }

    #[test]
    fn kernel_without_ikconfig_returns_none() {
        let payload = gzip(b"\x7fELF-no-config-here");
        let mut img = vec![0u8; 1024];
        img[0x1f1] = 1;
        img[0x202..0x206].copy_from_slice(b"HdrS");
        img[0x24c..0x250].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        img.extend_from_slice(&payload);
        assert!(extract_kernel_config(&img).unwrap().is_none());
    }
}
