//! Kernel configuration for Android guests on OrdoVM.
//!
//! Applied on top of `x86_64_defconfig`. Everything OrdoVM and Android need is built in
//! (no initramfs module loading), the C binder driver is used, and the config is embedded
//! (`IKCONFIG`) with a gzip-compressed image so `ordovm kernel-check` can inspect it.

use ordovm_boot::kconfig::KernelConfig;

/// `(option without CONFIG_, value)` pairs merged into the kernel `.config`.
pub const ANDROID_KERNEL_FRAGMENT: &[(&str, &str)] = &[
    // Identity, inspection, build speed.
    ("LOCALVERSION", "\"-ordovm-android\""),
    ("LOCALVERSION_AUTO", "n"),
    ("KERNEL_GZIP", "y"),
    ("IKCONFIG", "y"),
    ("IKCONFIG_PROC", "y"),
    ("DEBUG_INFO_NONE", "y"),
    // Binder (C driver) with binderfs.
    ("ANDROID_BINDER_IPC", "y"),
    ("ANDROID_BINDERFS", "y"),
    ("ANDROID_BINDER_DEVICES", "\"binder,hwbinder,vndbinder\""),
    // Shared memory, graphics buffers and fences used by the Android framework.
    ("SHMEM", "y"),
    ("TMPFS", "y"),
    ("TMPFS_POSIX_ACL", "y"),
    ("MEMFD_CREATE", "y"),
    ("DMABUF_HEAPS", "y"),
    ("DMABUF_HEAPS_SYSTEM", "y"),
    ("SYNC_FILE", "y"),
    ("SW_SYNC", "y"),
    ("UDMABUF", "y"),
    // OrdoVM VirtIO-MMIO devices.
    ("VIRTIO", "y"),
    ("VIRTIO_MENU", "y"),
    ("VIRTIO_MMIO", "y"),
    ("VIRTIO_MMIO_CMDLINE_DEVICES", "y"),
    ("VIRTIO_BLK", "y"),
    ("VIRTIO_CONSOLE", "y"),
    ("VIRTIO_NET", "y"),
    ("VIRTIO_INPUT", "y"),
    // Sound for Linux desktops, from the virtual card only.
    ("SOUND", "y"),
    ("SND", "y"),
    ("SND_VIRTIO", "y"),
    ("SND_HRTIMER", "y"),
    ("SND_DRIVERS", "n"),
    ("SND_PCI", "n"),
    ("SND_HDA_INTEL", "n"),
    ("SND_SOC", "n"),
    ("DRM", "y"),
    ("DRM_VIRTIO_GPU", "y"),
    ("NET_9P", "y"),
    ("NET_9P_VIRTIO", "y"),
    ("9P_FS", "y"),
    ("9P_FS_POSIX_ACL", "y"),
    ("INPUT_EVDEV", "y"),
    ("INPUT_UINPUT", "y"),
    // Memory pressure: Android swaps to compressed RAM.
    ("SWAP", "y"),
    ("ZSMALLOC", "y"),
    ("ZRAM", "y"),
    ("ZRAM_BACKEND_LZ4", "y"),
    ("ZRAM_DEF_COMP_LZ4", "y"),
    // Better choice of what to swap out, as on Android's own kernels.
    ("LRU_GEN", "y"),
    ("LRU_GEN_ENABLED", "y"),
    // Lets the guest tell the host which memory it does not use.
    ("VIRTIO_BALLOON", "y"),
    // As Android's own kernels; every tick costs the host a VM entry.
    ("HZ_250", "y"),
    ("HZ_1000", "n"),
    // Hardware that no OrdoVM guest has: code and tables would only take memory.
    ("DRM_I915", "n"),
    ("ATA", "n"),
    ("MD", "n"),
    ("ETHERNET", "n"),
    ("WLAN", "n"),
    ("USB_SUPPORT", "n"),
    ("PCCARD", "n"),
    ("NFS_FS", "n"),
    ("HIBERNATION", "n"),
    ("PROFILING", "n"),
    // Filesystems.
    ("DEVTMPFS", "y"),
    ("DEVTMPFS_MOUNT", "y"),
    ("EXT4_FS", "y"),
    ("EXT4_FS_POSIX_ACL", "y"),
    ("EXT4_FS_SECURITY", "y"),
    ("FUSE_FS", "y"),
    ("OVERLAY_FS", "y"),
    ("EROFS_FS", "y"),
    // Security: Android init expects SELinux (booted permissive), seccomp for zygote.
    ("SECURITY", "y"),
    ("SECURITY_SELINUX", "y"),
    ("SECURITY_SELINUX_BOOTPARAM", "y"),
    ("AUDIT", "y"),
    ("SECCOMP", "y"),
    ("SECCOMP_FILTER", "y"),
    // Process management: cgroups, BPF (netd), pressure stall info (lmkd).
    ("CGROUPS", "y"),
    ("MEMCG", "y"),
    ("CPUSETS", "y"),
    // Android 12 mounts cpuset and memcg as cgroup v1 hierarchies; since 6.12 the v1
    // controllers are separate options and off by default ("No such device" otherwise).
    ("CPUSETS_V1", "y"),
    ("MEMCG_V1", "y"),
    ("CGROUP_SCHED", "y"),
    ("CGROUP_FREEZER", "y"),
    ("CGROUP_BPF", "y"),
    ("BPF_SYSCALL", "y"),
    ("BPF_JIT", "y"),
    ("PSI", "y"),
    ("NAMESPACES", "y"),
    // Networking used by netd. netd gives every network its own routing table and installs
    // IPv4 and IPv6 policy rules together: without IPv6 policy routing the whole setup fails
    // and eth0 never gets a usable route (no internet, no inbound adb).
    ("IPV6", "y"),
    ("IP_ADVANCED_ROUTER", "y"),
    ("IP_MULTIPLE_TABLES", "y"),
    ("IPV6_MULTIPLE_TABLES", "y"),
    ("IPV6_SUBTREES", "y"),
    ("IPV6_ROUTER_PREF", "y"),
    ("IPV6_ROUTE_INFO", "y"),
    ("IPV6_OPTIMISTIC_DAD", "y"),
    // Socket destruction on network changes (netd SockDiag).
    ("INET_DIAG", "y"),
    ("INET_UDP_DIAG", "y"),
    ("INET_DIAG_DESTROY", "y"),
    // IPsec (netd IpSecService).
    ("XFRM_USER", "y"),
    ("NET_KEY", "y"),
    ("INET_ESP", "y"),
    ("INET6_ESP", "y"),
    ("XFRM_INTERFACE", "y"),
    // Traffic control used by netd and clatd BPF programs.
    ("NET_SCHED", "y"),
    ("NET_SCH_INGRESS", "y"),
    ("NET_SCH_HTB", "y"),
    ("NET_CLS_ACT", "y"),
    ("NET_CLS_BPF", "y"),
    ("NET_CLS_U32", "y"),
    ("NET_ACT_BPF", "y"),
    ("TUN", "y"),
    ("NETFILTER", "y"),
    // xt matches netd relies on (bpf, owner, quota, mark) depend on NETFILTER_ADVANCED, and
    // since 6.13 the iptables tables require the legacy xtables backend, which Android's
    // `iptables` uses.
    ("NETFILTER_ADVANCED", "y"),
    ("NETFILTER_XTABLES_LEGACY", "y"),
    ("IP_NF_IPTABLES_LEGACY", "y"),
    ("IP6_NF_IPTABLES_LEGACY", "y"),
    ("NF_CONNTRACK", "y"),
    ("NF_NAT", "y"),
    ("NETFILTER_XTABLES", "y"),
    ("NETFILTER_XT_MATCH_BPF", "y"),
    ("NETFILTER_XT_MATCH_OWNER", "y"),
    ("NETFILTER_XT_MATCH_QUOTA", "y"),
    ("NETFILTER_XT_MATCH_MARK", "y"),
    ("NETFILTER_XT_TARGET_MARK", "y"),
    ("NETFILTER_XT_CONNMARK", "y"),
    ("NETFILTER_XT_MATCH_COMMENT", "y"),
    ("NETFILTER_XT_MATCH_CONNTRACK", "y"),
    ("NETFILTER_XT_MATCH_STATE", "y"),
    ("NETFILTER_XT_MATCH_LENGTH", "y"),
    ("NETFILTER_XT_MATCH_LIMIT", "y"),
    ("NETFILTER_XT_MATCH_PKTTYPE", "y"),
    ("NETFILTER_XT_MATCH_POLICY", "y"),
    ("NETFILTER_XT_MATCH_U32", "y"),
    ("NETFILTER_XT_MATCH_IPRANGE", "y"),
    ("NETFILTER_XT_MATCH_MAC", "y"),
    ("NETFILTER_XT_MATCH_SOCKET", "y"),
    ("NETFILTER_XT_MATCH_STATISTIC", "y"),
    ("NETFILTER_XT_MATCH_HASHLIMIT", "y"),
    ("NETFILTER_XT_TARGET_CLASSIFY", "y"),
    ("NETFILTER_XT_TARGET_IDLETIMER", "y"),
    ("NETFILTER_XT_TARGET_NFLOG", "y"),
    ("NETFILTER_XT_TARGET_NFQUEUE", "y"),
    ("NETFILTER_XT_TARGET_TCPMSS", "y"),
    ("NETFILTER_XT_TARGET_TPROXY", "y"),
    ("NETFILTER_XT_TARGET_CT", "y"),
    ("IP_NF_TARGET_REJECT", "y"),
    ("IP_NF_TARGET_MASQUERADE", "y"),
    ("IP6_NF_TARGET_REJECT", "y"),
    ("IP_NF_IPTABLES", "y"),
    ("IP_NF_FILTER", "y"),
    ("IP_NF_MANGLE", "y"),
    ("IP_NF_RAW", "y"),
    ("IP_NF_NAT", "y"),
    ("IP6_NF_IPTABLES", "y"),
    ("IP6_NF_FILTER", "y"),
    ("IP6_NF_MANGLE", "y"),
    ("IP6_NF_RAW", "y"),
    // Sandboxes inside of Linux: browsers shut their pages in with user namespaces, and Docker
    // and Podman need a network of their own for every container and limits for its processor time.
    ("USER_NS", "y"),
    ("VETH", "y"),
    ("BRIDGE", "y"),
    ("BRIDGE_NETFILTER", "y"),
    ("CFS_BANDWIDTH", "y"),
    ("NF_TABLES", "y"),
    ("NF_TABLES_INET", "y"),
    ("NFT_CT", "y"),
    ("NFT_NAT", "y"),
    ("NFT_MASQ", "y"),
    ("NFT_REJECT", "y"),
    ("NFT_LIMIT", "y"),
    ("NFT_FIB_IPV4", "y"),
    ("NFT_FIB_IPV6", "y"),
    ("NFT_FIB_INET", "y"),
    ("NFT_COMPAT", "y"),
    ("NETFILTER_XT_MATCH_ADDRTYPE", "y"),
    ("NETFILTER_XT_MATCH_CGROUP", "y"),
    ("NETFILTER_XT_MATCH_CONNMARK", "y"),
    ("NETFILTER_XT_MATCH_MULTIPORT", "y"),
    ("NETFILTER_XT_MATCH_PHYSDEV", "y"),
    ("NETFILTER_XT_TARGET_CHECKSUM", "y"),
    ("NETFILTER_XT_TARGET_CONNMARK", "y"),
    ("NETFILTER_XT_TARGET_REDIRECT", "y"),
    ("IP6_NF_NAT", "y"),
    ("IP6_NF_TARGET_MASQUERADE", "y"),
    ("NFT_HASH", "y"),
    ("NFT_NUMGEN", "y"),
    ("NFT_REDIR", "y"),
    ("VLAN_8021Q", "y"),
    ("BRIDGE_VLAN_FILTERING", "y"),
    ("MACVLAN", "y"),
    ("IPVLAN", "y"),
    ("VXLAN", "y"),
    ("DUMMY", "y"),
    ("BLK_DEV_THROTTLING", "y"),
    // Firewalls (ufw, firewalld) and a VPN.
    ("NETFILTER_XT_MATCH_CONNBYTES", "y"),
    ("NETFILTER_XT_MATCH_CONNLIMIT", "y"),
    ("NETFILTER_XT_MATCH_DSCP", "y"),
    ("NETFILTER_XT_MATCH_ECN", "y"),
    ("NETFILTER_XT_MATCH_HELPER", "y"),
    ("NETFILTER_XT_MATCH_STRING", "y"),
    ("NETFILTER_XT_MATCH_TIME", "y"),
    ("IP6_NF_MATCH_AH", "y"),
    ("IP6_NF_MATCH_EUI64", "y"),
    ("IP6_NF_MATCH_FRAG", "y"),
    ("IP6_NF_MATCH_MH", "y"),
    ("IP6_NF_MATCH_OPTS", "y"),
    ("IP6_NF_MATCH_RT", "y"),
    ("NETFILTER_XT_MATCH_HL", "y"),
    ("NETFILTER_XT_MATCH_RECENT", "y"),
    ("NETFILTER_XT_MATCH_TCPMSS", "y"),
    ("NETFILTER_XT_TARGET_LOG", "y"),
    ("IP_NF_MATCH_RPFILTER", "y"),
    ("IP6_NF_MATCH_RPFILTER", "y"),
    ("NF_LOG_IPV4", "y"),
    ("NF_LOG_IPV6", "y"),
    ("NF_CONNTRACK_EVENTS", "y"),
    ("NF_CONNTRACK_ZONES", "y"),
    ("NFT_CONNLIMIT", "y"),
    ("NFT_LOG", "y"),
    ("NFT_QUOTA", "y"),
    ("IP_SET", "y"),
    ("IP_SET_HASH_IP", "y"),
    ("IP_SET_HASH_NET", "y"),
    ("NETFILTER_XT_SET", "y"),
    ("WIREGUARD", "y"),
    // Packages of snap, such as Ubuntu's Firefox.
    ("SQUASHFS", "y"),
    ("SQUASHFS_XATTR", "y"),
    ("SQUASHFS_LZO", "y"),
    ("SQUASHFS_XZ", "y"),
    ("SQUASHFS_ZSTD", "y"),
];

