# Security

## Supported versions

Only the newest version gets security fixes.

| Version | Supported |
| --- | --- |
| `0.1.x` | Yes |

## Report a problem

Please **do not** open a public issue for a security problem. Write in private:

- with *Security* → *Advisories* → *Report a vulnerability* on GitHub, or
- to **layer8labs8@gmail.com**.

Tell which version you use, how to repeat the problem and what somebody could do with it. You get an answer within 72 hours.

## What protects what

OrdoVM is young, and nobody else has examined its security yet. Do not rely on it alone to run malware or programs of an attacker.

**A machine and this computer**

- Every machine is a virtual machine of the processor (*Windows Hypervisor Platform*), and runs in a process of its own with the
  rights of your user, not of an administrator.
- A machine sees nothing of your files, except a folder that you share with it. Links that lead out of that folder are refused.
  What a machine deletes in it is really gone, unless you share it read-only.
- With the graphics card switched on, commands of the machine reach the graphics driver of this computer. That is more for an attacker to try. It is off
  unless you switch it on; leave it off for programs that you do not trust.
- Copied text is shared with a Linux desktop. A switch in its settings turns that off.

**The network**

- Machines are behind a network of their own. Nothing from outside can reach them, and they do not see each other.
- Ports that you open into a machine listen on `127.0.0.1`, for this computer only.
- A machine reaches the internet and also your home or office network, like any program on this computer. It cannot reach what listens on
  `127.0.0.1` here, unless it is started with `--allow-host-loopback`.

**Programs on this computer**

- The service that runs the machines listens on `127.0.0.1` and asks for a random token with every request, except `GET /health`. It refuses
  requests that come from web pages. The token is in a file in the data folder: whoever can read that folder can use the machines.
- `adb` of an Android device listens on `127.0.0.1` and asks for no key, so every program on this computer can use the device. Do not
  keep accounts in it that matter to you.
- An AI program that you connect can do everything inside your Android devices, and start and stop them.

**Downloads**

- Android, Fedora and the source of the kernel are checked against the SHA-256 numbers that their publishers give.
- Ubuntu, Debian and Alpine come over HTTPS from their publishers, but their numbers are not checked yet.
- `OrdoVM-Setup.exe` is not signed yet. Its SHA-256 number is in `SHA256SUMS.txt` next to it. Download it only from the
  [releases of this repository](https://github.com/layer8labs8/ordovm/releases).
