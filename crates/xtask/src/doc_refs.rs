//! Documentation reference, protocol-version parity, and embedded NOTICE verifier
//! (`xtask doc-refs`, also run inside `xtask check`).
//!
//! Catches three classes of silent drift:
//! 1. Backticked repo-relative paths in `README.md`, `AGENTS.md`, and `docs/*.md` that no longer
//!    exist on disk.
//! 2. `docs/PROTOCOL.md`'s live `WELCOME` and `Status` JSON examples drifting from `ENGINE`
//!    (`crates/g3d-termd/src/server.rs`) or `PROTO` (`crates/g3d-wire/src/msg.rs`).
//! 3. Embedded third-party NOTICE files (`notices.rs::EMBEDDED_NOTICES`) disappearing, emptying,
//!    or diverging from the verbatim Unicode-3.0 licence text in `notices/uucode/LICENSE_unicode`.

use crate::notices::EMBEDDED_NOTICES;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

const REPO_DIR_PREFIXES: &[&str] = &["crates/", "docs/", "notices/", "vendor/", ".cargo/", "xtask/"];

const REPO_ROOT_FILES: &[&str] = &[
    "Makefile",
    "Cargo.toml",
    "Cargo.lock",
    "deny.toml",
    "about.toml",
    "about.hbs",
    "rustfmt.toml",
    "LICENSE",
    "README.md",
    "AGENTS.md",
];

/// Summary of a passing `doc-refs` check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocRefsSummary {
    pub markdown_files: usize,
    pub paths_checked: usize,
    pub engine: String,
    pub proto: [u32; 2],
    pub notice_files: usize,
}

/// Runs all `doc-refs` checks against `root` and prints a summary line on success.
pub fn run(root: &Path) -> Result<(), String> {
    let summary = check_doc_refs(root)?;
    println!(
        "doc-refs: ok ({} markdown files, {} repo paths, PROTOCOL.md engine={} proto=[{}, {}], {} notice files)",
        summary.markdown_files,
        summary.paths_checked,
        summary.engine,
        summary.proto[0],
        summary.proto[1],
        summary.notice_files,
    );
    Ok(())
}

/// Verifies backticked doc paths, `PROTOCOL.md` `ENGINE`/`PROTO` parity, and embedded NOTICE
/// licence parity under `root`. Fails loud listing every violation found.
pub fn check_doc_refs(root: &Path) -> Result<DocRefsSummary, String> {
    let mut errors = Vec::new();
    let (markdown_files, paths_checked) = check_markdown_paths(root, &mut errors);
    let (engine, proto) = check_protocol_parity(root, &mut errors);
    let notice_files = check_embedded_notices(root, &mut errors);

    if errors.is_empty() {
        Ok(DocRefsSummary { markdown_files, paths_checked, engine, proto, notice_files })
    } else {
        Err(format!("doc-refs found {} issue(s):\n  - {}", errors.len(), errors.join("\n  - ")))
    }
}

/// Collects `README.md`, `AGENTS.md`, and sorted `docs/*.md` relative paths under `root`.
fn collect_markdown_files(root: &Path, errors: &mut Vec<String>) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for top in ["README.md", "AGENTS.md"] {
        let rel = PathBuf::from(top);
        if root.join(&rel).is_file() {
            files.push(rel);
        } else {
            errors.push(format!("{top}: required markdown file is missing"));
        }
    }
    let docs_dir = root.join("docs");
    match fs::read_dir(&docs_dir) {
        Ok(entries) => {
            let mut docs_md = Vec::new();
            for entry in entries {
                match entry {
                    Ok(e) => {
                        let path = e.path();
                        if path.is_file()
                            && path.extension().and_then(|s| s.to_str()) == Some("md")
                            && let Some(name) = path.file_name()
                        {
                            docs_md.push(PathBuf::from("docs").join(name));
                        }
                    }
                    Err(e) => errors.push(format!("docs/: failed reading directory entry: {e}")),
                }
            }
            docs_md.sort();
            if docs_md.is_empty() {
                errors.push("docs/: contains no markdown files".to_owned());
            }
            files.extend(docs_md);
        }
        Err(e) => errors.push(format!("docs/: cannot read directory: {e}")),
    }
    files
}

