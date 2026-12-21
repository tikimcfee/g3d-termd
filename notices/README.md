# notices/

Licence texts that a project linked into `g3d-termd` owes and that its vendored package leaves
out. `make notices` (`crates/g3d-vendor`) adds the files of `notices/<project>/` to that project's
entry, where `<project>` is its name in Ghostty's third-party report
(`vendor/ghostty/deps/libghostty-vt-third-party.json`). It refuses a linked project with fewer
licence files than its licence expression has `AND` terms, which is how a gap shows up here.

Each file is a verbatim copy; say where it came from.

- `uucode/LICENSE_Bjoern_Hoehrmann`, `uucode/LICENSE_unicode`: uucode's `LICENSE.md` points to
  `licenses/` for these two, and the package Ghostty's dependency tarball carries has no such
  directory. From https://github.com/jacobsandlund/uucode at commit
  `1fb73433bba5d93366c57f23ff2e9d7939746500` (the commit Ghostty 1.0.1 pins), `licenses/`.
