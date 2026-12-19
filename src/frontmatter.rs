pub(crate) fn simple(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Locate a plain field without serializing the document or editing its body.
/// Accept only a narrow subset of YAML to keep ambiguous edits fail-closed.
pub(crate) fn field_range(source: &str, key: &str) -> Result<std::ops::Range<usize>, String> {
    if !simple(key) {
        return Err("expected a simple field name".into());
    }
    let mut lines = source.split_inclusive('\n');
    let first = lines.next().ok_or("empty document")?;
    if !matches!(first, "---\n" | "---\r\n") {
        return Err("missing frontmatter".into());
    }
    let mut pos = first.len();
    let mut found = None;
    for raw in lines {
        let start = pos;
        pos += raw.len();
        let line = raw.trim_end_matches(['\r', '\n']);
        if line == "---" {
            return found.ok_or_else(|| format!("missing field: {key}"));
        }
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            return Err("multiline or indented frontmatter is unsupported".into());
        }
        let (name, rest) = line.split_once(':').ok_or("expected field: value")?;
        let name = name.trim_end();
        if !simple(name) || (!rest.is_empty() && !rest.starts_with([' ', '\t'])) {
            return Err("expected simple top-level keys".into());
        }
        if name != key {
            continue;
        }
        if found.is_some() {
            return Err(format!("duplicate field: {key}"));
        }
        let value = rest.trim_matches([' ', '\t']);
        if !simple(value) {
            return Err(format!("expected a plain scalar for {key}"));
        }
        let offset = start + line.len() - rest.trim_start_matches([' ', '\t']).len();
        found = Some(offset..offset + value.len());
    }
    Err("missing closing frontmatter delimiter".into())
}
#[cfg(test)]
mod tests {
    use super::field_range;

    #[test]
    fn crlf_frontmatter() {
        let src = "---\r\ntitle: Hello\r\n---\r\nbody\r\n";
        let r = field_range(src, "title").unwrap();
        assert_eq!(&src[r], "Hello");
    }

    #[test]
    fn duplicate_key_rejected() {
        let src = "---\ntitle: A\ntitle: B\n---\n";
        assert!(field_range(src, "title").is_err());
    }

    #[test]
    fn ambiguous_or_missing_fields_are_rejected() {
        for text in [
            "status: active\n---",
            "---\nstatus: active",
            "---\n---\nstatus: active",
            "---\nstatus: active\n  details\n---",
            "---\nstatus: active\n'status': new\n---",
            "---\nstatus: active # note\n---",
        ] {
            assert!(field_range(text, "status").is_err(), "{text}");
        }
    }
}
