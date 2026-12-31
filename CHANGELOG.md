# Changelog

What is new in every version of OrdoVM.

## [0.1.3] - 2026-12-31

### Added
- Letters of every language can be typed into Android. Emoji come in with Ctrl+V and from AI agents. What was copied there before
  stays copied.
- The disk of another virtual machine (a plain `.img` with partitions) starts with the kernel of its own system. For disks of VMware,
  VirtualBox and others, `vm import` says how to make a plain one of them.

### Fixed
- When the disk of the computer is full, a machine waits until there is room again, and the window says so. Before, the machine got errors.
- Going back to a restore point that fails keeps the present state, and a damaged list of restore points deletes nothing.
- Two machines cannot write to the same disk file at once. A copied machine folder uses its own disk.
- `disk create` and `disk build-rootfs` no longer write over a file that is there already.
- Several programs can add to one file in a shared folder without losing lines.
- Stop no longer waits for a command that runs in the machine. Android writes everything to its disk also then. When the power had to be
  cut, OrdoVM says so.
- Uploads arrive complete also when the program closes its connection right after the last byte.
- A command that prints without end no longer fills the memory of the machine. Its output is cut off with a note.
- Programs in Linux that ask the graphics card for very large textures no longer hang.
- Text in many colours no longer holds up the window.
- The second click of a double click neither closes a window nor removes a restore point.
- The clock of a new Linux is right also where Windows uses an old name of the time zone, like Calcutta or Kiev.
- Linux is told the speed of the clock on processors that are not from Intel, too.

### Changed
- Stricter checks in many places. We recommend this update to everybody.

## [0.1.2] - 2026-12-30

### Fixed
- Apps can be installed in Android again: by dropping the file, with *Install app*, with the command and by AI agents.
- A download no longer stops for good when the machine is busy for a moment.
- Linux is shut down properly also when its agent does not answer. Before, it was switched off, and its disk had to be repaired
  at the next start.
- The settings of a Linux machine are not lost when the power fails while they are saved.
- Settings that are changed in two places at once, or while a machine starts, no longer overwrite each other.
- A machine that cannot be paused in time runs on.
- An Android device that was suspended goes on also when the time of its start cannot be written down.

### Changed
- Stricter checks in many places. We recommend this update to everybody.

## [0.1.1] - 2026-12-29

### Changed
- A new Linux is set up much faster, above all on a hard disk: it no longer waits for the disk after every step. On the test
  computer, installing the packages of an Ubuntu desktop took half a minute instead of nine. The download takes as long as before.

## [0.1.0] - 2026-12-29

The first version for everybody. It runs on Windows 10 and 11.

### Android
- Android 12 in a window: touch with the mouse, type, turn it, drop an app file on it to install it.
- Devices keep what you install, or start fresh every time, which is good for tests.
- Games can draw on the graphics card of this computer. It works with 640 MB of memory or more.

### Linux
- Ubuntu 22.04, 24.04 and 26.04, Debian 12 and 13, and Fedora 45 are made ready with one form or one command: your own user, `sudo`,
  services and SSH.
- A graphical desktop in a window of its own, with sound, shared copied text and, if you want, the graphics card (OpenGL 3.3, WebGL).
- Any other Linux from its ISO file, also with a graphical installer. Tried: Debian 13.8, Alpine 3.25, Linux Mint 27, Ubuntu 26.04.1
  and Fedora 45.
- The kernel has what Docker, Podman and WireGuard need.
- Memory that a machine has freed goes back to this computer.

### All machines
- *Suspend* and *Resume*, *Restore points*, *Clone*, larger disks, a shared folder, and ports that lead into a machine.
- Machines run in the background: they go on when the window is closed, and after this computer has slept.
- Everything in the window can be done with the command `ordovm`, too.

### AI agents
- One MCP server with 15 tools: see the screen of an Android device, tap, type, install apps, read its log.
- An HTTP API that does the same.

### Setup
- One setup file of about 36 MB installs, updates and removes OrdoVM without administrator rights. It never touches your machines.

### Known limits
- Tested on one computer, with an Intel processor and graphics card.
- No microphone, no USB devices, no network between machines, no IPv6 for them, and one screen per machine.
- Windows as a guest does not work. OrdoVM itself does not run on Linux yet as it does on Windows, and not on a Mac.
- The setup file is not signed, so Windows warns when you start it.