/// Returns `(heading_level, heading_title)` for an ATX markdown heading line (`# ...`).
fn parse_heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    Some((hashes, rest.trim()))
}

/// Whether a markdown heading opens an explicitly historical or unbuilt prose section.
fn is_historical_heading(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    lower.starts_with("not built:") || lower.starts_with("historical") || lower.contains("(historical)")
}

/// Returns the fence marker character and count if `line` opens or closes a fenced code block.
fn fence_delimiter(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start();
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    (count >= 3).then_some((ch, count))
}

/// Scans `line` for inline backtick-delimited code spans while tracking spans that wrap across
/// consecutive lines of a markdown paragraph (`D2`). `open` holds `(tick_len, start_line, buf)`
/// while inside a multi-line span; callers reset `open = None` on blank lines, headings, and fences.
fn scan_inline_backticks_line(
    line: &str,
    line_no: usize,
    open: &mut Option<(usize, usize, String)>,
    out: &mut Vec<(usize, String)>,
) {
    let bytes = line.as_bytes();
    let mut i = 0;

    if let Some((need_ticks, start_line, mut buf)) = open.take() {
        let mut closed_at = None;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                let close_start = i;
                while i < bytes.len() && bytes[i] == b'`' {
                    i += 1;
                }
                if i - close_start == need_ticks {
                    closed_at = Some(close_start);
                    break;
                }
            } else {
                i += 1;
            }
        }
        if let Some(close_start) = closed_at {
            buf.push(' ');
            buf.push_str(&line[..close_start]);
            out.push((start_line, buf));
        } else {
            buf.push(' ');
            buf.push_str(line);
            *open = Some((need_ticks, start_line, buf));
            return;
        }
    }

    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let open_start = i;
        while i < bytes.len() && bytes[i] == b'`' {
            i += 1;
        }
        let tick_len = i - open_start;
        let content_start = i;
        let mut found = None;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                let close_start = i;
                while i < bytes.len() && bytes[i] == b'`' {
                    i += 1;
                }
                if i - close_start == tick_len {
                    found = Some(&line[content_start..close_start]);
                    break;
                }
            } else {
                i += 1;
            }
        }
        if let Some(span) = found {
            out.push((line_no, span.to_owned()));
        } else {
            *open = Some((tick_len, line_no, line[content_start..].to_owned()));
            break;
        }
    }
}

/// Strips an optional `:LINE` or `:START-END` suffix from a path token.
fn strip_line_suffix(span: &str) -> &str {
    let Some((base, suffix)) = span.rsplit_once(':') else {
        return span;
    };
    if suffix.is_empty() {
        return span;
    }
    let is_line_spec = match suffix.split_once('-') {
        Some((a, b)) => {
            !a.is_empty()
                && !b.is_empty()
                && a.bytes().all(|c| c.is_ascii_digit())
                && b.bytes().all(|c| c.is_ascii_digit())
        }
        None => suffix.bytes().all(|c| c.is_ascii_digit()),
    };
    if is_line_spec && !base.is_empty() { base } else { span }
}

/// Extracts a repo-relative path candidate from a backticked span, or `None` if the span is a
/// URL, CLI flag, glob/placeholder, command snippet, or non-path identifier.
fn repo_path_candidate(span: &str) -> Option<&str> {
    if span.is_empty()
        || span.starts_with('-')
        || span.contains("://")
        || span.chars().any(|c| c.is_whitespace() || matches!(c, '*' | '?' | '<' | '>' | '{' | '}' | '[' | ']' | '$'))
    {
        return None;
    }
    let stripped = strip_line_suffix(span);
    if REPO_DIR_PREFIXES.iter().any(|p| stripped.starts_with(p)) || REPO_ROOT_FILES.contains(&stripped) {
        return Some(stripped);
    }
    None
}

