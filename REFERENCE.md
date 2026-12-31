# OrdoVM reference

The technical side of [OrdoVM](README.md): parts, commands, settings and safety.

- [Build it on another computer](#build-it-on-another-computer)
- [Make the setup file](#make-the-setup-file)
- [Prepare Android once](#prepare-android-once)
- [Commands](#commands)
- [AI agents (MCP and HTTP)](#ai-agents-mcp-and-http)
- [Memory](#memory)
- [Configuration](#configuration)
- [Security](#security)
- [Architecture](#architecture)

## Build it on another computer

1. Turn on **Windows Hypervisor Platform** in *Turn Windows features on or off*, and virtualization (Intel VT-x or AMD-V)
   in the firmware.
2. Install [Rust](https://rustup.rs) and the target of the guest agent: `rustup target add x86_64-unknown-linux-musl`.
3. `.cargo/config.toml` holds the folders of the author's computer. Change `target-dir` and the path of `llvm-dlltool.exe`;
   the file tells where to get that program.
4. A Linux kernel comes with WSL (`wsl --install --no-distribution`). Another one can be named with `ORDOVM_KERNEL`.

```powershell
cargo build --release --target x86_64-unknown-linux-musl -p ordovm-guestd
cargo build --release -p ordovm-cli -p ordovm-gui
ordovm check          # is this computer ready?
```

## Make the setup file

One file that installs OrdoVM on another computer, with its kernel and guest agent. Rust, WSL and administrator rights
are not needed there.

```powershell
cargo run --release -p ordovm-setup -- <folder of the programs> <ordovm-guestd> <kernel> <linux-….tar.xz> OrdoVM-Setup.exe
```

The kernel is the one from `ordovm android build-kernel`; it runs both Linux and Android. The source that it
was built from is in `<data>\android\kernel-build\share`. It goes into `ordovm-kernel-source.tar` next to the setup file, with the
changes and the settings: **offer both files at the same place**, the license of Linux asks for it. The licenses of all libraries
are gathered into `THIRD-PARTY.txt`; that needs `rustup component add rust-docs`, and it stops at a license that does not fit.

The programs go to
`%LOCALAPPDATA%\Programs\OrdoVM`, the machines to a folder that can be chosen. If *Windows Hypervisor Platform* is off,
the installer offers to turn it on; only that asks for an administrator. Start a newer setup file to update. *Installed apps*
in Windows removes OrdoVM again, but never the machines.

Without a window: `OrdoVM-Setup.exe --quiet [--folder=<dir>] [--data=<dir>] [--no-shortcuts] [--no-path]`. It ends with 1
if something went wrong, for example when machines are still running.

## Prepare Android once

The window does this by itself when you create the first device: it downloads Android 12 (about 650 MB, from Docker Hub)
and writes its disk, which takes some minutes. The same without the window:

```powershell
ordovm android prepare
```

The setup file brings the kernel. Without it, build one, which takes a long time:

```powershell
ordovm image install debian-13                           # the system that builds the kernel
ordovm android build-kernel
```

## A Linux desktop

The setup file brings a kernel that can do this, and nothing is to be prepared. If you built OrdoVM yourself: the kernel of WSL
has no screen, so a desktop uses the one that Android uses.

```powershell
ordovm image install debian-13
ordovm android build-kernel
ordovm vm create studio --system ubuntu-24 --desktop=1366x768
```

It is Xfce with a browser, a file manager, a text editor and a terminal. The keyboard layouts are those of Windows;
Alt+Shift switches between them. F11 fills the whole screen. The desktop takes the size of its
window, and text copied on one side can be pasted on the other; a switch in the settings keeps the two apart.
"Restart" inside starts the machine again and its window stays; a system that crashed stays off.
Sound and the browsers of new systems need a kernel built since December 27, 2026: run `ordovm android build-kernel` again
if yours is older. Docker and Podman need that one as well.
With `--host-graphics`, or the switch "Graphics" in its settings, it draws on the graphics card of this computer: 3D and WebGL are many
times as fast. It can be switched on and off at any time while the machine is off. Without 3D it is better left off: plain windows are
faster that way.
Agents use it like a phone: `ordovm agent --to vm:studio` with `shot`, `tap`, `swipe`, `type` and `key`.

## Other systems of Linux

`ordovm image catalog` lists the systems that OrdoVM makes ready for use: Ubuntu 22.04, 24.04 and 26.04, Debian 12 and
13, and Fedora 45, with a user, services and, if you want, a desktop. Any other one can be installed from its ISO file:

```powershell
ordovm vm import mine --file alpine-virt-3.25.1-x86_64.iso --ram 1024 --disk-mib 8192
ordovm lab up mine
ordovm lab console mine
```

With `--desktop` it gets a screen and a mouse, for a graphical installer or a desktop that runs from the ISO file:

```powershell
ordovm vm import mint --file linuxmint-27-cinnamon-64bit.iso --desktop 1280x800
```

In the window, choose *An ISO file…* as the system of a new Linux; the switch "A screen and a mouse" is already on if the
file has a graphical installer. Let it use the whole disk, `/dev/vda`. After that the machine starts from its disk, with
the kernel that the system has there. The desktop takes the size of its window.

- Without `--desktop` the installer has to be able to work in a text console, as those of Debian and Alpine do.
- Tried: Debian 13.8 (text and graphical), Alpine 3.25, Linux Mint 27, Ubuntu 26.04.1 Desktop and Fedora 45 Workstation.
- A graphical one gets 3 GB of memory and a disk of 25 GB if you do not say otherwise. Give Fedora 4 GB (`--ram 4096`):
  with less its installer starts very slowly.
- While an installer runs, it does not wait until the disk of this computer has everything. That makes it much faster, but
  if the computer loses its power in the middle, begin the installation again.

A disk of another virtual machine with Linux on it starts, too, if it is a plain one (`.img`). `qemu-img`, which does not come
with OrdoVM, makes such a disk of those of VMware, VirtualBox and others. The machine then works on this file itself, not on a
copy:

```powershell
qemu-img convert -O raw old.vmdk old.img
ordovm vm import old --file old.img --ram 2048
```
- OrdoVM starts the kernel itself, so the system needs no boot loader, but its settings have to be there: those of GRUB,
  `extlinux`, or `/boot/loader/entries`. They have to be on a partition with ext4, without LVM and encryption.
- Such a system has no agent of OrdoVM inside. There is no shared clipboard, and `ordovm agent` can only use its screen,
  mouse and keyboard: `shot`, `tap`, `swipe`, `type` (what an American keyboard has) and `key`.
- *Stop* asks the kernel inside to shut down. What has not done so after 100 seconds, or an installer after 40, is turned
  off.
- The shared folder is there, but nothing mounts it: `mount -t 9p -o trans=virtio,version=9p2000.L hostshare /mnt`.
- A larger disk is only that: make the partition and its file system larger inside. A copy keeps the name and the SSH keys.

## Commands

```powershell
# 1. Launch native OrdoVM desktop app (or auto-start a device)
ordovm-gui
ordovm-gui --start android-1

# 2. Check Intel VT-x / WHPX capabilities & paths
ordovm check

# 3. Cross-compile static Linux musl guest PID 1 agent directly on Windows
cargo build -p ordovm-guestd --target x86_64-unknown-linux-musl --release

# 4. Run devices in the background; they go on when the GUI or the terminal closes
ordovm lab up android-1 android-2
ordovm lab status
ordovm lab suspend android-1                             # everything stays open; `up` goes on from there
ordovm lab down android-1
ordovm lab stop
# A complete Linux on a disk of its own: services, a user with sudo, SSH; the window offers the same
ordovm vm create work --system ubuntu-24 --ram 512 --ssh-key id_ed25519.pub --port 2222:22
# Linux VMs run the same way; their system may live on a disk or, fresh every time, in memory
ordovm lab up debian13
ordovm lab console debian13
ordovm agent --to vm:debian13 shell "uname -a"

# 5. Drive a running device, or measure how fast it answers
ordovm agent --to android-1 tree
ordovm agent --to android-1 tap 360 640
ordovm agent --to android-1 bench --iters 20 --json bench.json

# 6. Run full live MicroVM benchmark (cold boot, RAM, VirtIO RPC/Blk, Dirty-Page Reset, UI Tree, WebP)
ordovm bench

# 7. Run parallel multi-VM CI suite with JUnit XML output
ordovm test --demo --parallel 2 --junit junit.xml
```

## Suspend and resume

*Suspend* in the window, or `ordovm lab suspend <name>`, writes the memory of a running machine to `suspended.dbsnap` next
to its disk and ends it. That takes no memory of this computer any more, and survives turning it off. *Resume*, or
`ordovm lab up <name>`, goes on from there and sets the clock inside. Connections to the internet do not live that long.

- The file is as large as what was in memory, less what can be compressed: some 60 MB for a resting Ubuntu, 800 MB for Android.
- Until then the machine cannot be changed, cloned or started in another way, because its disk has to stay as it was.
  *Discard state*, or `ordovm lab discard <name>`, forgets the file; the machine then starts as after a power cut.
- Android devices in testing mode, and VMs whose disk forgets its changes, start fresh anyway and cannot be suspended.
- When the computer itself sleeps, machines stand still with it and run on afterwards; their clocks are set again within
  seconds. A system installed from an ISO has no agent for that and relies on its own time server.

## Restore points

A restore point is what a machine was at some moment. Make one with *New restore point* on the page of the machine, or with

```powershell
ordovm lab point add <machine> "before the update"
ordovm lab point list <machine>
ordovm lab point restore <machine> "before the update"
ordovm lab point delete <machine> "before the update"
```

- The point of a machine that is off, or suspended, takes no time. A running machine stands still while its memory is
  written, about 1 to 10 seconds; its open programs belong to the point, and going back brings them back as well.
- Going back also restores the settings of the machine. What it is at that moment is lost, unless you make another point
  first. You can go back and forth between points as often as you like.
- The points are in `disk.img.points` next to the disk, and `disk.img` alone is an old state then: copy or move them together.
  A point needs space for its memory and for everything that is written after it.
- The space of a removed point is free once the machine is off; putting the disk together can take a while.
- Android devices in testing mode, and VMs without a disk of their own, forget their changes anyway and have no points.

## Copies, larger disks, folders and ports

All of this is on the page of a machine that is off (*Clone* and *Settings*), and on the command line:

```powershell
ordovm vm clone work work-2                              # Android: ordovm android device clone
ordovm vm grow work 40                                   # GB; Android: ordovm android device grow
ordovm vm share work D:\projects --read-only             # Android: ordovm android device share
ordovm vm ports work 2222:22 8080:80                     # this computer's port, then the one inside
```

- A copy has everything that is on the disk, but no restore points. A copy of a Linux system gets a name, a machine ID and SSH
  keys of its own, and no ports of this computer. A copy of an Android device gets free ports, but apps take it for the same phone.
- A machine can have up to 64 GB of memory, as far as this computer has it.
- A disk can only become larger, up to 1024 GB, and only while the machine has no restore points. It takes space on this
  computer as it fills up.
- Linux finds the shared folder at `/mnt/host`, Android next to `Download` as `PC`. Every user inside can change what is in it,
  and what is deleted there is gone here too, unless it is shared read-only. Without a folder, nothing is shared.
- The ports are open on this computer only (`127.0.0.1`), not in the network.

## AI agents (MCP and HTTP)

`ordovm lab mcp` exposes 12 Android tools (`android_ui_tree`, `android_screenshot`, `android_tap`, `android_type`, `android_swipe`, `android_key`, `android_launch`, `android_shell`, `android_install_apk`, `android_logcat`, `android_reset`, `android_stats`) plus `lab_devices`, `lab_start` and `lab_stop` over stdio JSON-RPC 2.0.

Point any MCP-compatible client (Antigravity, Claude Code/Desktop, Cursor, Windsurf, Gemini CLI, Codex, etc.) at `ordovm`:

```json
{
  "mcpServers": {
    "ordovm": {
      "command": "C:/path/to/ordovm.exe",
      "args": ["lab", "mcp"]
    }
  }
}
```

Every tool takes an optional `device`; it can be left out while exactly one device runs. The lab is started in the background when needed and ends after ten idle minutes. People can watch and use the same live screens in the **OrdoVM** desktop app meanwhile.

`ordovm ai-serve --android --device <name>` and `ordovm mcp --attach <name|url>` still run or reach a single device without the lab.

## Memory

Android runs with 640 MB of memory or more; 768 MB is a good size for tests, and games want 2 GB. Below 900 MB it uses its own low-memory mode, and idle memory is compressed at every size.

RAM that a Linux machine has freed goes back to this computer after about two seconds, until the machine needs it again. That works
with Linux 5.7 and newer. What Linux keeps in memory of its files does not count as freed.

## Configuration

Host paths are resolved from the environment (see `crates/ordovm-vmm/src/paths.rs`):

| Variable | Purpose | Default |
| :--- | :--- | :--- |
| `ORDOVM_DATA_DIR` | Images, managed VMs, Android devices, shared folders | the folder chosen in the installer, else existing `E:\droidbox-data`, else `%LOCALAPPDATA%\OrdoVM` (`~/.local/share/ordovm` on Linux) |
| `ORDOVM_KERNEL` | Default Linux `bzImage` | `<data>\kernel`, else the installed one, else the WSL2 kernel |
| `ORDOVM_GUESTD` | Static musl `ordovm-guestd` | the installed one, else `$CARGO_TARGET_DIR` or `<data>\target` build output |
| `ORDOVM_API_TOKEN` | Bearer token for `ai-serve` / `mcp --attach <url>` | random token printed at startup |
| `CARGO_TARGET_DIR` | Build output (overrides `.cargo/config.toml`) | `E:/droidbox-data/target` |

## Security

What OrdoVM protects from what, and how to report a problem, is in [SECURITY.md](SECURITY.md). In short:

- The HTTP API binds to `127.0.0.1`, requires `Authorization: Bearer <token>` on every endpoint except `GET /health`, and refuses requests that carry a browser `Origin` header.
- Guests cannot reach host `127.0.0.1` services through `10.0.2.2` unless the VM is started with `--allow-host-loopback`.
- VirtIO-9P shares refuse paths whose real location (after symlinks / junctions) is outside the share root.

## Architecture

| Crate | Purpose |
| :--- | :--- |
| `ordovm-hv` | Cross-platform hardware hypervisor backend (`WinHvPlatform.dll` + `WinHvEmulation.dll` on Windows; `/dev/kvm` on Linux), including multi-vCPU activity state & XCR0 |
| `ordovm-mem` | Page-aligned Guest RAM (`VirtualAlloc`/`mmap`), fixed GPA layout, LZ4-compressed sparse snapshots, and EPT + host-DMA dirty-page restore |
| `ordovm-cpu` | x86_64 Long Mode bootstrap (GDT, 4-level identity page tables, ACPI 2.0 RSDP/XSDT/FADT/MADT/DSDT with `LNRO0005`, MP Table) |
| `ordovm-dev` | From-scratch UART 16550A, 24-pin IOAPIC, CMOS/RTC, user-space NAT + TCP port-forwarding, VirtIO-9P host shares, and VirtIO-MMIO v2 stack (`blk` with CoW overlay, `console`, `net`, `input`, `gpu` 2D, and 3D on the host's graphics card) |
| `ordovm-boot` | Direct 64-bit Linux `bzImage` & `vmlinux` ELF64 loader + pure-Rust `070701` CPIO initramfs builder |
| `ordovm-gpu` | Rendering on the host's graphics card without a window (`ordovm gpu`), and a renderer for the 3D commands of guests (virgl). Android devices use it with `--host-graphics` |
| `ordovm-snap` | Live multi-vCPU + LAPIC + XSAVE + XCR0 + ActivityState + Device + LZ4-native RAM Snapshot/Restore (`DBXSNAP2`) |
| `ordovm-vmm` | MicroVM lifecycle orchestrator, persistent managed VM store, `VcpuRunner`, and CRC32-framed VirtIO-Console RPC client |
| `ordovm-guestd` | Static `x86_64-unknown-linux-musl` Rust PID 1 init, Android guest agent (`cmd input`, `uiautomator`, `/ipc/hwcomposer.sock` → `DBXF` zero-copy 60 Hz frame stream, `logcat`), and container launcher |
| `ordovm-image` | Pure-Rust OCI registry puller, USTAR tar/gzip/ISO-9660 inspector, CPIO initramfs packer, and AOSP stripper |
| `ordovm-android` | Complete Android 12 (Redroid) stack: in-VM Android kernel builder, ext4 disk provisioning, persistent `DeviceStore`, and LZ4 Quick-Boot cache |
| `ordovm-proto` | Shared CRC32-verified framing (`DBX1`), RPC envelopes, CI outcomes, and Semantic UI Tree types |
| `ordovm-ci` | Parallel multi-VM CI/CD Test Runner (1 WHPX/KVM MicroVM per worker), per-test Dirty-Page Reset, JUnit XML & JSON reports |
| `ordovm-ai` | Compact Semantic UI Tree XML→JSON optimizer, on-demand WebP/JPEG/PNG capture, `logcat` crash/ANR parser, HTTP/1.1 API, live `api.json` discovery, `RemoteHttpRuntime`, and universal MCP JSON-RPC 2.0 server |
| `ordovm-lab` | Background service that owns running Android devices and Linux VMs (one process each): boot queue, one token-protected HTTP API, live screen & touch stream, Linux text consoles, and one MCP server for all devices; the GUI and CLI are its clients |
| `ordovm-gui` | Native `iced 0.14` desktop app: library of Android devices and Linux VMs with tabs, tools and a home page, a terminal of its own (colours, full-screen programs, scrollback, copy and paste), live 60 Hz zero-copy `DBXF` Android screen, `< 1 ms` real-time `VirtIO-Input` touch/drag, scroll wheel, drag-and-drop APK, clipboard paste, rotate, hardware keys, AI Activity & Logcat inspector, and 1-click universal MCP config |
| `ordovm-cli` | Single native `ordovm` CLI binary |
