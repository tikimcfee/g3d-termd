# notices/

Verbatim third-party licence texts bundled by `make notices` (`crates/xtask/src/notices.rs`)
alongside `crates/g3d-vt/NOTICE` and `crates/glyph-unicode/NOTICE` for the pure-Rust MIT and
Unicode-3.0 algorithms and tables ported into the workspace.

Each file is a verbatim copy; say where it came from:

- `ghostty/LICENSE`: Ghostty's MIT licence text (https://github.com/ghostty-org/ghostty, tag
  `vt-1.0.1`), covering VT parser/screen/OSC/SGR/input-encoding algorithms ported into `g3d-vt`
  and `g3d-termd`.
- `uucode/LICENSE_Bjoern_Hoehrmann`, `uucode/LICENSE_unicode`: verbatim MIT licence for Bjoern
  Hoehrmann's UTF-8 DFA decoder and verbatim Unicode-3.0 licence for UCD 15.1.0 tables, from
  https://github.com/jacobsandlund/uucode at commit `1fb73433bba5d93366c57f23ff2e9d7939746500`.
