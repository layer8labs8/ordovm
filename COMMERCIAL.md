# Licensing

OrdoVM is dual-licensed.

## 1. Open source: GNU AGPL-3.0 (free)

The full source code is available under the GNU Affero General Public License v3.0
(see [LICENSE](LICENSE)). You can use, study, modify and share OrdoVM for free, including
for commercial purposes, as long as you follow the AGPL. In short:

- Using OrdoVM on your own computer: free, no conditions.
- Open-source projects: free. If you distribute a program that includes or links OrdoVM
  (for example `ordovm.exe` bundled in your app, or one of its crates), the whole program must
  be released under the AGPL-3.0, with its source code.
- If you modify OrdoVM and let users interact with it over a network, you must offer them
  the source code of your modified version.

## 2. Commercial license (paid)

If you want to embed OrdoVM in a closed-source product, or ship it without the AGPL
obligations, you need a commercial license. It allows you to:

- bundle OrdoVM in proprietary software,
- keep your own source code private,
- modify OrdoVM without publishing your changes.

Contact: **layer8labs8@gmail.com**

## What comes with it

The Linux kernel in the setup file (`ordovm-kernel`) is a program of its own under the GNU GPL, version 2, with both licenses
of OrdoVM. Whoever passes it on has to follow that license, which means offering its source code
(`ordovm-kernel-source.tar`, next to every setup file). The libraries inside
OrdoVM ask only for their notices to stay with it. Both are in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## What runs inside

Linux, Android and the apps in your virtual machines are not part of OrdoVM. They keep their own
licenses, and neither license of OrdoVM changes that.

## Contributing

Contributions are welcome. Because OrdoVM is dual-licensed, contributors are asked to agree
to the [Contributor License Agreement](CLA.md) before a pull request can be merged.
