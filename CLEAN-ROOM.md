# Clean-room rules

Method Launcher is an independent, clean-room tool that installs, updates and opens the Method
apps. It is written from public documentation and our own apps' public releases only.

**Allowed sources**
- Public platform documentation for finding, installing and opening apps: the system's
  developer docs, manual pages and published specifications (disk images and bundles,
  code signing and notarisation, uninstall entries, desktop entries, AppImage, Debian
  packages, polkit, login items).
- Published file formats: minisign's documented key and signature format, `sha256sum`
  output, Mach-O as the platform documents it, the GitHub releases API.
- Our own apps' public releases and their documented command-line options.
- Ordinary use of other launchers and installers through their UI, to learn what people
  expect. Restate it in our own words.

**Never**
- Decompile, disassemble, debug or trace another vendor's launcher, installer, updater or
  store client.
- Copy another vendor's code, text, labels beyond a few-word common term, layouts as
  designed, icons, images or bundled lists.
- Read, port or paste code from other open-source launchers or installers for features
  here. Their READMEs and docs are fine for concepts. Libraries we depend on under their
  licences are not covered by this rule.

**Habits**
- Every research note opens with a `Source:` line and a `Clean-room:` line (behavior in our
  own words, no copied text, the source stays outside the repo).
- Test fixtures are small and synthetic, or our own apps' published release files (the
  `SHA256SUMS` and `.minisig` files in `crates/core/fixtures/`). Nothing from another
  vendor's product is committed.
