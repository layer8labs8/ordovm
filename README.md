<div align="center">

<img src="assets/ordovm.svg" width="84" height="84" alt="OrdoVM logo: a tent" />

# OrdoVM

**Android phones and Linux computers in a window on your PC.**

Light, quick to start, and written from scratch in Rust. No QEMU, no Docker.

[![Newest version](https://img.shields.io/github/v/release/layer8labs8/ordovm?style=flat&color=f97316&label=version)](https://github.com/layer8labs8/ordovm/releases)
[![Downloads](https://img.shields.io/github/downloads/layer8labs8/ordovm/total?style=flat&color=f97316&label=downloads)](https://github.com/layer8labs8/ordovm/releases)
[![Stars](https://img.shields.io/github/stars/layer8labs8/ordovm?style=flat&color=f97316&label=stars)](https://github.com/layer8labs8/ordovm/stargazers)
![Windows 10 and 11](https://img.shields.io/badge/Windows-10%20%7C%2011-f97316?style=flat)
![Android 12](https://img.shields.io/badge/Android-12-f97316?style=flat)
![Ubuntu, Debian and Fedora](https://img.shields.io/badge/Linux-Ubuntu%20%7C%20Debian%20%7C%20Fedora-f97316?style=flat)
![100% Rust](https://img.shields.io/badge/Rust-100%25-1f1f23?style=flat)
![Works with AI agents](https://img.shields.io/badge/AI%20agents-MCP-1f1f23?style=flat)
[![License: AGPL-3.0 or commercial](https://img.shields.io/badge/license-AGPL--3.0%20%2F%20Commercial-1f1f23?style=flat)](COMMERCIAL.md)

[What it does](#what-it-does) · [Pictures](#pictures) · [Quick start](#quick-start) · [AI agents](#let-an-ai-use-it) · [Sponsors](#sponsors) · [Contact](#contact) · [Reference](REFERENCE.md)

<br />

<img src="assets/ordovm_preview.png" width="880" alt="The OrdoVM window with its library of machines, and an Android phone next to it" />

</div>

<h2 align="center" id="sponsors">Sponsors</h2>

<p align="center">
  <a href="SPONSORS.md">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/sponsor-dark.svg" />
      <img src="assets/sponsor-light.svg" width="880" alt="Your logo here. Become the first OrdoVM sponsor." />
    </picture>
  </a>
</p>

<p align="center">
  OrdoVM is made by one independent developer. Sponsors help pay for test computers and graphics cards.<br />
  Write to <a href="mailto:layer8labs8@gmail.com?subject=OrdoVM%20sponsorship">layer8labs8@gmail.com</a>.
</p>

## What it does

- 📱 **Android in a window.** Touch it with the mouse, type, turn it, and drop an app file on it to install the app.
- 🐧 **Ubuntu in two minutes.** Choose a name and press *Create*. You get your own user, `sudo`, SSH and the usual tools.
- 💿 **Other systems, too.** Debian and Fedora are made the same way. Anything else you install from its own ISO file, also with a graphical installer.
- 🖥️ **A Linux desktop, if you want one.** Tick *Desktop* and get windows, files and a browser, with your mouse, keyboard and speakers.
- 🎮 **Games on your graphics card.** 3D is drawn by the real card of your computer.
- ⚡ **Light.** A resting Ubuntu uses about 50 MB of memory and is ready in about 6 seconds.
- 🤖 **Made for AI agents too.** Claude, Cursor, Gemini and others can look at the screen, tap and type.
- ⏸️ **Stop in the middle, go on later.** *Suspend* keeps everything that is open; *Resume* brings it back in seconds.
- ⏪ **Go back when something breaks.** Make a *restore point* before you try something; one click brings everything back.
- 📂 **Share a folder.** Pick a folder of your PC, and Linux and Android find it inside. *Clone* makes a second machine from one you like.
- 💾 **Nothing gets lost.** What you install stays, or starts fresh every time if you prefer that for tests.

## Pictures

<table>
  <tr>
    <td width="50%"><img src="assets/linux.png" alt="Ubuntu in the terminal window of OrdoVM" /></td>
    <td width="50%"><img src="assets/game.png" alt="The game SuperTuxKart on an Android device" /></td>
  </tr>
  <tr>
    <td align="center"><b>Linux</b><br />Ubuntu 24.04 in its own terminal window</td>
    <td align="center"><b>Games</b><br />SuperTuxKart on Android, 47 to 50 pictures per second on a laptop with Intel UHD 620</td>
  </tr>
</table>

## Quick start

**1. Download** `OrdoVM-Setup.exe` (about 36 MB) from [Releases](https://github.com/layer8labs8/ordovm/releases). You need
Windows 10 or 11 with 64 bits.

**2. Start it.** It installs OrdoVM for your user, without administrator rights. If a part of Windows that runs virtual machines is
off, it offers to turn it on; only that asks for an administrator.

The program is not signed yet, so Windows may show "Windows protected your PC": choose *More info*, then *Run anyway*. To see
that your file is the real one, compare its number with the one in `SHA256SUMS.txt` on the same page:

```powershell
Get-FileHash .\OrdoVM-Setup.exe
```

**3. Make your first Linux.**

1. Open OrdoVM and press **+ New**, then **New Linux**.
2. Choose a system, like Ubuntu 24.04, and a name for your user. A graphical desktop is a switch in the same form.
3. Press **Create**. After about two minutes, press **Start**.

Android downloads [its system](REFERENCE.md#prepare-android-once) (about 650 MB) when you create the first device.

**Or build it yourself.** You need [Rust](https://rustup.rs), and the
[reference](REFERENCE.md#build-it-on-another-computer) shows what to set up first:

```powershell
git clone https://github.com/layer8labs8/ordovm.git
cd ordovm
cargo build --release --target x86_64-unknown-linux-musl -p ordovm-guestd
cargo build --release -p ordovm-cli -p ordovm-gui
```

A Linux desktop and Android then need [OrdoVM's own kernel](REFERENCE.md#a-linux-desktop), too. The setup file brings it.

**You like the command line more?**

```powershell
ordovm vm create work --system ubuntu-24 --ram 512     # make a complete Ubuntu
ordovm lab up work                                     # start it
ordovm lab console work                                # use it
ordovm lab suspend work                                # keep it as it is; `up` goes on from there
ordovm lab point add work "before the update"          # make a restore point; the machine runs on
ordovm lab point restore work "before the update"      # go back to it
ordovm lab down work                                   # turn it off
```

## Let an AI use it

Add this to your AI program, and it can use the Android devices while you watch:

```json
{
  "mcpServers": {
    "ordovm": { "command": "C:/Users/<you>/AppData/Local/Programs/OrdoVM/ordovm.exe", "args": ["lab", "mcp"] }
  }
}
```

It works with every program that speaks MCP. [All tools and the HTTP API](REFERENCE.md#ai-agents-mcp-and-http).

## Good to know

- OrdoVM is still in development. It has been tested on one Windows computer with an Intel graphics card; NVIDIA and AMD are
  untested.
- The Linux desktop plays sound, but has no microphone. On a Linux host it is silent for now.
- Machines have internet, but do not see each other, and USB devices cannot be given to them yet.
- Windows as a guest does not work.

What has changed is in the [changelog](CHANGELOG.md).

## Contact

Questions, ideas or something broken? Write to **[layer8labs8@gmail.com](mailto:layer8labs8@gmail.com?subject=OrdoVM)**.

Found a security problem? Please [tell me in private](SECURITY.md). Want to help? [Here is how](CONTRIBUTING.md).

## License

Free under the [GNU AGPL-3.0](LICENSE). A [commercial license](COMMERCIAL.md) is available for closed-source products.
For licensing: **layer8labs8@gmail.com**. The work of others in it: [third-party notices](THIRD_PARTY_NOTICES.md).

Copyright © 2026 layer8labs8

<p align="center"><sub>🏕️ <i>Ordo</i> was the camp from which a khan ruled. This one is for your machines.</sub></p>
