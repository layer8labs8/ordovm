//! Pure-Rust Android/Linux rootfs image manager, HTTPS/OCI puller,
//! USTAR/PAX tar/gzip -> CPIO initramfs converter, and "Alpine Android" AOSP Stripper.

pub mod ext4;
pub mod http;
pub mod installed;
pub mod iso9660;
pub mod oci;

use ordovm_boot::CpioBuilder;
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Metadata for a built-in official x86_64 Linux OS image available for 1-click download.
#[derive(Debug, Clone, Copy)]
pub struct OsCatalogEntry {
    pub id: &'static str,
    pub display_name: &'static str,
    pub url: &'static str,
    pub cache_filename: &'static str,
    pub initrd_filename: &'static str,
    pub default_ram_mib: usize,
    pub default_disk_mib: u64,
    pub supports_ext4_rootfs: bool,
    pub is_alpine: bool,
}

/// Built-in verified official x86_64 Linux OS Catalog (direct `.tar.gz` rootfs images).
pub const OS_CATALOG: &[OsCatalogEntry] = &[
    OsCatalogEntry {
        id: "ubuntu-24",
        display_name: "Ubuntu 24.04.3 LTS (Noble Numbat)",
        url: DEFAULT_UBUNTU_BASE_URL,
        cache_filename: "ubuntu-base-24.04.3-amd64.tar.gz",
        initrd_filename: "ubuntu-initrd.cpio.gz",
        default_ram_mib: 256,
        default_disk_mib: 512,
        supports_ext4_rootfs: true,
        is_alpine: false,
    },
    OsCatalogEntry {
        id: "ubuntu-26",
        display_name: "Ubuntu 26.04.1 LTS (Resolute Raccoon)",
        url: "https://cdimage.ubuntu.com/ubuntu-base/releases/26.04/release/ubuntu-base-26.04.1-base-amd64.tar.gz",
        cache_filename: "ubuntu-base-26.04.1-amd64.tar.gz",
        initrd_filename: "ubuntu26-initrd.cpio.gz",
        default_ram_mib: 256,
        default_disk_mib: 512,
        supports_ext4_rootfs: true,
        is_alpine: false,
    },
    OsCatalogEntry {
        id: "ubuntu-22",
        display_name: "Ubuntu 22.04.5 LTS (Jammy Jellyfish)",
        url: "https://cdimage.ubuntu.com/ubuntu-base/releases/22.04/release/ubuntu-base-22.04.5-base-amd64.tar.gz",
        cache_filename: "ubuntu-base-22.04.5-amd64.tar.gz",
        initrd_filename: "ubuntu22-initrd.cpio.gz",
        default_ram_mib: 256,
        default_disk_mib: 512,
        supports_ext4_rootfs: true,
        is_alpine: false,
    },
    OsCatalogEntry {
        id: "debian-13",
        display_name: "Debian 13 (Trixie)",
        url: "https://raw.githubusercontent.com/debuerreotype/docker-debian-artifacts/dist-amd64/trixie/oci/blobs/rootfs.tar.gz",
        cache_filename: "debian-13-trixie-amd64.tar.gz",
        initrd_filename: "debian13-initrd.cpio.gz",
        default_ram_mib: 384,
        default_disk_mib: 512,
        supports_ext4_rootfs: true,
        is_alpine: false,
    },
    OsCatalogEntry {
        id: "debian-12",
        display_name: "Debian 12 (Bookworm)",
        url: "https://raw.githubusercontent.com/debuerreotype/docker-debian-artifacts/dist-amd64/bookworm/oci/blobs/rootfs.tar.gz",
        cache_filename: "debian-12-bookworm-amd64.tar.gz",
        initrd_filename: "debian12-initrd.cpio.gz",
        default_ram_mib: 384,
        default_disk_mib: 512,
        supports_ext4_rootfs: true,
        is_alpine: false,
    },
    OsCatalogEntry {
        id: "fedora-45",
        display_name: "Fedora 45",
        url: "oci://registry.fedoraproject.org/fedora:45",
        cache_filename: "fedora-45-amd64.tar.gz",
        initrd_filename: "fedora45-initrd.cpio.gz",
        default_ram_mib: 512,
        default_disk_mib: 1024,
        supports_ext4_rootfs: true,
        is_alpine: false,
    },
    OsCatalogEntry {
        id: "alpine-3.21",
        display_name: "Alpine Linux 3.21.3 (Ultra-Light ~4 MiB)",
        url: DEFAULT_ALPINE_MINIROOTFS_URL,
        cache_filename: "alpine-minirootfs.tar.gz",
        initrd_filename: "alpine-initrd.cpio.gz",
        default_ram_mib: 128,
        default_disk_mib: 64,
        supports_ext4_rootfs: false,
        is_alpine: true,
    },
    OsCatalogEntry {
        id: "alpine-3.20",
        display_name: "Alpine Linux 3.20.6 (LTS ~4 MiB)",
        url: "https://dl-cdn.alpinelinux.org/alpine/v3.20/releases/x86_64/alpine-minirootfs-3.20.6-x86_64.tar.gz",
        cache_filename: "alpine-3.20.6-minirootfs.tar.gz",
        initrd_filename: "alpine320-initrd.cpio.gz",
        default_ram_mib: 128,
        default_disk_mib: 64,
        supports_ext4_rootfs: false,
        is_alpine: true,
    },
];

pub fn find_catalog_entry(id: &str) -> Option<&'static OsCatalogEntry> {
    let key = id.trim().to_ascii_lowercase();
    OS_CATALOG.iter().find(|e| e.id == key)
}

/// Distro-agnostic PID 1 `/init` entrypoint for Debian, Ubuntu, Kali, Arch, Fedora, Void, or custom rootfs images.
pub const GENERIC_LINUX_INIT_SCRIPT: &str = "\
#!/bin/sh
# `setup.sh` has made this a complete system.
if [ -f /etc/ordovm-systemd ] && [ -x /lib/systemd/systemd ]; then
    exec /lib/systemd/systemd