/// Render the fragment in Kconfig `.config` syntax.
pub fn render_fragment() -> String {
    let mut out = String::from("# OrdoVM Android guest kernel fragment (generated)\n");
    for (name, value) in ANDROID_KERNEL_FRAGMENT {
        if *value == "n" {
            out.push_str(&format!("# CONFIG_{name} is not set\n"));
        } else {
            out.push_str(&format!("CONFIG_{name}={value}\n"));
        }
    }
    out
}

/// Check that the resolved `.config` really contains every fragment value. Kconfig silently
/// drops options whose dependencies are unmet, so this catches problems before a long build.
/// Returns the list of `(option, wanted, got)` mismatches.
pub fn fragment_mismatches(cfg: &KernelConfig) -> Vec<(String, String, String)> {
    ANDROID_KERNEL_FRAGMENT
        .iter()
        .filter_map(|(name, wanted)| {
            let wanted = wanted.trim_matches('"');
            let got = cfg.value(name).unwrap_or("n");
            (got != wanted).then(|| (name.to_string(), wanted.to_string(), got.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordovm_boot::kconfig::ANDROID_REQUIREMENTS;

    #[test]
    fn fragment_renders_and_round_trips_through_the_parser() {
        let text = render_fragment();
        assert!(text.contains("CONFIG_ANDROID_BINDER_IPC=y\n"));
        assert!(text.contains("# CONFIG_LOCALVERSION_AUTO is not set\n"));
        let cfg = KernelConfig::parse(&text);
        assert!(fragment_mismatches(&cfg).is_empty());
    }

    #[test]
    fn fragment_covers_every_android_requirement_as_built_in() {
        for req in ANDROID_REQUIREMENTS {
            let covered = req.options.iter().any(|opt| {
                ANDROID_KERNEL_FRAGMENT
                    .iter()
                    .any(|(name, value)| name == opt && *value == "y")
            });
            assert!(
                covered,
                "fragment does not build in {:?} ({})",
                req.options,
                req.why
            );
        }
    }

    #[test]
    fn dropped_options_are_reported() {
        let cfg = KernelConfig::parse("CONFIG_ANDROID_BINDER_IPC=y\n");
        let missing = fragment_mismatches(&cfg);
        assert!(missing.iter().any(|(n, w, g)| n == "ANDROID_BINDERFS" && w == "y" && g == "n"));
        assert!(!missing.iter().any(|(n, _, _)| n == "ANDROID_BINDER_IPC"));
    }
}
