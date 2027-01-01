//! "i will not stop using tmux"
//! "i dont think my tmux is all that exotic either"
//!
//! A program may ask for mouse positions in pixels (DECSET 1016). A viewer's
//! own terminal is never asked: behind tmux it would not be honored, and the
//! program would read cells as pixels. Viewers always report cells; the core
//! turns them into the pixels the program asked for.

use std::borrow::Cow;

const PIXELS: &[u8] = b"1016";

/// `bytes` with 1016 taken out of every DEC private mode set or reset.
pub(crate) fn keep_cells(bytes: &[u8]) -> Cow<'_, [u8]> {
    if !bytes.windows(PIXELS.len()).any(|w| w == PIXELS) {
        return Cow::Borrowed(bytes);
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some((params, end)) = private_mode(&bytes[i..]) {
            let kept: Vec<&[u8]> = params.split(|&b| b == b';').filter(|p| *p != PIXELS).collect();
            if !kept.is_empty() {
                out.extend_from_slice(b"\x1b[?");
                out.extend_from_slice(&kept.join(&b';'));
                out.push(bytes[i + end - 1]);
            }
            i += end;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Cow::Owned(out)
}

/// `ESC [ ? <digits and ;> h|l` at the start of `bytes`: its parameters and length.
fn private_mode(bytes: &[u8]) -> Option<(&[u8], usize)> {
    let rest = bytes.strip_prefix(b"\x1b[?")?;
    let len = rest.iter().position(|b| !(b.is_ascii_digit() || *b == b';'))?;
    matches!(rest[len], b'h' | b'l').then_some((&rest[..len], 3 + len + 1))
}

/// SGR mouse reports in `bytes`, from cells to the middle of each cell in pixels.
pub(crate) fn to_pixels(bytes: &[u8], cell: (u32, u32)) -> Cow<'_, [u8]> {
    if !bytes.windows(3).any(|w| w == b"\x1b[<") {
        return Cow::Borrowed(bytes);
    }
    let mut out = Vec::with_capacity(bytes.len() + 16);
    let mut i = 0;
    while i < bytes.len() {
        if let Some((button, x, y, kind, end)) = sgr_mouse(&bytes[i..]) {
            let px = (x.max(1) - 1) * cell.0 + cell.0 / 2 + 1;
            let py = (y.max(1) - 1) * cell.1 + cell.1 / 2 + 1;
            out.extend_from_slice(format!("\x1b[<{button};{px};{py}{}", kind as char).as_bytes());
            i += end;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Cow::Owned(out)
}

/// `ESC [ < button ; x ; y M|m` at the start of `bytes`.
fn sgr_mouse(bytes: &[u8]) -> Option<(u32, u32, u32, u8, usize)> {
    let rest = bytes.strip_prefix(b"\x1b[<")?;
    let len = rest.iter().position(|b| !(b.is_ascii_digit() || *b == b';'))?;
    let kind = rest[len];
    if !matches!(kind, b'M' | b'm') {
        return None;
    }
    let mut n = std::str::from_utf8(&rest[..len]).ok()?.split(';').map(str::parse::<u32>);
    let (button, x, y) = (n.next()?.ok()?, n.next()?.ok()?, n.next()?.ok()?);
    n.next().is_none().then_some((button, x, y, kind, 3 + len + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_viewer_is_never_asked_for_pixels() {
        assert_eq!(&*keep_cells(b"\x1b[?1016h"), b"");
        assert_eq!(&*keep_cells(b"\x1b[?1016l"), b"");
        assert_eq!(&*keep_cells(b"a\x1b[?1000h\x1b[?1006h\x1b[?1016hb"), b"a\x1b[?1000h\x1b[?1006hb");
        assert_eq!(&*keep_cells(b"\x1b[?1000;1016;1006h"), b"\x1b[?1000;1006h");
    }

    #[test]
    fn other_modes_and_text_pass_unchanged() {
        assert!(matches!(keep_cells(b"\x1b[?1000h\x1b[?1006h"), Cow::Borrowed(_)));
        assert_eq!(&*keep_cells(b"port 1016 \x1b[?10160h"), b"port 1016 \x1b[?10160h");
    }

    #[test]
    fn a_click_in_cells_reaches_the_program_in_pixels() {
        // Column 5, row 3, cells 10x20: the middle of that cell.
        assert_eq!(&*to_pixels(b"\x1b[<0;5;3M", (10, 20)), b"\x1b[<0;46;51M");
        assert_eq!(&*to_pixels(b"\x1b[<0;5;3m", (10, 20)), b"\x1b[<0;46;51m");
        assert_eq!(&*to_pixels(b"\x1b[<32;1;1M", (8, 16)), b"\x1b[<32;5;9M");
    }

    #[test]
    fn keys_and_other_input_pass_unchanged() {
        assert!(matches!(to_pixels(b"hello\r", (10, 20)), Cow::Borrowed(_)));
        assert_eq!(&*to_pixels(b"x\x1b[<0;2;2My", (10, 20)), b"x\x1b[<0;16;31My");
        assert_eq!(&*to_pixels(b"\x1b[<0;2M", (10, 20)), b"\x1b[<0;2M");
    }
}