fi
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
mount -t proc proc /proc 2>/dev/null
mount -t sysfs sysfs /sys 2>/dev/null
mount -t devtmpfs devtmpfs /dev 2>/dev/null
mount -o remount,rw / 2>/dev/null || true
mkdir -p /dev/pts /dev/shm /tmp /tmp/.X11-unix /run /mnt/vda /mnt/host /etc /usr/local/sbin
mount -t devpts devpts /dev/pts 2>/dev/null
mount -t tmpfs tmpfs /dev/shm 2>/dev/null
chmod 1777 /dev/shm 2>/dev/null
mount -t tmpfs tmpfs /tmp 2>/dev/null
mkdir -p /tmp/.X11-unix
chmod 1777 /tmp /tmp/.X11-unix 2>/dev/null
mount -t tmpfs tmpfs /run 2>/dev/null
if grep -q 'ordovm_provision_ext4=1' /proc/cmdline 2>/dev/null; then
    echo '[ordovm-init] Formatting /dev/vda as persistent ext4 root disk...'
    if command -v mkfs.ext4 >/dev/null 2>&1; then
        mkfs.ext4 -q -F -E nodiscard,lazy_itable_init=1,lazy_journal_init=1 /dev/vda || mkfs.ext4 -q -F /dev/vda
    elif command -v mke2fs >/dev/null 2>&1; then
        mke2fs -t ext4 -q -F -E nodiscard,lazy_itable_init=1,lazy_journal_init=1 /dev/vda || mke2fs -t ext4 -q -F /dev/vda || mke2fs -q -F /dev/vda
    fi
    # Without a tool of its own it takes the empty file system that OrdoVM has made outside.
    if ! mount -t ext4 /dev/vda /mnt/vda 2>/dev/null && ! mount /dev/vda /mnt/vda 2>/dev/null; then
        echo '[ordovm-init] ERROR: failed to mount /dev/vda'
        /usr/local/bin/ordovm-guestd --poweroff
        sleep 2
    fi
    for item in /*; do
        case \"$item\" in
            /proc|/sys|/dev|/tmp|/run|/mnt|/lost+found) ;;
            *) cp -a \"$item\" /mnt/vda/ 2>/dev/null || true ;;
        esac
    done
    mkdir -p /mnt/vda/proc /mnt/vda/sys /mnt/vda/dev /mnt/vda/dev/pts /mnt/vda/tmp /mnt/vda/run /mnt/vda/mnt/vda /mnt/vda/mnt/host
    chmod 1777 /mnt/vda/tmp
    sync
    umount /mnt/vda
    sync
    echo '__ORDOVM_EXT4_ROOTFS_READY__'
    /usr/local/bin/ordovm-guestd --poweroff
    sleep 2
fi
OS_NAME=\"Linux Guest\"
if [ -f /etc/os-release ]; then
    OS_NAME=$(sed -n 's/^PRETTY_NAME=//p' /etc/os-release | tr -d '\"' | head -n 1)
fi
echo \"ordovm-linux\" > /proc/sys/kernel/hostname 2>/dev/null || hostname ordovm-linux 2>/dev/null
if [ -x /usr/local/bin/ordovm-guestd ]; then
    /usr/local/bin/ordovm-guestd --net-up
    printf '#!/bin/sh\\nsync\\nmount -o remount,ro / 2>/dev/null || true\\nexec /usr/local/bin/ordovm-guestd --poweroff\\n' > /usr/local/sbin/poweroff
    chmod 755 /usr/local/sbin/poweroff
fi
echo \"127.0.0.1 localhost ordovm-linux\" > /etc/hosts
mount -t 9p -o trans=virtio,version=9p2000.L hostshare /mnt/host 2>/dev/null || true
if [ -x /usr/local/bin/ordovm-guestd ]; then
    /usr/local/bin/ordovm-guestd >/dev/null 2>&1 &
    sleep 0.1 2>/dev/null || true
fi
if [ -x /etc/ordovm-autorun.sh ]; then
    /etc/ordovm-autorun.sh >/tmp/ordovm-autorun.log 2>&1 &
fi
echo \"\"
echo \"================================================================\"
echo \"  $OS_NAME - Running inside OrdoVM Rust MicroVM\"
echo \"================================================================\"
uname -a
echo \"CPU: $(nproc 2>/dev/null || echo 1) vCPU(s) | RAM: $(awk '/MemTotal|MemAvailable/{printf \"%s %s %s  \", $1, $2, $3}' /proc/meminfo)\"
echo \"RootFS: $(df -h / | awk 'NR==2{printf \"%s (%s total, %s used, %s avail)\", $1, $2, $3, $4}')\"
echo \"Net: eth0 10.0.2.15/24 (NAT gw 10.0.2.2, dns 10.0.2.3) | Disk: /dev/vda\"
if [ -d /mnt/host ] && grep -q ' /mnt/host ' /proc/mounts 2>/dev/null; then
    echo \"Shared Folder: /mnt/host (VirtIO-9P hostshare mounted)\"
fi
echo \"Type 'poweroff' or press Ctrl+] to return to OrdoVM.\"
echo \"\"
export HOME=/root
export DEBIAN_FRONTEND=noninteractive
export PS1=\"root@ordovm:~# \"
export TERM=xterm-256color
# With a terminal of its own the shell can pass on Ctrl+C, and may end without ending the system.
SHELL_COMMAND=\"/bin/sh -i\"
[ -x /bin/bash ] && SHELL_COMMAND=\"/bin/bash --norc -i\"
while command -v setsid >/dev/null 2>&1; do
    setsid -c $SHELL_COMMAND </dev/ttyS0 >/dev/ttyS0 2>&1
    sleep 0.1
done
exec $SHELL_COMMAND </dev/ttyS0 >/dev/ttyS0 2>&1
";

/// Official Alpine Linux 3.21.3 x86_64 minirootfs (~3.4 MiB) for instant real OS testing.
pub const DEFAULT_ALPINE_MINIROOTFS_URL: &str =
    "https://dl-cdn.alpinelinux.org/alpine/v3.21/releases/x86_64/alpine-minirootfs-3.21.3-x86_64.tar.gz";

/// Official Ubuntu 24.04.3 LTS (Noble Numbat) x86_64 Base rootfs (~28.6 MiB).
pub const DEFAULT_UBUNTU_BASE_URL: &str =
    "https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/ubuntu-base-24.04.3-base-amd64.tar.gz";

/// Clean PID 1 `/init` entrypoint injected into Ubuntu 24.04 LTS initramfs & ext4 rootfs images.
pub const UBUNTU_INIT_SCRIPT: &str = "\
#!/bin/sh
# `setup.sh` has made this a complete system.
if [ -f /etc/ordovm-systemd ] && [ -x /lib/systemd/systemd ]; then
    exec /lib/systemd/systemd
fi
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
mount -t proc proc /proc 2>/dev/null
mount -t sysfs sysfs /sys 2>/dev/null
mount -t devtmpfs devtmpfs /dev 2>/dev/null
mount -o remount,rw / 2>/dev/null || true
mkdir -p /dev/pts /dev/shm /tmp /tmp/.X11-unix /run /mnt/vda /mnt/host /etc /usr/local/sbin
mount -t devpts devpts /dev/pts 2>/dev/null
mount -t tmpfs tmpfs /dev/shm 2>/dev/null
chmod 1777 /dev/shm 2>/dev/null
mount -t tmpfs tmpfs /tmp 2>/dev/null
mkdir -p /tmp/.X11-unix
chmod 1777 /tmp /tmp/.X11-unix 2>/dev/null
mount -t tmpfs tmpfs /run 2>/dev/null
if grep -q 'ordovm_provision_ext4=1' /proc/cmdline 2>/dev/null; then
    echo '[ordovm-init] Formatting /dev/vda as persistent ext4 root disk...'
    mkfs.ext4 -q -F -E nodiscard,lazy_itable_init=1,lazy_journal_init=1 /dev/vda || mkfs.ext4 -q -F /dev/vda || mke2fs -t ext4 -q -F /dev/vda
    mount -t ext4 /dev/vda /mnt/vda
    for item in /*; do
        case \"$item\" in
            /proc|/sys|/dev|/tmp|/run|/mnt|/lost+found) ;;
            *) cp -a \"$item\" /mnt/vda/ 2>/dev/null || true ;;
        esac
    done
    mkdir -p /mnt/vda/proc /mnt/vda/sys /mnt/vda/dev /mnt/vda/dev/pts /mnt/vda/tmp /mnt/vda/run /mnt/vda/mnt/vda /mnt/vda/mnt/host
    chmod 1777 /mnt/vda/tmp
    sync
    umount /mnt/vda
    sync
    echo '__ORDOVM_EXT4_ROOTFS_READY__'
    /usr/local/bin/ordovm-guestd --poweroff
    sleep 2
fi
echo \"ordovm-ubuntu\" > /proc/sys/kernel/hostname 2>/dev/null || hostname ordovm-ubuntu 2>/dev/null
if [ -x /usr/local/bin/ordovm-guestd ]; then
    /usr/local/bin/ordovm-guestd --net-up
    printf '#!/bin/sh\\nsync\\nmount -o remount,ro / 2>/dev/null || true\\nexec /usr/local/bin/ordovm-guestd --poweroff\\n' > /usr/local/sbin/poweroff
    chmod 755 /usr/local/sbin/poweroff
fi
echo \"127.0.0.1 localhost ordovm-ubuntu\" > /etc/hosts
mount -t 9p -o trans=virtio,version=9p2000.L hostshare /mnt/host 2>/dev/null || true
if [ -x /usr/local/bin/ordovm-guestd ]; then
    /usr/local/bin/ordovm-guestd >/dev/null 2>&1 &
    sleep 0.1 2>/dev/null || true
fi
if [ -x /etc/ordovm-autorun.sh ]; then
    /etc/ordovm-autorun.sh >/tmp/ordovm-autorun.log 2>&1 &
fi
echo \"\"
echo \"================================================================\"
echo \"  Ubuntu 24.04.3 LTS (Noble) - Running inside OrdoVM Rust VM  \"
echo \"================================================================\"
uname -a
echo \"CPU: $(nproc) vCPU(s) | RAM: $(awk '/MemTotal|MemAvailable/{printf \"%s %s %s  \", $1, $2, $3}' /proc/meminfo)\"
echo \"RootFS: $(df -h / | awk 'NR==2{printf \"%s (%s total, %s used, %s avail)\", $1, $2, $3, $4}')\"
echo \"Net: eth0 10.0.2.15/24 (NAT gw 10.0.2.2, dns 10.0.2.3) | Disk: /dev/vda\"
if [ -d /mnt/host ] && grep -q ' /mnt/host ' /proc/mounts 2>/dev/null; then
    echo \"Shared Folder: /mnt/host (VirtIO-9P hostshare mounted)\"
fi
echo \"Type any Ubuntu command ('apt-get update', 'poweroff' or Ctrl+]).\"
echo \"\"
export HOME=/root
export DEBIAN_FRONTEND=noninteractive
export PS1=\"root@ordovm-ubuntu:~# \"
export TERM=xterm-256color
# With a terminal of its own the shell can pass on Ctrl+C, and may end without ending the system.
SHELL_COMMAND=\"/bin/sh -i\"
[ -x /bin/bash ] && SHELL_COMMAND=\"/bin/bash --norc -i\"
while command -v setsid >/dev/null 2>&1; do
    setsid -c $SHELL_COMMAND </dev/ttyS0 >/dev/ttyS0 2>&1
    sleep 0.1
done
exec $SHELL_COMMAND </dev/ttyS0 >/dev/ttyS0 2>&1
";

/// Clean PID 1 `/init` entrypoint injected into Alpine Linux initramfs & ext4 rootfs images.
pub const ALPINE_INIT_SCRIPT: &str = "\
#!/bin/sh
# `setup.sh` has made this a complete system.
if [ -f /etc/ordovm-systemd ] && [ -x /lib/systemd/systemd ]; then
    exec /lib/systemd/systemd
fi
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
mount -t proc proc /proc 2>/dev/null
mount -t sysfs sysfs /sys 2>/dev/null
mount -t devtmpfs devtmpfs /dev 2>/dev/null
mount -o remount,rw / 2>/dev/null || true
mkdir -p /dev/pts /dev/shm /tmp /tmp/.X11-unix /run /mnt/vda /mnt/host /etc /usr/local/sbin
mount -t devpts devpts /dev/pts 2>/dev/null
mount -t tmpfs tmpfs /dev/shm 2>/dev/null
chmod 1777 /dev/shm 2>/dev/null
mount -t tmpfs tmpfs /tmp 2>/dev/null
mkdir -p /tmp/.X11-unix
chmod 1777 /tmp /tmp/.X11-unix 2>/dev/null
mount -t tmpfs tmpfs /run 2>/dev/null
if grep -q 'ordovm_provision_ext4=1' /proc/cmdline 2>/dev/null; then
    echo '[ordovm-init] Formatting /dev/vda as persistent root disk...'
    # The mkfs of BusyBox knows no journal; OrdoVM has made an empty file system outside.
    mount -t ext4 /dev/vda /mnt/vda
    for item in /*; do
        case \"$item\" in
            /proc|/sys|/dev|/tmp|/run|/mnt|/lost+found) ;;
            *) cp -a \"$item\" /mnt/vda/ 2>/dev/null || true ;;
        esac
    done
    mkdir -p /mnt/vda/proc /mnt/vda/sys /mnt/vda/dev /mnt/vda/dev/pts /mnt/vda/tmp /mnt/vda/run /mnt/vda/mnt/vda /mnt/vda/mnt/host
    chmod 1777 /mnt/vda/tmp
    sync
    umount /mnt/vda
    sync
    echo '__ORDOVM_EXT4_ROOTFS_READY__'
    /usr/local/bin/ordovm-guestd --poweroff
    poweroff -f
fi
hostname ordovm-alpine
ip link set lo up 2>/dev/null
ip link set eth0 up 2>/dev/null
ip addr add 10.0.2.15/24 dev eth0 2>/dev/null
ip route add default via 10.0.2.2 2>/dev/null
echo \"nameserver 10.0.2.3\" > /etc/resolv.conf
if [ -x /usr/local/bin/ordovm-guestd ]; then
    printf '#!/bin/sh\\nsync\\nmount -o remount,ro / 2>/dev/null || true\\nexec /usr/local/bin/ordovm-guestd --poweroff\\n' > /usr/local/sbin/poweroff
    chmod 755 /usr/local/sbin/poweroff
fi
mount -t 9p -o trans=virtio,version=9p2000.L hostshare /mnt/host 2>/dev/null || true
if [ -x /usr/local/bin/ordovm-guestd ]; then
    /usr/local/bin/ordovm-guestd >/dev/null 2>&1 &
    usleep 80000 2>/dev/null || true
fi
if [ -x /etc/ordovm-autorun.sh ]; then
    /etc/ordovm-autorun.sh >/tmp/ordovm-autorun.log 2>&1 &
fi
echo \"\"
echo \"==========================================================\"
echo \"  Alpine Linux OS - Running inside OrdoVM Rust MicroVM  \"
echo \"==========================================================\"
uname -a
echo \"CPU: $(nproc) vCPU(s) | RAM: $(awk '/MemTotal|MemAvailable/{printf \"%s %s %s  \", $1, $2, $3}' /proc/meminfo)\"
echo \"RootFS: $(df -h / | awk 'NR==2{printf \"%s (%s total, %s used, %s avail)\", $1, $2, $3, $4}')\"
echo \"Net: eth0 10.0.2.15/24 (NAT gw 10.0.2.2, dns 10.0.2.3) | Disk: /dev/vda\"
if mountpoint -q /mnt/host 2>/dev/null; then
    echo \"Shared Folder: /mnt/host (VirtIO-9P hostshare mounted)\"
fi
echo \"Type any Linux command ('poweroff -f' or Ctrl+] to exit).\"
echo \"\"
export HOME=/root
export PS1=\"ordovm-alpine:~# \"
export TERM=xterm-256color
# With a terminal of its own the shell can pass on Ctrl+C, and may end without ending the system.
SHELL_COMMAND=\"/bin/sh -i\"
[ -x /bin/bash ] && SHELL_COMMAND=\"/bin/bash --norc -i\"
while command -v setsid >/dev/null 2>&1; do
    setsid -c $SHELL_COMMAND </dev/ttyS0 >/dev/ttyS0 2>&1
    sleep 0.1
done
exec $SHELL_COMMAND </dev/ttyS0 >/dev/ttyS0 2>&1
";

#[derive(Debug, Error)]
pub enum ImageError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("HTTP error: {0}")]
    Http(String),
    #[error("invalid archive: {0}")]
    Archive(String),
}

/// Default AOSP bloat packages stripped in the "Alpine Android" headless/test profile.
pub const AOSP_BLOAT_PACKAGES: &[&str] = &[
    "Browser",
    "Browser2",
    "Calendar",
    "Camera2",
    "Contacts",
    "DeskClock",
    "Dialer",
    "EasterEgg",
    "Email",
    "Exchange2",
    "Gallery2",
    "LiveWallpapers",
    "LiveWallpapersPicker",
    "Messaging",
    "Music",
    "PhotoTable",
    "PrintSpooler",
    "QuickSearchBox",
    "Stk",
    "WallpaperBackup",
];

/// Heavy HAL/background services disabled in headless/test `.rc` scripts.
pub const DISABLED_RC_SERVICES: &[&str] = &[
    "bootanim",
    "audioserver",
    "cameraserver",
    "bluetooth",
    "ril-daemon",
    "nfc_hal_service",
    "wificond",
];

/// Low-RAM & 0-animation Android system properties appended to `build.prop`.
pub const ALPINE_ANDROID_PROPS: &str = "\n# --- OrdoVM Alpine-Android Low-RAM & Headless Profile ---\n\
ro.config.low_ram=true\n\
ro.sf.nobootanimation=1\n\
debug.sf.nobootanimation=1\n\
dalvik.vm.heapstartsize=8m\n\
dalvik.vm.heapgrowthlimit=64m\n\
dalvik.vm.heapsize=128m\n\
dalvik.vm.dex2oat-threads=2\n\
persist.sys.ordovm.headless=1\n\
window_animation_scale=0\n\
transition_animation_scale=0\n\
animator_duration_scale=0\n";

/// Init script injected into `/vendor/etc/init/init.ordovm.rc` to auto-start `ordovm-guestd`.
pub const ORDOVM_INIT_RC: &str = "\
service ordovm_guestd /vendor/bin/ordovm-guestd\n\
    class main\n\
    user root\n\
    group root\n\
    seclabel u:r:su:s0\n\
\n\
on boot\n\
    start ordovm_guestd\n";

/// Summary report returned by `strip_aosp_rootfs`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StripReport {
    pub removed_packages: Vec<String>,
    pub bytes_reclaimed: u64,
    pub disabled_services: Vec<String>,
    pub props_patched: bool,
    pub guestd_injected: bool,
}

fn dir_size(path: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total += dir_size(&p);
        } else if let Ok(m) = entry.metadata() {
            total += m.len();
        }
    }
    total
}

/// Strip an unpacked AOSP rootfs directory into OrdoVM's ultra-light "Alpine Android" profile.
pub fn strip_aosp_rootfs(
    rootfs_dir: &Path,
    guestd_elf: Option<&[u8]>,
) -> Result<StripReport, ImageError> {
    let mut report = StripReport::default();

    // 1. Remove bloat system APKs across system/app, system/priv-app, product/app, system_ext/app.
    let app_roots = [
        "system/app",
        "system/priv-app",
        "product/app",
        "product/priv-app",
        "system_ext/app",
    ];
    for rel in app_roots {
        let dir = rootfs_dir.join(rel);
        if !dir.is_dir() {
            continue;
        }
        for &pkg in AOSP_BLOAT_PACKAGES {
            let target = dir.join(pkg);
            if target.exists() {
                let sz = if target.is_dir() {
                    dir_size(&target)
                } else {
                    target.metadata().map(|m| m.len()).unwrap_or(0)
                };
                if target.is_dir() {
                    fs::remove_dir_all(&target)?;
                } else {
                    fs::remove_file(&target)?;
                }
                report.removed_packages.push(format!("{rel}/{pkg}"));
                report.bytes_reclaimed += sz;
            }
        }
    }

    // 2. Disable heavy HAL service definitions in `.rc` files.
    let rc_dirs = ["system/etc/init", "vendor/etc/init", "etc/init"];
    for rel in rc_dirs {
        let dir = rootfs_dir.join(rel);
        if !dir.is_dir() {
            continue;
        }
        if let Ok(rd) = fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("rc") {
                    continue;
                }
                if let Ok(content) = fs::read_to_string(&path) {
                    let mut modified = false;
                    let mut out = String::with_capacity(content.len() + 64);
                    for line in content.lines() {
                        let trimmed = line.trim();
                        let matched_svc = DISABLED_RC_SERVICES.iter().find(|&&svc| {
                            trimmed.starts_with(&format!("service {svc} "))
                                || trimmed == format!("service {svc}")
                        });
                        if let Some(&svc) = matched_svc {
                            out.push_str(line);
                            out.push('\n');
                            out.push_str("    disabled\n");
                            modified = true;
                            report.disabled_services.push(svc.to_string());
                        } else {
                            out.push_str(line);
                            out.push('\n');
                        }
                    }
                    if modified {
                        fs::write(&path, out)?;
                    }
                }
            }
        }
    }

    // 3. Patch `system/build.prop` with Alpine-Android low-RAM & headless properties.
    let build_prop = rootfs_dir.join("system/build.prop");
    if build_prop.exists() {
        let mut content = fs::read_to_string(&build_prop)?;
        if !content.contains("persist.sys.ordovm.headless=1") {
            content.push_str(ALPINE_ANDROID_PROPS);
            fs::write(&build_prop, content)?;
            report.props_patched = true;
        }
    }

    // 4. Inject static Rust `ordovm-guestd` and its init `.rc` service.
    if let Some(elf) = guestd_elf {
        let bin_dir = rootfs_dir.join("vendor/bin");
        let init_dir = rootfs_dir.join("vendor/etc/init");
        fs::create_dir_all(&bin_dir)?;
        fs::create_dir_all(&init_dir)?;
        fs::write(bin_dir.join("ordovm-guestd"), elf)?;
        fs::write(init_dir.join("init.ordovm.rc"), ORDOVM_INIT_RC)?;
        report.guestd_injected = true;
    }

    Ok(report)
}

/// Build a bootable Linux initramfs (`CPIO newc`) embedding our static Rust `ordovm-guestd` as `/init`.
pub fn build_guestd_initramfs(guestd_elf: &[u8], extra_files: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut cpio = CpioBuilder::new();
    for dir in ["dev", "proc", "sys", "tmp", "run", "mnt", "data", "data/local", "data/local/tmp"] {
        cpio.add_dir(dir, 0o755);
    }
    cpio.add_file("init", 0o755, guestd_elf);
    for &(path, mode, data) in extra_files {
        cpio.add_file(path, mode, data);
    }
    cpio.finish()
}

/// Summary of converting a Linux `.tar.gz` OS rootfs into a bootable CPIO initramfs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OsImageReport {
    pub files: usize,
    pub dirs: usize,
    pub symlinks: usize,
    pub hardlinks_as_symlinks: usize,
    pub cpio_bytes: usize,
}

fn parse_octal(field: &[u8]) -> u64 {
    let s = String::from_utf8_lossy(field);
    let trimmed = s.trim_matches(|c| c == '\0' || c == ' ');
    u64::from_str_radix(trimmed, 8).unwrap_or(0)
}

fn parse_cstr(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// Parse PAX extended header records (`<len> <key>=<value>\n`) into `(path, linkpath)`.
fn parse_pax_records(data: &[u8]) -> (Option<String>, Option<String>) {
    let mut path = None;
    let mut linkpath = None;
    let text = String::from_utf8_lossy(data);
    for line in text.lines() {
        if let Some((_, kv)) = line.split_once(' ') {
            if let Some(v) = kv.strip_prefix("path=") {
                path = Some(v.to_string());
            } else if let Some(v) = kv.strip_prefix("linkpath=") {
                linkpath = Some(v.to_string());
            }
        }
    }
    (path, linkpath)
}

/// Convert a Linux OS rootfs `.tar.gz` (e.g. Alpine Linux minirootfs) directly in memory
/// into a Linux-faithful `070701` CPIO initramfs, preserving Unix executable modes,
/// directories, symlinks, and BusyBox hardlinks without touching Windows NTFS.
pub fn tar_gz_to_cpio_initramfs(
    tar_or_gz_bytes: &[u8],
    init_script: &[u8],
    guestd_elf: Option<&[u8]>,
) -> Result<(Vec<u8>, OsImageReport), ImageError> {
    let tar = if tar_or_gz_bytes.len() >= 2
        && tar_or_gz_bytes[0] == 0x1F
        && tar_or_gz_bytes[1] == 0x8B
    {
        let mut dec = GzDecoder::new(tar_or_gz_bytes);
        let mut raw = Vec::new();
        dec.read_to_end(&mut raw)?;
        raw
    } else {
        tar_or_gz_bytes.to_vec()
    };

    let mut cpio = CpioBuilder::new();
    let mut report = OsImageReport::default();
    let mut seen_paths: HashSet<String> = HashSet::new();

    let mut pending_long_name: Option<String> = None;
    let mut pending_long_link: Option<String> = None;

    let mut offset = 0usize;
    while offset + 512 <= tar.len() {
        let hdr = &tar[offset..offset + 512];
        offset += 512;

        if hdr.iter().all(|&b| b == 0) {
            break;
        }

        let size = parse_octal(&hdr[124..136]) as usize;
        let mode = (parse_octal(&hdr[100..108]) as u32) & 0o7777;
        let typeflag = hdr[156];

        let data_end = offset.saturating_add(size).min(tar.len());
        let data = &tar[offset..data_end];
        let padded = (size + 511) & !511;
        offset = offset.saturating_add(padded);

        // Handle GNU LongName ('L'), GNU LongLink ('K'), and PAX extended headers ('x'/'g').
        match typeflag {
            b'L' => {
                pending_long_name = Some(parse_cstr(data));
                continue;
            }
            b'K' => {
                pending_long_link = Some(parse_cstr(data));
                continue;
            }
            b'x' => {
                let (p, l) = parse_pax_records(data);
                if p.is_some() {
                    pending_long_name = p;
                }
                if l.is_some() {
                    pending_long_link = l;
                }
                continue;
            }
            b'g' => continue,
            _ => {}
        }

        let raw_name = if let Some(n) = pending_long_name.take() {
            n
        } else {
            let name = parse_cstr(&hdr[0..100]);
            let prefix = parse_cstr(&hdr[345..500]);
            if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            }
        };
        let raw_link = pending_long_link
            .take()
            .unwrap_or_else(|| parse_cstr(&hdr[157..257]));

        let clean = raw_name
            .trim_start_matches("./")
            .trim_start_matches('/')
            .trim_end_matches('/')
            .to_string();
        if clean.is_empty() || clean == "." || clean == "init" {
            continue;
        }
        if !seen_paths.insert(clean.clone()) {
            continue;
        }

        let id = |field: &[u8]| parse_octal(field) as u32;
        cpio.owned_by(id(&hdr[108..116]), id(&hdr[116..124]));
        match typeflag {
            b'5' => {
                cpio.add_dir(&clean, if mode == 0 { 0o755 } else { mode });
                report.dirs += 1;
            }
            b'0' | 0 => {
                cpio.add_file(&clean, if mode == 0 { 0o644 } else { mode }, data);
                report.files += 1;
            }
            b'2' => {
                cpio.add_symlink(&clean, &raw_link);
                report.symlinks += 1;
            }
            b'1' => {
                // Convert tar hardlinks (common for BusyBox applets) to clean absolute symlinks.
                let target = if raw_link.starts_with('/') {
                    raw_link
                } else {
                    format!("/{}", raw_link.trim_start_matches("./"))
                };
                cpio.add_symlink(&clean, &target);
                report.hardlinks_as_symlinks += 1;
            }
            _ => {}
        }
    }

    cpio.owned_by(0, 0);
    // Ensure core mountpoints exist even if absent from rootfs archive.
    for d in ["dev", "proc", "sys", "tmp", "run", "root", "usr", "usr/local", "usr/local/bin"] {
        if seen_paths.insert(d.to_string()) {
            cpio.add_dir(d, 0o755);
            report.dirs += 1;
        }
    }

    // Inject our static Rust `ordovm-guestd` inside `/usr/local/bin/ordovm-guestd` if provided.
    if let Some(elf) = guestd_elf {
        cpio.add_file("usr/local/bin/ordovm-guestd", 0o755, elf);
        report.files += 1;
    }

    // Inject PID 1 `/init` entrypoint.
    cpio.add_file("init", 0o755, init_script);
    report.files += 1;

    let archive = cpio.finish_gzip()?;
    report.cpio_bytes = archive.len();
    Ok((archive, report))
}

/// Download Alpine Linux x86_64 minirootfs in pure Rust via WinHTTP and build a ready-to-boot
/// compressed `initramfs.cpio.gz` at `out_cpio_path`.
pub fn install_alpine_os(
    url: &str,
    cache_tar_gz: &Path,
    out_cpio_path: &Path,
    guestd_elf: Option<&[u8]>,
) -> Result<OsImageReport, ImageError> {
    if let Some(parent) = cache_tar_gz.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tar_gz = if cache_tar_gz.exists() && fs::metadata(cache_tar_gz)?.len() > 100_000 {
        fs::read(cache_tar_gz)?
    } else {
        let bytes = http::download_bytes(url)?;
        fs::write(cache_tar_gz, &bytes)?;
        bytes
    };

    let (cpio_gz, report) =
        tar_gz_to_cpio_initramfs(&tar_gz, ALPINE_INIT_SCRIPT.as_bytes(), guestd_elf)?;

    if let Some(parent) = out_cpio_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(out_cpio_path, &cpio_gz)?;
    Ok(report)
}

/// Download official Ubuntu 24.04 LTS x86_64 Base rootfs (~28.6 MiB) in pure Rust via WinHTTP
/// and build a ready-to-boot compressed `ubuntu-initrd.cpio.gz` with automatic networking & `poweroff`.
pub fn install_ubuntu_os(
    url: &str,
    cache_tar_gz: &Path,
    out_cpio_path: &Path,
    guestd_elf: Option<&[u8]>,
) -> Result<OsImageReport, ImageError> {
    if let Some(parent) = cache_tar_gz.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tar_gz = if cache_tar_gz.exists() && fs::metadata(cache_tar_gz)?.len() > 10_000_000 {
        fs::read(cache_tar_gz)?
    } else {
        let bytes = http::download_bytes(url)?;
        fs::write(cache_tar_gz, &bytes)?;
        bytes
    };

    let (cpio_gz, report) =
        tar_gz_to_cpio_initramfs(&tar_gz, UBUNTU_INIT_SCRIPT.as_bytes(), guestd_elf)?;

    if let Some(parent) = out_cpio_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(out_cpio_path, &cpio_gz)?;
    Ok(report)
}

/// Makes a bare Debian, Ubuntu or Fedora a system for every day. Runs inside of it; its head tells more.
pub const LINUX_SETUP_SCRIPT: &str = include_str!("linux/setup.sh");

/// The packed files of a system, downloaded unless they are in `data_dir` already.
pub fn catalog_rootfs(entry: &OsCatalogEntry, data_dir: &Path) -> Result<Vec<u8>, ImageError> {
    fs::create_dir_all(data_dir)?;
    let cache_path = data_dir.join(entry.cache_filename);
    let min_cache = if entry.is_alpine { 1_000_000 } else { 8_000_000 };
    if cache_path.exists() && fs::metadata(&cache_path)?.len() > min_cache {
        return Ok(fs::read(&cache_path)?);
    }
    let bytes = match entry.url.strip_prefix("oci://") {
        Some(image) => container_files(image, &data_dir.join("oci").join(entry.id))?,
        None => http::download_bytes(entry.url)?,
    };
    // Whatever has the name of the file is complete.
    let part = cache_path.with_extension("part");
    fs::write(&part, &bytes)?;
    fs::rename(&part, &cache_path)?;
    Ok(bytes)
}

/// The packed files of a container image that consists of nothing else.
fn container_files(image: &str, dir: &Path) -> Result<Vec<u8>, ImageError> {
    let mut log = |line: &str| tracing::info!("{line}");
    let image = oci::OciPuller::new(oci::ImageRef::parse(image)?, &mut log).pull(dir, "linux", "amd64")?;
    let [files] = &image.layers[..] else {
        return Err(ImageError::Archive("this image has more than one layer".into()));
    };
    let bytes = fs::read(image.blob_path(files))?;
    fs::remove_dir_all(dir)?;
    Ok(bytes)
}

/// Download any official Linux distro from `OS_CATALOG` (Debian, Ubuntu, Alpine, etc.)
/// and pack it into a bootable compressed CPIO initramfs with `ordovm-guestd`.
pub fn install_catalog_os(
    entry: &OsCatalogEntry,
    data_dir: &Path,
    guestd_elf: Option<&[u8]>,
) -> Result<(PathBuf, OsImageReport), ImageError> {
    let tar_gz = catalog_rootfs(entry, data_dir)?;
    let out_cpio = data_dir.join(entry.initrd_filename);

    let init_script = if entry.is_alpine {
        ALPINE_INIT_SCRIPT.as_bytes()
    } else {
        GENERIC_LINUX_INIT_SCRIPT.as_bytes()
    };
    let (cpio_gz, report) = tar_gz_to_cpio_initramfs(&tar_gz, init_script, guestd_elf)?;
    fs::write(&out_cpio, &cpio_gz)?;
    Ok((out_cpio, report))
}

/// Convert ANY local x86_64 Linux rootfs archive (`.tar.gz`, `.tgz`, or plain `.tar` such as
/// `docker export`, Debian, Kali, Arch, Fedora, Void, Gentoo) into a bootable OrdoVM initramfs.
pub fn import_custom_tar_os(
    tar_path: &Path,
    out_cpio_path: &Path,
    guestd_elf: Option<&[u8]>,
) -> Result<OsImageReport, ImageError> {
    let raw = fs::read(tar_path)?;
    let (cpio_gz, report) =
        tar_gz_to_cpio_initramfs(&raw, GENERIC_LINUX_INIT_SCRIPT.as_bytes(), guestd_elf)?;
    if let Some(parent) = out_cpio_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(out_cpio_path, &cpio_gz)?;
    Ok(report)
}

/// Pure-Rust POSIX/USTAR tar.gz extractor (zero external `tar` binary required).
pub fn extract_tar_gz(tar_gz_bytes: &[u8], dest_dir: &Path) -> Result<usize, ImageError> {
    fs::create_dir_all(dest_dir)?;
    let mut dec = GzDecoder::new(tar_gz_bytes);
    let mut raw = Vec::new();
    dec.read_to_end(&mut raw)?;
    extract_tar_bytes(&raw, dest_dir)
}

/// Extract an uncompressed POSIX/USTAR tar byte stream into `dest_dir` with path traversal protection.
pub fn extract_tar_bytes(tar: &[u8], dest_dir: &Path) -> Result<usize, ImageError> {
    let mut offset = 0usize;
    let mut extracted = 0usize;

    while offset + 512 <= tar.len() {
        let hdr = &tar[offset..offset + 512];
        offset += 512;

        // Two consecutive zero blocks mark end-of-archive.
        if hdr.iter().all(|&b| b == 0) {
            break;
        }

        let name_end = hdr[0..100].iter().position(|&b| b == 0).unwrap_or(100);
        let name = String::from_utf8_lossy(&hdr[0..name_end]).to_string();
        let prefix_end = hdr[345..500].iter().position(|&b| b == 0).unwrap_or(155);
        let prefix = String::from_utf8_lossy(&hdr[345..345 + prefix_end]).to_string();

        let full_rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };

        let size_str = String::from_utf8_lossy(&hdr[124..136]);
        let size = usize::from_str_radix(size_str.trim_matches(|c| c == '\0' || c == ' '), 8)
            .unwrap_or(0);
        let typeflag = hdr[156];

        let data_end = offset.saturating_add(size).min(tar.len());
        let data = &tar[offset..data_end];
        let padded = (size + 511) & !511;
        offset = offset.saturating_add(padded);

        // Strictly reject path traversal (`..`, absolute root, Windows drive prefixes).
        let mut unsafe_path = false;
        let mut clean_path = PathBuf::from(dest_dir);
        for comp in Path::new(&full_rel).components() {
            match comp {
                std::path::Component::Normal(seg) => clean_path.push(seg),
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_) => {
                    unsafe_path = true;
                    break;
                }
            }
        }
        if unsafe_path || clean_path == dest_dir {
            continue;
        }

        match typeflag {
            b'5' => {
                fs::create_dir_all(&clean_path)?;
                extracted += 1;
            }
            b'0' | 0 => {
                if let Some(parent) = clean_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&clean_path, data)?;
                extracted += 1;
            }
            _ => {
                // Skip symlinks/PAX extended headers cleanly on Windows hosts.
            }
        }
    }

    Ok(extracted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    fn make_tar_entry(name: &str, content: &[u8]) -> Vec<u8> {
        let mut hdr = [0u8; 512];
        hdr[0..name.len()].copy_from_slice(name.as_bytes());
        hdr[100..107].copy_from_slice(b"0000644");
        let sz = format!("{:011o}", content.len());
        hdr[124..135].copy_from_slice(sz.as_bytes());
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        let mut out = hdr.to_vec();
        out.extend_from_slice(content);
        while !out.len().is_multiple_of(512) {
            out.push(0);
        }
        out
    }

    #[test]
    fn aosp_stripper_reclaims_bloat_disables_hals_and_injects_guestd() {
        let tmp = std::env::temp_dir().join(format!(
            "ordovm_strip_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("system/app/Camera2")).unwrap();
        fs::create_dir_all(tmp.join("system/app/KeepMe")).unwrap();
        fs::create_dir_all(tmp.join("system/etc/init")).unwrap();

        fs::write(tmp.join("system/app/Camera2/Camera2.apk"), vec![0xAA; 16_384]).unwrap();
        fs::write(tmp.join("system/app/KeepMe/KeepMe.apk"), b"keep").unwrap();
        fs::write(tmp.join("system/build.prop"), "ro.build.version.release=14\n").unwrap();
        fs::write(
            tmp.join("system/etc/init/bootanim.rc"),
            "service bootanim /system/bin/bootanimation\n    class core\n",
        )
        .unwrap();

        let report = strip_aosp_rootfs(&tmp, Some(b"\x7fELF_FAKE_GUESTD")).unwrap();
        assert_eq!(report.removed_packages, vec!["system/app/Camera2"]);
        assert_eq!(report.bytes_reclaimed, 16_384);
        assert_eq!(report.disabled_services, vec!["bootanim"]);
        assert!(report.props_patched);
        assert!(report.guestd_injected);
        assert!(!tmp.join("system/app/Camera2").exists());
        assert!(tmp.join("system/app/KeepMe/KeepMe.apk").exists());
        assert!(
            fs::read_to_string(tmp.join("system/build.prop"))
                .unwrap()
                .contains("ro.config.low_ram=true")
        );
        assert!(
            fs::read_to_string(tmp.join("system/etc/init/bootanim.rc"))
                .unwrap()
                .contains("disabled")
        );
        assert!(tmp.join("vendor/bin/ordovm-guestd").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn pure_rust_tar_gz_extractor_works() {
        let mut tar = make_tar_entry("system/build.prop", b"ro.product.model=OrdoVM\n");
        tar.extend_from_slice(&[0u8; 1024]);
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&tar).unwrap();
        let compressed = gz.finish().unwrap();

        let tmp = std::env::temp_dir().join(format!(
            "ordovm_tar_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let n = extract_tar_gz(&compressed, &tmp).unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            fs::read_to_string(tmp.join("system/build.prop")).unwrap(),
            "ro.product.model=OrdoVM\n"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tar_gz_to_cpio_injects_init_and_handles_symlinks_and_hardlinks() {
        let mut tar = Vec::new();
        // Regular file
        tar.extend_from_slice(&make_tar_entry("bin/busybox", b"ELF_BUSYBOX"));
        // Hardlink 'bin/sh' -> 'bin/busybox' (typeflag = '1')
        let mut hl = [0u8; 512];
        hl[0..6].copy_from_slice(b"bin/sh");
        hl[100..107].copy_from_slice(b"0000755");
        hl[124..135].copy_from_slice(b"00000000000");
        hl[156] = b'1';
        hl[157..168].copy_from_slice(b"bin/busybox");
        hl[257..263].copy_from_slice(b"ustar\0");
        tar.extend_from_slice(&hl);
        // Symlink 'usr/bin/env' -> '/bin/busybox' (typeflag = '2')
        let mut sl = [0u8; 512];
        sl[0..11].copy_from_slice(b"usr/bin/env");
        sl[100..107].copy_from_slice(b"0000777");
        sl[124..135].copy_from_slice(b"00000000000");
        sl[156] = b'2';
        sl[157..169].copy_from_slice(b"/bin/busybox");
        sl[257..263].copy_from_slice(b"ustar\0");
        tar.extend_from_slice(&sl);
        tar.extend_from_slice(&[0u8; 1024]);

        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&tar).unwrap();
        let compressed = gz.finish().unwrap();

        let (cpio_gz, stats) = tar_gz_to_cpio_initramfs(
            &compressed,
            ALPINE_INIT_SCRIPT.as_bytes(),
            Some(b"\x7fELF_GUESTD"),
        )
        .unwrap();
        assert_eq!(&cpio_gz[0..2], &[0x1F, 0x8B]);
        assert_eq!(stats.files, 3); // bin/busybox + injected /init + injected ordovm-guestd
        assert_eq!(stats.symlinks, 1);
        assert_eq!(stats.hardlinks_as_symlinks, 1);
    }

    #[test]
    fn tar_gz_extractor_rejects_parent_dir_traversal() {
        let mut tar = make_tar_entry("../../etc/evil.txt", b"hack");
        tar.extend_from_slice(&[0u8; 1024]);
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&tar).unwrap();
        let compressed = gz.finish().unwrap();

        let tmp = std::env::temp_dir().join(format!("ordovm_trav_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let n = extract_tar_gz(&compressed, &tmp).unwrap();
        assert_eq!(n, 0, "traversal path must be skipped safely");
        assert!(!tmp.join("etc/evil.txt").exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn aosp_stripper_is_idempotent_on_second_run() {
        let tmp = std::env::temp_dir().join(format!("ordovm_idem_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("system")).unwrap();
        fs::write(tmp.join("system/build.prop"), "ro.build.version.release=14\n").unwrap();

        let r1 = strip_aosp_rootfs(&tmp, None).unwrap();
        assert!(r1.props_patched);
        let prop1 = fs::read_to_string(tmp.join("system/build.prop")).unwrap();
        let r2 = strip_aosp_rootfs(&tmp, None).unwrap();
        assert!(!r2.props_patched);
        let prop2 = fs::read_to_string(tmp.join("system/build.prop")).unwrap();
        assert_eq!(prop1, prop2);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn build_guestd_initramfs_contains_init_and_extra_files() {
        let raw = build_guestd_initramfs(b"\x7fELF_GUESTD", &[("etc/tag", 0o644, b"v1")]);
        assert!(raw.starts_with(b"070701"));
        assert!(raw.windows(11).any(|w| w == b"\x7fELF_GUESTD"));
        assert!(raw.windows(7).any(|w| w == b"etc/tag"));
        assert!(raw.windows(10).any(|w| w == b"TRAILER!!!"));
    }

    #[test]
    fn alpine_init_script_configures_network_dns_and_9p_share() {
        assert!(ALPINE_INIT_SCRIPT.contains("10.0.2.15/24"));
        assert!(ALPINE_INIT_SCRIPT.contains("10.0.2.2"));
        assert!(ALPINE_INIT_SCRIPT.contains("nameserver 10.0.2.3"));
        assert!(ALPINE_INIT_SCRIPT.contains("mount -t 9p"));
        assert!(ALPINE_INIT_SCRIPT.contains("hostshare"));
    }

    #[test]
    fn os_catalog_contains_verified_distros_and_plain_tar_import_works() {
        assert!(OS_CATALOG.len() >= 8);
        // Every one has files of its own.
        for names in [OS_CATALOG.iter().map(|os| os.cache_filename).collect::<HashSet<_>>(), OS_CATALOG.iter().map(|os| os.initrd_filename).collect()] {
            assert_eq!(names.len(), OS_CATALOG.len());
        }
        assert!(find_catalog_entry("fedora-45").is_some());
        assert!(find_catalog_entry("ubuntu-24").is_some());
        assert!(find_catalog_entry("debian-12").is_some());
        assert!(find_catalog_entry("debian-13").is_some());
        assert!(find_catalog_entry("alpine-3.21").is_some());
        assert!(find_catalog_entry("nonexistent-os").is_none());

        // Plain uncompressed USTAR tar containing etc/os-release
        let mut tar = vec![0u8; 2048];
        let payload = b"PRETTY_NAME=\"Custom Linux\"\n";
        let name = b"etc/os-release";
        tar[..name.len()].copy_from_slice(name);
        tar[100..107].copy_from_slice(b"0000644");
        tar[124..135].copy_from_slice(format!("{:011o}", payload.len()).as_bytes());
        tar[156] = b'0';
        tar[257..263].copy_from_slice(b"ustar\0");
        tar[512..512 + payload.len()].copy_from_slice(payload);

        let (cpio_gz, report) =
            tar_gz_to_cpio_initramfs(&tar, GENERIC_LINUX_INIT_SCRIPT.as_bytes(), None).unwrap();
        assert!(cpio_gz.starts_with(&[0x1F, 0x8B]));
        assert_eq!(report.files, 2); // etc/os-release + injected /init
    }
}