fn check_markdown_paths(root: &Path, errors: &mut Vec<String>) -> (usize, usize) {
    let files = collect_markdown_files(root, errors);
    let mut paths_checked = 0usize;

    for rel in &files {
        let full = root.join(rel);
        let text = match fs::read_to_string(&full) {
            Ok(t) => t,
            Err(e) => {
                errors.push(format!("{}: cannot read file: {e}", rel.display()));
                continue;
            }
        };

        let mut fence: Option<(char, usize)> = None;
        let mut skip_section_level: Option<usize> = None;
        let mut in_historical_note = false;
        let mut open_backticks: Option<(usize, usize, String)> = None;
        let mut line_spans: Vec<(usize, String)> = Vec::new();

        for (idx, line) in text.lines().enumerate() {
            let line_no = idx + 1;

            if let Some((fch, flen)) = fence {
                if let Some((ch, len)) = fence_delimiter(line)
                    && ch == fch
                    && len >= flen
                    && line.trim()[len..].trim().is_empty()
                {
                    fence = None;
                }
                continue;
            }
            if let Some(delim) = fence_delimiter(line) {
                open_backticks = None;
                fence = Some(delim);
                continue;
            }

            if let Some((level, title)) = parse_heading(line) {
                open_backticks = None;
                in_historical_note = false;
                if skip_section_level.is_some_and(|skip_lvl| level <= skip_lvl) {
                    skip_section_level = None;
                }
                if skip_section_level.is_none() && is_historical_heading(title) {
                    skip_section_level = Some(level);
                }
                continue;
            }

            if skip_section_level.is_some() {
                open_backticks = None;
                continue;
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                open_backticks = None;
            }
            if in_historical_note {
                if trimmed.is_empty() || trimmed.ends_with(")*") {
                    in_historical_note = false;
                }
                continue;
            }
            if trimmed.starts_with("*(Historical note:") {
                open_backticks = None;
                if !trimmed.ends_with(")*") {
                    in_historical_note = true;
                }
                continue;
            }

            line_spans.clear();
            scan_inline_backticks_line(line, line_no, &mut open_backticks, &mut line_spans);
            for (span_line, span) in &line_spans {
                let Some(candidate) = repo_path_candidate(span) else { continue };
                paths_checked += 1;
                let check_rel = candidate.trim_end_matches('/');
                let has_parent_ref =
                    Path::new(check_rel).components().any(|c| matches!(c, std::path::Component::ParentDir));
                if has_parent_ref || !root.join(check_rel).exists() {
                    errors.push(format!(
                        "{}:{span_line}: dead repo path `{span}` (missing `{candidate}`)",
                        rel.display()
                    ));
                }
            }
        }
    }

    (files.len(), paths_checked)
}

/// Parses `pub const ENGINE: &str = "...";` from `crates/g3d-termd/src/server.rs`.
fn parse_engine_const(src: &str) -> Option<String> {
    for line in src.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("pub const ENGINE: &str = \"") else { continue };
        let Some(end) = rest.find('"') else { continue };
        return Some(rest[..end].to_owned());
    }
    None
}

/// Parses `pub const PROTO: [u32; 2] = [major, minor];` from `crates/g3d-wire/src/msg.rs`.
fn parse_proto_const(src: &str) -> Option<[u32; 2]> {
    for line in src.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("pub const PROTO: [u32; 2] = [") else { continue };
        let Some(end) = rest.find(']') else { continue };
        let mut parts = rest[..end].split(',').map(|p| p.trim().parse::<u32>().ok());
        let major = parts.next()??;
        let minor = parts.next()??;
        if parts.next().is_some() {
            return None;
        }
        return Some([major, minor]);
    }
    None
}

/// Extracts `(start_line_no, body)` for every ```` ```json ```` fenced code block in a markdown file.
fn extract_json_blocks(markdown: &str) -> Vec<(usize, String)> {
    let mut blocks = Vec::new();
    let mut current: Option<(usize, String)> = None;
    for (idx, line) in markdown.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();
        if let Some((start_line, ref mut buf)) = current {
            if trimmed == "```" {
                let body = std::mem::take(buf);
                blocks.push((start_line, body));
                current = None;
            } else {
                buf.push_str(line);
                buf.push('\n');
            }
        } else if trimmed == "```json" {
            current = Some((line_no, String::new()));
        }
    }
    blocks
}

