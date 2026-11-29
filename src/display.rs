use std::fmt::Write as _;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisplayMode {
    Multiline,
    SingleLine,
}

pub(crate) struct SanitizedDisplay {
    pub(crate) text: String,
    // Display-character boundary -> source-character boundary. Internal
    // boundaries of an escaped source character remain at that source index;
    // only the boundary after the full expansion advances to i + 1.
    pub(crate) display_to_source: Vec<usize>,
    // Source-character boundary -> display-character boundary.
    pub(crate) source_to_display: Vec<usize>,
}

fn selected_format_character(ch: char) -> bool {
    matches!(
        ch as u32,
        0x00ad
            | 0x061c
            | 0x180e
            | 0x200b
            | 0x200e..=0x200f
            | 0x202a..=0x202e
            | 0x2060..=0x206f
            | 0xfeff
    )
}

fn render_scalar(ch: char, mode: DisplayMode, out: &mut String) {
    match ch {
        '\n' if mode == DisplayMode::Multiline => out.push('\n'),
        '\n' => out.push_str("\\n"),
        '\t' => out.push_str("    "),
        _ if ch.is_control() && (ch as u32) <= 0xff => {
            let _ = write!(out, "\\x{:02X}", ch as u32);
        }
        _ if selected_format_character(ch) => {
            let _ = write!(out, "\\u{{{:04X}}}", ch as u32);
        }
        _ => out.push(ch),
    }
}

pub(crate) fn sanitize_display(text: &str, mode: DisplayMode) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        render_scalar(ch, mode, &mut out);
    }
    out
}

pub(crate) fn sanitize_display_mapped(text: &str, mode: DisplayMode) -> SanitizedDisplay {
    let source_len = text.chars().count();
    let mut out = String::with_capacity(text.len());
    let mut display_to_source = Vec::with_capacity(source_len.saturating_add(1));
    let mut source_to_display = Vec::with_capacity(source_len.saturating_add(1));
    display_to_source.push(0);
    source_to_display.push(0);
    let mut display_chars = 0usize;

    for (source_index, ch) in text.chars().enumerate() {
        let before = out.len();
        render_scalar(ch, mode, &mut out);
        let emitted = out[before..].chars().count();
        for offset in 0..emitted {
            display_chars = display_chars.saturating_add(1);
            display_to_source.push(if offset + 1 == emitted {
                source_index + 1
            } else {
                source_index
            });
        }
        source_to_display.push(display_chars);
    }

    SanitizedDisplay {
        text: out,
        display_to_source,
        source_to_display,
    }
}
