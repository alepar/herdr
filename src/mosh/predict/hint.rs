//! OSC 7502 editor hints (`pi-editor-hints` v1), client side: the fields prediction uses.
//!
//! A hint is `k=v:k=v:...`; unknown keys (and `pre`/`post`, the logical line's text) are
//! ignored, an unknown version or a missing geometry field rejects it.
//!
//! Owns: `EditorHint`, `parse`.
//! Does not own: carrying hints (the server's `editor_hint.rs`) or applying them
//! (`field::detect`).

/// The editor geometry a hint states, relative to its content area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EditorHint {
    /// The cursor's row and column inside the content area.
    pub row: u16,
    pub col: u16,
    /// Content rows shown between the borders.
    pub rows: u16,
    /// The editor's exact wrap width.
    pub width: u16,
}

pub(crate) fn parse(raw: &str) -> Option<EditorHint> {
    let mut version = None;
    let (mut row, mut col, mut rows, mut width) = (None, None, None, None);
    for field in raw.split(':') {
        let (key, value) = field.split_once('=')?;
        match key {
            "v" => version = value.parse::<u8>().ok(),
            "row" => row = value.parse().ok(),
            "col" => col = value.parse().ok(),
            "rows" => rows = value.parse().ok(),
            "width" => width = value.parse().ok(),
            _ => {}
        }
    }
    if version != Some(1) {
        return None;
    }
    let hint = EditorHint {
        row: row?,
        col: col?,
        rows: rows?,
        width: width?,
    };
    (hint.row < hint.rows && hint.width > 0).then_some(hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_v1_hint_parses_ignoring_text_and_unknown_fields() {
        let raw = "v=1:seq=4:keys=4:row=0:rows=1:col=4:width=79:lrow=0:ac=1:pre=aGnwn5iA:post=:pi=x:kb=2";
        assert_eq!(
            parse(raw),
            Some(EditorHint {
                row: 0,
                col: 4,
                rows: 1,
                width: 79,
            })
        );
        let truncated = "v=1:seq=9:keys=9:row=1:rows=2:col=0:width=156:lrow=0:ac=0:trunc=1";
        assert_eq!(parse(truncated).map(|hint| hint.width), Some(156));
    }

    #[test]
    fn unknown_versions_and_malformed_hints_are_rejected() {
        assert_eq!(parse("v=2:row=0:rows=1:col=0:width=10"), None);
        assert_eq!(parse("row=0:rows=1:col=0:width=10"), None);
        assert_eq!(parse("v=1:row=0:rows=1:col=0"), None);
        assert_eq!(parse("v=1:row=2:rows=1:col=0:width=10"), None);
        assert_eq!(parse("v=1:row=0:rows=1:col=x:width=10"), None);
        assert_eq!(parse("v=1:garbage"), None);
        assert_eq!(parse(""), None);
    }
}