fn json_proto(val: &Value) -> Option<[u32; 2]> {
    let arr = val.as_array()?;
    if arr.len() != 2 {
        return None;
    }
    let major = u32::try_from(arr[0].as_u64()?).ok()?;
    let minor = u32::try_from(arr[1].as_u64()?).ok()?;
    Some([major, minor])
}

fn check_protocol_parity(root: &Path, errors: &mut Vec<String>) -> (String, [u32; 2]) {
    let server_path = "crates/g3d-termd/src/server.rs";
    let engine = match fs::read_to_string(root.join(server_path)) {
        Ok(src) => match parse_engine_const(&src) {
            Some(e) => e,
            None => {
                errors.push(format!("{server_path}: could not find `pub const ENGINE: &str = \"...\";`"));
                String::new()
            }
        },
        Err(e) => {
            errors.push(format!("{server_path}: cannot read file: {e}"));
            String::new()
        }
    };

    let wire_path = "crates/g3d-wire/src/msg.rs";
    let proto = match fs::read_to_string(root.join(wire_path)) {
        Ok(src) => match parse_proto_const(&src) {
            Some(p) => p,
            None => {
                errors.push(format!("{wire_path}: could not find `pub const PROTO: [u32; 2] = [major, minor];`"));
                [0, 0]
            }
        },
        Err(e) => {
            errors.push(format!("{wire_path}: cannot read file: {e}"));
            [0, 0]
        }
    };

    if engine.is_empty() || proto == [0, 0] {
        return (engine, proto);
    }

    let proto_doc_path = "docs/PROTOCOL.md";
    let doc = match fs::read_to_string(root.join(proto_doc_path)) {
        Ok(d) => d,
        Err(e) => {
            errors.push(format!("{proto_doc_path}: cannot read file: {e}"));
            return (engine, proto);
        }
    };

    let expected_title = format!("# The termd wire, version {}.{}", proto[0], proto[1]);
    let first_line = doc.lines().next().unwrap_or_default().trim();
    if first_line != expected_title {
        errors.push(format!("{proto_doc_path}:1: title `{first_line}` does not match PROTO `{expected_title}`"));
    }

    let mut found_welcome = false;
    let mut found_status = false;

    for (line_no, body) in extract_json_blocks(&doc) {
        let Ok(val) = serde_json::from_str::<Value>(&body) else { continue };
        let Some(obj) = val.as_object() else { continue };

        // Live WELCOME example: carries "proto", "daemon", "engine", "features".
        if obj.contains_key("proto")
            && obj.contains_key("daemon")
            && obj.contains_key("engine")
            && obj.contains_key("features")
        {
            found_welcome = true;
            let got_engine = obj.get("engine").and_then(Value::as_str);
            if got_engine != Some(engine.as_str()) {
                errors.push(format!(
                    "{proto_doc_path}:{line_no}: WELCOME example `engine` is {:?}, expected {engine:?}",
                    got_engine
                ));
            }
            let got_proto = obj.get("proto").and_then(json_proto);
            if got_proto != Some(proto) {
                errors.push(format!(
                    "{proto_doc_path}:{line_no}: WELCOME example `proto` is {:?}, expected {proto:?}",
                    got_proto
                ));
            }
        }

        // Live Status document example: carries "at" and nested "daemon" object.
        if obj.contains_key("at")
            && let Some(daemon) = obj.get("daemon").and_then(Value::as_object)
            && (daemon.contains_key("engine") || daemon.contains_key("proto"))
        {
            found_status = true;
            let got_engine = daemon.get("engine").and_then(Value::as_str);
            if got_engine != Some(engine.as_str()) {
                errors.push(format!(
                    "{proto_doc_path}:{line_no}: Status example `daemon.engine` is {:?}, expected {engine:?}",
                    got_engine
                ));
            }
            let got_proto = daemon.get("proto").and_then(json_proto);
            if got_proto != Some(proto) {
                errors.push(format!(
                    "{proto_doc_path}:{line_no}: Status example `daemon.proto` is {:?}, expected {proto:?}",
                    got_proto
                ));
            }
        }
    }

    if !found_welcome {
        errors.push(format!("{proto_doc_path}: missing live WELCOME JSON example"));
    }
    if !found_status {
        errors.push(format!("{proto_doc_path}: missing live Status JSON example"));
    }

    (engine, proto)
}

