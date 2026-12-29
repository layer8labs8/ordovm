# Contributing to OrdoVM

Thank you for wanting to help! Bug reports are as welcome as code.

## Report a problem

Open an issue and tell:

- what you did, what you expected and what happened,
- your version of Windows, processor and graphics card,
- what `ordovm check` prints.

OrdoVM has only been tested on one computer so far, with an Intel graphics card. A report from an AMD processor or an NVIDIA or
AMD graphics card helps a lot, also when everything works.

A security problem does not belong in an issue: see [SECURITY.md](SECURITY.md).

## Principles

1. **Everything is written in Rust,** and it does not start QEMU, Docker or other virtual machine programs.
2. **It has to stay light.** OrdoVM is made for ordinary laptops: memory, start time and what an idle machine costs matter.
3. **Machines are never lost.** An update, a crash or a removed OrdoVM must leave the disks of the user as they are.
4. **Measured claims only.** If a change makes something faster or smaller, say how you measured it, before and after.
5. **Simple English** in the window, the messages and the documents.

## Build and test

The [reference](REFERENCE.md#build-it-on-another-computer) shows how to set up a computer. Then:

```powershell
cargo test -p ordovm-gui                 # the tests of one part
cargo test --workspace                   # all of them
```

- Tests that start a small machine need *Windows Hypervisor Platform*. Without it they fail, unless you set
  `ORDOVM_SKIP_HYPERVISOR_TESTS=1`.
- Some tests are marked `ignored`: they need a running machine, the internet or more time. Each says what it needs. Run those
  that belong to your change: `cargo test -p <part> <name of the test> -- --ignored`.
- With little memory, build with `-j 2`.

The [table of the parts](REFERENCE.md#architecture) shows where to look for what.

## Pull requests

- [ ] One change per commit, with one short sentence that says what is different now.
- [ ] The tests of the parts that you changed pass, and a fixed bug has a test where that is possible.
- [ ] No new compiler warnings.
- [ ] You tried it on a real machine, and the text says which one (Ubuntu, Android, a system from an ISO file).
- [ ] A new library has a license that fits [both licenses of OrdoVM](COMMERCIAL.md): MIT, Apache-2.0, BSD and the like, not GPL.
- [ ] Your first pull request has the line with which you agree to the [Contributor License Agreement](CLA.md).

For something large, please open an issue first, so that nobody works for nothing.

## License

OrdoVM is under the [GNU AGPL-3.0](LICENSE) and a separate [commercial license](COMMERCIAL.md). Changes to the Linux kernel are under
the GNU GPL, version 2.
