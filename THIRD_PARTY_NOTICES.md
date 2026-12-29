# Third-party notices

OrdoVM is written from scratch, but it is made with libraries of other people and comes with the Linux kernel. All of it may be
used under both licenses of OrdoVM ([AGPL-3.0 or commercial](COMMERCIAL.md)), as long as these notices stay with it.

An installed OrdoVM has the full text of every license next to the programs, in `THIRD-PARTY.txt` and `KERNEL.txt`. The tool
that makes the setup file writes both, and it stops at a library whose license does not fit.

## In the programs

| What | License |
| --- | --- |
| About 240 Rust libraries, listed in [Cargo.lock](Cargo.lock), and the standard library of Rust | MIT, Apache-2.0, BSD, ISC, Zlib, BSL-1.0, Unicode-3.0, CC0-1.0 |
| [`vendor/iced_tiny_skia`](vendor/README.md), changed for OrdoVM | [MIT](vendor/iced_tiny_skia/LICENSE) |
| Names, numbers and structures in `crates/ordovm-gpu/src/virgl`, which follow `virgl_hw.h` of [Mesa](https://mesa3d.org) | [MIT](crates/ordovm-setup/licenses/mesa-virgl.txt), © 2014, 2015 Red Hat |
| [MinGW-w64](https://www.mingw-w64.org), the C runtime of the Windows programs | [its own, permissive](crates/ordovm-setup/licenses/mingw-w64-runtime.txt), and [winpthreads](crates/ordovm-setup/licenses/winpthreads.txt) |
| [musl](https://musl.libc.org), the C library of `ordovm-guestd` | [MIT](crates/ordovm-setup/licenses/musl.txt) |

## Next to the programs

`ordovm-kernel` is [Linux](https://kernel.org), a program of its own under the
[GNU GPL, version 2](crates/ordovm-setup/licenses/GPL-2.0.txt). It keeps that license whichever one you have for OrdoVM. Its settings
are in [`kernel_config.rs`](crates/ordovm-android/src/kernel_config.rs); the changes to its source are in
[`linux.patch`](crates/ordovm-android/src/linux.patch), and they are under the GPL, version 2, too. The complete source is in
`ordovm-kernel-source.tar`, next to every `OrdoVM-Setup.exe`. `ordovm android build-kernel` builds it.

## Downloaded when you ask for it

Android (the image of [redroid](https://github.com/remote-android/redroid-doc)), Ubuntu, Debian, Fedora, Alpine and their packages come
from their publishers, under their own licenses. They are not part of OrdoVM.

Android is a trademark of Google LLC, Linux of Linus Torvalds, Windows of Microsoft. The other names belong to their owners. None of
them has anything to do with OrdoVM.