/// Extracts the canonical Unicode-3.0 licence text from `notices/uucode/LICENSE_unicode` by
/// removing its leading URL header line.
fn canonical_unicode_license(text: &str) -> Result<&str, String> {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_default().trim();
    if !first.starts_with("http://") && !first.starts_with("https://") {
        return Err("notices/uucode/LICENSE_unicode: expected leading URL header line".to_owned());
    }
    let rest = text.split_once('\n').map(|(_, r)| r.trim()).unwrap_or_default();
    if !rest.starts_with("UNICODE LICENSE V3") {
        return Err(
            "notices/uucode/LICENSE_unicode: body after header URL does not start with `UNICODE LICENSE V3`".to_owned()
        );
    }
    Ok(rest)
}

fn check_embedded_notices(root: &Path, errors: &mut Vec<String>) -> usize {
    let mut count = 0usize;
    for &(_heading, rel_paths) in EMBEDDED_NOTICES {
        for &rel in rel_paths {
            count += 1;
            let full = root.join(rel);
            match fs::read_to_string(&full) {
                Ok(text) => {
                    if text.trim().is_empty() {
                        errors.push(format!("{rel}: embedded notice file is empty"));
                    }
                }
                Err(e) => errors.push(format!("{rel}: missing or unreadable embedded notice file: {e}")),
            }
        }
    }

    let unicode_license_path = "notices/uucode/LICENSE_unicode";
    let unicode_raw = match fs::read_to_string(root.join(unicode_license_path)) {
        Ok(s) => s,
        Err(_) => return count, // Already reported above if listed in EMBEDDED_NOTICES.
    };
    let canonical = match canonical_unicode_license(&unicode_raw) {
        Ok(c) => c,
        Err(e) => {
            errors.push(e);
            return count;
        }
    };

    // 1. `crates/g3d-vt/NOTICE`: Unicode-3.0 section must have zero "sublicense" and match
    //    `canonical` byte-for-byte from `UNICODE LICENSE V3` to EOF.
    let vt_notice_path = "crates/g3d-vt/NOTICE";
    if let Ok(vt_text) = fs::read_to_string(root.join(vt_notice_path)) {
        if let Some(spdx_pos) = vt_text.find("SPDX-License-Identifier: Unicode-3.0") {
            let unicode_section = &vt_text[spdx_pos..];
            if unicode_section.to_ascii_lowercase().contains("sublicense") {
                errors.push(format!("{vt_notice_path}: Unicode-3.0 section contains forbidden term `sublicense`"));
            }
            match unicode_section.find("UNICODE LICENSE V3") {
                Some(lic_pos) => {
                    let actual = unicode_section[lic_pos..].trim();
                    if actual != canonical {
                        errors.push(format!(
                            "{vt_notice_path}: Unicode-3.0 licence text does not match verbatim `{unicode_license_path}`"
                        ));
                    }
                }
                None => errors.push(format!("{vt_notice_path}: Unicode-3.0 section is missing `UNICODE LICENSE V3`")),
            }
        } else {
            errors.push(format!("{vt_notice_path}: missing `SPDX-License-Identifier: Unicode-3.0` section"));
        }
    }

    // 2. `crates/glyph-unicode/NOTICE`: must have zero "sublicense" and match `canonical`
    //    byte-for-byte from `UNICODE LICENSE V3` to EOF.
    let glyph_notice_path = "crates/glyph-unicode/NOTICE";
    if let Ok(glyph_text) = fs::read_to_string(root.join(glyph_notice_path)) {
        if glyph_text.to_ascii_lowercase().contains("sublicense") {
            errors.push(format!("{glyph_notice_path}: Unicode-3.0 notice contains forbidden term `sublicense`"));
        }
        match glyph_text.find("UNICODE LICENSE V3") {
            Some(lic_pos) => {
                let actual = glyph_text[lic_pos..].trim();
                if actual != canonical {
                    errors.push(format!(
                        "{glyph_notice_path}: Unicode-3.0 licence text does not match verbatim `{unicode_license_path}`"
                    ));
                }
            }
            None => errors.push(format!("{glyph_notice_path}: missing `UNICODE LICENSE V3`")),
        }
    }

    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempFixture(PathBuf);

    impl TempFixture {
        fn new(tag: &str) -> Self {
            let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("xtask-doc-refs-{tag}-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, content: &str) {
            let p = self.0.join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(p, content).unwrap();
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn minimal_valid_fixture(tag: &str) -> TempFixture {
        let fx = TempFixture::new(tag);
        let real = repo_root();
        let unicode_lic = fs::read_to_string(real.join("notices/uucode/LICENSE_unicode")).unwrap();
        let unicode_body = canonical_unicode_license(&unicode_lic).unwrap();

        fx.write("README.md", "# test\nSee `docs/PROTOCOL.md` and `notices/uucode/*`.\n");
        fx.write("AGENTS.md", "# agents\nSee `crates/g3d-termd/src/server.rs:1`.\n");
        fx.write(
            "docs/PROTOCOL.md",
            concat!(
                "# The termd wire, version 1.16\n\n",
                "```json\n",
                "{\"proto\": [1, 16], \"daemon\": \"g3d-termd/0.2.0\", \"engine\": \"g3d-vt/0.1.0\", \"features\": [\"raw\"]}\n",
                "```\n\n",
                "```json\n",
                "{\"at\": 1, \"daemon\": {\"engine\": \"g3d-vt/0.1.0\", \"proto\": [1, 16]}}\n",
                "```\n"
            ),
        );
        fx.write(
            "docs/DESIGN.md",
            concat!(
                "# Design\n",
                "Real path `Cargo.toml`.\n",
                "*(Historical note: old `xtask/src/vendor.rs` is gone.)*\n\n",
                "### Not built: prebuilt libghostty\n",
                "Historical `vendor/prebuilt/lib/pkgconfig` and `crates/xtask/src/vendor.rs`.\n\n",
                "## Current\n",
                "Active `Makefile`.\n",
            ),
        );
        fx.write("Cargo.toml", "[workspace]\n");
        fx.write("Makefile", "check:\n");
        fx.write("crates/g3d-termd/src/server.rs", "pub const ENGINE: &str = \"g3d-vt/0.1.0\";\n");
        fx.write("crates/g3d-wire/src/msg.rs", "pub const PROTO: [u32; 2] = [1, 16];\n");
        fx.write("notices/ghostty/LICENSE", "MIT License\n");
        fx.write("notices/uucode/LICENSE_Bjoern_Hoehrmann", "MIT License\n");
        fx.write("notices/uucode/LICENSE_unicode", &unicode_lic);
        fx.write("crates/g3d-vt/NOTICE", &format!("SPDX-License-Identifier: Unicode-3.0\n\n{unicode_body}\n"));
        fx.write(
            "crates/glyph-unicode/NOTICE",
            &format!("THIRD-PARTY NOTICES\nSPDX-License-Identifier: Unicode-3.0\n\n{unicode_body}\n"),
        );
        fx
    }

    #[test]
    fn live_repo_passes_doc_refs_with_zero_errors() {
        let summary = check_doc_refs(&repo_root()).expect("live repo should pass doc-refs");
        assert!(summary.markdown_files >= 6, "expected README, AGENTS, and docs/*.md");
        assert!(summary.paths_checked >= 20, "expected real repo paths to be checked");
        assert!(!summary.engine.is_empty());
        assert!(summary.proto[0] >= 1);
        assert_eq!(summary.notice_files, 5);
    }

    #[test]
    fn minimal_fixture_passes_including_globs_and_bounded_historical_sections() {
        let fx = minimal_valid_fixture("valid");
        check_doc_refs(fx.path()).expect("valid fixture should pass");
    }

    #[test]
    fn dead_backticked_repo_paths_fail_loud_naming_file_and_path() {
        let fx = minimal_valid_fixture("dead-paths");
        fx.write(
            "docs/DESIGN.md",
            concat!(
                "# Design\n",
                "Broken crate ref `crates/missing/foo.rs:12-30`.\n",
                "Broken vendor ref `vendor/ghostty/LICENSE`.\n",
            ),
        );
        let err = check_doc_refs(fx.path()).unwrap_err();
        assert!(err.contains("docs/DESIGN.md:2"), "expected file+line: {err}");
        assert!(err.contains("crates/missing/foo.rs"), "expected missing crate path: {err}");
        assert!(err.contains("docs/DESIGN.md:3"), "expected file+line: {err}");
        assert!(err.contains("vendor/ghostty/LICENSE"), "expected missing vendor path: {err}");
    }

    #[test]
    fn dead_path_after_line_wrapped_inline_code_span_is_caught() {
        let fx = minimal_valid_fixture("wrapped-code-span");
        fx.write(
            "docs/DESIGN.md",
            concat!("# Design\n", "Run `cargo test\n", "--workspace` then read `crates/nope/gone.rs` carefully.\n",),
        );
        let err = check_doc_refs(fx.path()).unwrap_err();
        assert!(err.contains("docs/DESIGN.md:3"), "expected line 3: {err}");
        assert!(err.contains("crates/nope/gone.rs"), "expected dead path after wrapped span: {err}");
    }

    #[test]
    fn mismatched_engine_and_proto_in_protocol_md_fail_loud() {
        let fx = minimal_valid_fixture("bad-protocol");
        fx.write(
            "docs/PROTOCOL.md",
            concat!(
                "# The termd wire, version 1.15\n\n",
                "```json\n",
                "{\"proto\": [1, 15], \"daemon\": \"g3d-termd/0.2.0\", \"engine\": \"libghostty-vt/1.0.1\", \"features\": [\"raw\"]}\n",
                "```\n\n",
                "```json\n",
                "{\"at\": 1, \"daemon\": {\"engine\": \"libghostty-vt/1.0.1\", \"proto\": [1, 15]}}\n",
                "```\n"
            ),
        );
        let err = check_doc_refs(fx.path()).unwrap_err();
        assert!(err.contains("WELCOME example `engine`"), "{err}");
        assert!(err.contains("WELCOME example `proto`"), "{err}");
        assert!(err.contains("Status example `daemon.engine`"), "{err}");
        assert!(err.contains("Status example `daemon.proto`"), "{err}");
    }

    #[test]
    fn non_verbatim_unicode_license_or_sublicense_fails_loud() {
        let fx = minimal_valid_fixture("bad-unicode");
        let real_lic = fs::read_to_string(repo_root().join("notices/uucode/LICENSE_unicode")).unwrap();
        let mutated = canonical_unicode_license(&real_lic)
            .unwrap()
            .replace("distribute, and/or sell", "distribute, sublicense, and/or sell");
        fx.write("crates/g3d-vt/NOTICE", &format!("SPDX-License-Identifier: Unicode-3.0\n\n{mutated}\n"));
        fx.write(
            "crates/glyph-unicode/NOTICE",
            &format!("SPDX-License-Identifier: Unicode-3.0\n\n{}\n", mutated.replace("2025", "2023")),
        );
        let err = check_doc_refs(fx.path()).unwrap_err();
        assert!(err.contains("crates/g3d-vt/NOTICE"), "{err}");
        assert!(err.contains("sublicense"), "{err}");
        assert!(err.contains("crates/glyph-unicode/NOTICE"), "{err}");
        assert!(err.contains("does not match verbatim"), "{err}");
    }
}
