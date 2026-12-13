//! Trims giant primary-screen repaints down to a recent tail.
//!
//! Full-scrollback TUI agents (such as omp and agy) do not use the alternate
//! screen. On attach or resize they emit `CSI 3J` (wipe screen and scrollback)
//! and reprint the entire conversation from the start — hundreds of kilobytes,
//! sometimes including inline graphics — which stalls slow links and mobile
//! terminals.
//!
//! When such a repaint is a linear stream of lines (no absolute cursor jumps
//! in the kept tail), cutting everything above the last `N` lines produces the
//! same bottom of the screen and recent scrollback in a fraction of the bytes,
//! while preserving terminal modes, colours, hyperlinks and live passthrough.

#![forbid(unsafe_code)]

use super::parser::{Csi, Parser, StrKind, Token};

/// Maximum bytes of SGR state carried across a cut before giving up on old
/// style fragments and keeping only the latest ones.
const SGR_CAP: usize = 256;

/// Limits for trimming one full-scrollback repaint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Target number of trailing lines to keep.
    pub max_lines: usize,
    /// Minimum number of trailing lines to keep (at least the visible screen).
    pub min_lines: usize,
    /// Soft byte budget: while the kept tail exceeds this, drop older lines
    /// down to `min_lines`.
    pub max_bytes: usize,
}

impl Limits {
    /// Default limits sized to the client's terminal height: roughly four
    /// screens of scrollback, tightened toward one screen if lines are huge.
    pub fn for_rows(rows: u16) -> Limits {
        let rows = usize::from(rows).max(24);
        Limits {
            max_lines: (rows * 4).clamp(100, 240),
            min_lines: rows + 8,
            max_bytes: 48 * 1024,
        }
    }

    /// Viewport-only limits for `-n 0` attaches.
    pub fn viewport_only(rows: u16) -> Limits {
        let rows = usize::from(rows).max(24);
        Limits {
            max_lines: rows + 8,
            min_lines: rows + 4,
            max_bytes: 24 * 1024,
        }
    }

    /// Limits honouring an explicit `-n <lines>` request while still keeping
    /// at least the visible screen.
    pub fn for_lines(rows: u16, lines: u32) -> Limits {
        let rows = usize::from(rows).max(24);
        let min_lines = rows + 8;
        let max_lines = (lines as usize).max(min_lines);
        let max_bytes = if max_lines > 240 {
            (max_lines.saturating_mul(256)).min(512 * 1024)
        } else {
            48 * 1024
        };
        Limits {
            max_lines,
            min_lines,
            max_bytes,
        }
    }
}

/// Is this token `CSI 3 J` (erase scrollback)?
pub fn is_erase_scrollback(token: &Token<'_>) -> bool {
    matches!(
        *token,
        Token::Csi(csi) if csi.private == 0 && csi.inter == 0 && csi.fin == b'J' && csi.param(0) == Some(3)
    )
}

/// Is this token part of a clear/home/sync wipe header adjacent to `CSI 3 J`?
pub fn is_wipe_header(token: &Token<'_>) -> bool {
    match *token {
        Token::Csi(csi) => match (csi.private, csi.inter, csi.fin) {
            // 2J, 3J, 0J / J
            (0, 0, b'J') => matches!(csi.param(0), None | Some(0 | 2 | 3)),
            // H, 1H, 1;1H, f, 1;1f
            (0, 0, b'H' | b'f') => {
                matches!(csi.param(0), None | Some(0 | 1))
                    && matches!(csi.param(1), None | Some(0 | 1))
            }
            // Begin synchronized update.
            (b'?', 0, b'h') => csi.param(0) == Some(2026) && csi.params().all(|p| p == 2026),
            // Hide cursor before/around clear.
            (b'?', 0, b'l') => csi.param(0) == Some(25) && csi.params().all(|p| p == 25),
            _ => false,
        },
        _ => false,
    }
}

fn is_alt_screen(csi: &Csi<'_>) -> bool {
    csi.private == b'?'
        && csi.inter == 0
        && matches!(csi.fin, b'h' | b'l')
        && csi.params().any(|p| matches!(p, 47 | 1047 | 1049))
}

fn is_sync_begin(csi: &Csi<'_>) -> bool {
    csi.private == b'?' && csi.inter == 0 && csi.fin == b'h' && csi.params().any(|p| p == 2026)
}

fn is_sync_end(csi: &Csi<'_>) -> bool {
    csi.private == b'?' && csi.inter == 0 && csi.fin == b'l' && csi.params().any(|p| p == 2026)
}

/// Sequences that change terminal modes (other than synchronized update 2026)
/// and therefore must survive when the lines before them are dropped.
fn is_persistent_mode(token: &Token<'_>) -> bool {
    match *token {
        Token::Csi(csi) => match (csi.private, csi.inter, csi.fin) {
            (b'?', 0, b'h' | b'l') => csi.params().any(|p| p != 2026),
            (b'?', 0, b's' | b'r') => true,
            (b'>' | b'<' | b'=', 0, b'u') => true,
            (b'>', 0, b'm') => csi.param(0) == Some(4),
            (0, b' ', b'q') => true,
            (0, b'!', b'p') => true,
            _ => false,
        },
        Token::Esc {
            inter: [],
            fin: b'=' | b'>',
            ..
        } => true,
        _ => false,
    }
}

/// Kitty graphics delete command (`\x1b_Ga=d...\x1b\\`): tiny, and must be kept
/// so old images on the terminal are cleared even when the new logo is dropped.
fn is_kitty_delete(token: &Token<'_>) -> bool {
    let Token::Str {
        kind: StrKind::Apc,
        payload,
        ..
    } = *token
    else {
        return false;
    };
    payload.first() == Some(&b'G')
        && payload[1..]
            .split(|&b| b == b';')
            .next()
            .is_some_and(|keys| keys.split(|&b| b == b',').any(|k| k == b"a=d"))
}

/// Try to trim a collected full-scrollback repaint (`frame`) down to `limits`.
///
/// Returns `Some(trimmed)` when older lines (and any inline graphics above the
/// cut) were safely dropped, or `None` when the frame is already within budget,
/// has too few lines to cut, or uses non-linear cursor positioning that cannot
/// be sliced safely.
pub fn trim(frame: &[u8], limits: Limits) -> Option<Vec<u8>> {
    // First pass: find the last CSI 3J and collect line starts after its header.
    let mut parser = Parser::new();
    let mut last_3j_end: Option<usize> = None;
    let mut has_alt_screen = false;
    let mut off = 0usize;

    parser.feed(frame, |token| {
        let len = token.raw().len();
        let end = off + len;
        if let Token::Csi(csi) = token {
            if is_alt_screen(&csi) {
                has_alt_screen = true;
            }
        }
        if is_erase_scrollback(&token) {
            last_3j_end = Some(end);
        }
        off = end;
    });
    if has_alt_screen {
        return None;
    }
    let last_3j_end = last_3j_end?;

    // Find the end of the wipe header right after the last CSI 3J and collect
    // all `\n`-delimited line start offsets in the body that follows.
    let mut parser = Parser::new();
    let mut off = 0usize;
    let mut header_end = last_3j_end;
    let mut in_header_tail = true;
    let mut line_starts: Vec<usize> = Vec::new();

    parser.feed(frame, |token| {
        let raw = token.raw();
        let start = off;
        let end = start + raw.len();
        off = end;

        if end <= last_3j_end {
            return;
        }
        if in_header_tail {
            if is_wipe_header(&token) {
                header_end = end;
                return;
            }
            in_header_tail = false;
            line_starts.push(header_end);
        }
        if let Token::Text(text) = token {
            for (j, &b) in text.iter().enumerate() {
                if b == b'\n' {
                    line_starts.push(start + j + 1);
                }
            }
        }
    });

    let total_lines = line_starts.len();
    if total_lines == 0 {
        return None;
    }

    // Fast exit: already fits within both line and byte budgets, and nothing
    // precedes the wipe header.
    if total_lines <= limits.max_lines && frame.len() <= limits.max_bytes {
        return None;
    }

    // Choose cut index: keep up to max_lines, tightening toward min_lines if
    // the kept tail exceeds max_bytes.
    let min_lines = limits.min_lines.max(1);
    let max_lines = limits.max_lines.max(min_lines);
    let mut cut_idx = total_lines.saturating_sub(max_lines);
    let max_cut_idx = total_lines.saturating_sub(min_lines);
    while cut_idx < max_cut_idx && frame.len() - line_starts[cut_idx] > limits.max_bytes {
        cut_idx += 1;
    }

    if cut_idx == 0 {
        // Cannot drop any whole lines (e.g. a single huge line or fewer than
        // min_lines lines total).
        return None;
    }
    let cut_byte = line_starts[cut_idx];

    // Second pass:
    //  - Before cut_byte: capture persistent state (sync 2026, deduplicated
    //    DEC private modes, other mode tokens, kitty image deletes, active
    //    SGR, active OSC 8 hyperlink, scroll-region guard).
    //  - From cut_byte onward: verify no unsafe vertical/absolute cursor moves.
    let mut parser = Parser::new();
    let mut off = 0usize;
    let mut sync_open = false;
    let mut dec_modes: Vec<(u16, bool)> = Vec::new();
    let mut other_modes: Vec<u8> = Vec::new();
    let mut kitty_deletes: Vec<Vec<u8>> = Vec::new();
    let mut sgr: Vec<u8> = Vec::new();
    let mut osc8: Option<Vec<u8>> = None;
    let mut scroll_region_open = false;
    let mut safe = true;
    let mut rel_y: isize = 0;

    let set_dec = |modes: &mut Vec<(u16, bool)>, p: u16, on: bool| {
        if let Some(slot) = modes.iter_mut().find(|(m, _)| *m == p) {
            slot.1 = on;
        } else {
            modes.push((p, on));
        }
    };

    parser.feed(frame, |token| {
        let raw = token.raw();
        let start = off;
        let end = start + raw.len();
        off = end;

        if end <= cut_byte {
            match token {
                Token::Csi(csi) => {
                    if is_sync_begin(&csi) {
                        sync_open = true;
                    } else if is_sync_end(&csi) {
                        sync_open = false;
                    }
                    if csi.private == 0 && csi.inter == 0 && csi.fin == b'r' {
                        scroll_region_open = csi.param(0).is_some();
                    } else if is_persistent_mode(&token) {
                        if csi.private == b'?' && csi.inter == 0 && matches!(csi.fin, b'h' | b'l') {
                            let on = csi.fin == b'h';
                            for p in csi.params().filter(|&p| p != 2026) {
                                set_dec(&mut dec_modes, p, on);
                            }
                        } else if csi.private == 0 && csi.inter == b'!' && csi.fin == b'p' {
                            // DECSTR soft reset clears SGR and resets cursor/keys.
                            sgr.clear();
                            set_dec(&mut dec_modes, 1, false);
                            set_dec(&mut dec_modes, 25, true);
                            if other_modes.len() + raw.len() <= SGR_CAP {
                                other_modes.extend_from_slice(raw);
                            }
                        } else if other_modes.len() + raw.len() <= SGR_CAP {
                            other_modes.extend_from_slice(raw);
                        }
                    } else if csi.private == 0 && csi.inter == 0 && csi.fin == b'm' {
                        let first = csi.param(0).unwrap_or(0);
                        if first == 0 {
                            sgr.clear();
                            if csi.params().count() > 1 {
                                sgr.extend_from_slice(raw);
                            }
                        } else {
                            if sgr.len() + raw.len() > SGR_CAP {
                                sgr.clear();
                            }
                            sgr.extend_from_slice(raw);
                        }
                    }
                }
                Token::Esc {
                    inter: [],
                    fin: b'c',
                    ..
                } => {
                    dec_modes.clear();
                    other_modes.clear();
                    kitty_deletes.clear();
                    sgr.clear();
                    osc8 = None;
                    scroll_region_open = false;
                }
                Token::Esc { .. } if is_persistent_mode(&token) => {
                    if other_modes.len() + raw.len() <= SGR_CAP {
                        other_modes.extend_from_slice(raw);
                    }
                }
                Token::Str {
                    kind: StrKind::Osc,
                    payload,
                    ..
                } if payload.starts_with(b"8;") => {
                    // OSC 8 ; params ; uri
                    let uri = payload.splitn(3, |&b| b == b';').nth(2).unwrap_or(b"");
                    if uri.is_empty() {
                        osc8 = None;
                    } else {
                        osc8 = Some(raw.to_vec());
                    }
                }
                Token::Str { .. }
                    if is_kitty_delete(&token)
                        && kitty_deletes.len() < 16
                        && !kitty_deletes.iter().any(|d| d.as_slice() == raw) =>
                {
                    kitty_deletes.push(raw.to_vec());
                }
                _ => {}
            }
            return;
        }

        // Token overlaps or starts at/after cut_byte.
        if start < cut_byte {
            match token {
                Token::Text(text) => {
                    for &b in &text[cut_byte - start..] {
                        if b == b'\n' {
                            rel_y = rel_y.saturating_add(1);
                        }
                    }
                }
                _ => safe = false,
            }
            return;
        }

        match token {
            Token::Text(text) => {
                for &b in text {
                    if b == b'\n' {
                        rel_y = rel_y.saturating_add(1);
                    }
                }
            }
            Token::Csi(csi) => match (csi.private, csi.inter, csi.fin) {
                // Absolute positioning, scroll regions, save/restore, scroll, erase display.
                (0, 0, b'H' | b'f' | b'd' | b'r' | b's' | b'u' | b'S' | b'T') => {
                    safe = false;
                }
                (0, 0, b'J') if !matches!(csi.param(0), None | Some(0)) => {
                    safe = false;
                }
                // Relative down (CUD / CNL).
                (0, 0, b'B' | b'E') => {
                    let n = csi.param(0).unwrap_or(1).max(1) as isize;
                    rel_y = rel_y.saturating_add(n);
                }
                // Relative up (CUU / CPL / VPB): must stay within the kept tail.
                (0, 0, b'A' | b'F' | b'k') => {
                    let n = csi.param(0).unwrap_or(1).max(1) as isize;
                    rel_y = rel_y.saturating_sub(n);
                    if rel_y < 0 {
                        safe = false;
                    }
                }
                _ => {}
            },
            Token::Esc {
                inter: [],
                fin: b'M' | b'7' | b'8' | b'c',
                ..
            } => {
                safe = false;
            }
            _ => {}
        }
    });

    if !safe || scroll_region_open || !parser.is_ground() {
        return None;
    }

    let tail = &frame[cut_byte..];
    let mut out =
        Vec::with_capacity(64 + dec_modes.len() * 8 + other_modes.len() + sgr.len() + tail.len());
    if sync_open {
        out.extend_from_slice(b"\x1b[?2026h");
    }
    // Reset SGR before clearing so BCE does not paint the screen with a stale
    // background colour.
    out.extend_from_slice(b"\x1b[0m\x1b[H\x1b[2J\x1b[3J");
    for delete in &kitty_deletes {
        out.extend_from_slice(delete);
    }
    // Emit other modes (including any soft reset `\x1b[!p`) before the final
    // deduplicated DEC private modes so soft reset cannot undo later modes.
    out.extend_from_slice(&other_modes);
    for &(p, on) in &dec_modes {
        use std::io::Write;
        let _ = write!(out, "\x1b[?{}{}", p, if on { 'h' } else { 'l' });
    }
    out.extend_from_slice(&sgr);
    if let Some(link) = osc8 {
        out.extend_from_slice(&link);
    }
    out.extend_from_slice(tail);

    // Only replace if we actually saved meaningful bytes.
    if out.len() >= frame.len() {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_agy_repaint(lines: usize) -> Vec<u8> {
        let mut buf = b"\x1b[2J\x1b[3J\x1b[H\x1b[?2026h".to_vec();
        for i in 0..lines {
            buf.extend_from_slice(
                format!("\x1b[38;2;200;200;200mmessage line {i:04} with payload padding\x1b[m\r\n")
                    .as_bytes(),
            );
        }
        buf.extend_from_slice(b"prompt > \r\nstatus bar\x1b[2A\x1b[9C\x1b[?25h\x1b[?2026l");
        buf
    }

    fn make_omp_repaint(lines: usize, image_bytes: usize) -> Vec<u8> {
        let mut buf = b"\x1b[?2026h\x1b[H\x1b[2J\x1b[3J".to_vec();
        buf.extend_from_slice(b"\x1b_Ga=d,d=I,i=42,q=2\x1b\\");
        buf.extend_from_slice(b"\x1b_Ga=t,f=100,q=2,i=42;");
        buf.extend(std::iter::repeat_n(b'A', image_bytes));
        buf.extend_from_slice(b"\x1b\\\x1b[?7l");
        for _ in 0..20 {
            buf.extend_from_slice(b"\r\x1b[2K\x1b[B");
        }
        for i in 0..lines {
            buf.extend_from_slice(format!("omp line {i:04}\r\n").as_bytes());
        }
        buf.extend_from_slice(b"input box\r\nfooter\x1b[?7h\x1b[2A\x1b[2G\x1b[?2026l");
        buf
    }

    #[test]
    fn small_repaints_are_left_alone() {
        let small = make_agy_repaint(10);
        assert!(trim(&small, Limits::for_rows(24)).is_none());
    }

    #[test]
    fn agy_style_repaint_is_trimmed_to_recent_tail() {
        let big = make_agy_repaint(500);
        let trimmed = trim(&big, Limits::for_rows(24)).expect("should trim");
        let text = String::from_utf8(trimmed.clone()).unwrap();
        assert!(
            trimmed.len() < big.len() / 3,
            "{} vs {}",
            trimmed.len(),
            big.len()
        );
        assert!(text.starts_with("\x1b[?2026h\x1b[0m\x1b[H\x1b[2J\x1b[3J"));
        assert!(text.ends_with("prompt > \r\nstatus bar\x1b[2A\x1b[9C\x1b[?25h\x1b[?2026l"));
        assert!(!text.contains("message line 0000"));
        assert!(text.contains("message line 0499"));
    }

    #[test]
    fn omp_style_repaint_drops_logo_keeps_delete_and_autowrap_mode() {
        let big = make_omp_repaint(400, 65_000);
        let trimmed = trim(&big, Limits::for_rows(24)).expect("should trim");
        let text = String::from_utf8(trimmed.clone()).unwrap();
        assert!(
            trimmed.len() < 10_000,
            "trimmed still {} bytes",
            trimmed.len()
        );
        // Delete command survives; 65KB PNG upload is gone.
        assert!(text.contains("\x1b_Ga=d,d=I,i=42,q=2\x1b\\"));
        assert!(!text.contains("\x1b_Ga=t,"));
        // ?7l from the dropped head is preserved so ?7h at the end stays balanced.
        assert!(text.contains("\x1b[?7l"));
        assert!(text.ends_with("input box\r\nfooter\x1b[?7h\x1b[2A\x1b[2G\x1b[?2026l"));
        assert!(!text.contains("omp line 0000"));
        assert!(text.contains("omp line 0399"));
    }

    #[test]
    fn non_sync_repaint_is_trimmed_without_inventing_sync_mode() {
        let mut big = b"\x1b[2J\x1b[3J\x1b[H".to_vec();
        for i in 0..400 {
            big.extend_from_slice(format!("line {i:04} text\r\n").as_bytes());
        }
        big.extend_from_slice(b"bottom\x1b[2A\x1b[?25h");
        let trimmed = trim(&big, Limits::for_rows(24)).expect("should trim");
        let text = String::from_utf8(trimmed).unwrap();
        assert!(text.starts_with("\x1b[0m\x1b[H\x1b[2J\x1b[3J"));
        assert!(!text.contains("\x1b[?2026h"));
        assert!(text.contains("line 0399"));
        assert!(!text.contains("line 0000"));
    }

    #[test]
    fn cup_in_tail_refuses_to_trim() {
        let mut big = b"\x1b[?2026h\x1b[H\x1b[2J\x1b[3J".to_vec();
        for i in 0..300 {
            big.extend_from_slice(format!("line {i:04}\r\n").as_bytes());
        }
        // Absolute jump inside the kept tail makes trimming unsafe.
        big.extend_from_slice(b"\x1b[5;1Hmodal\x1b[?2026l");
        assert!(trim(&big, Limits::for_rows(24)).is_none());
    }

    #[test]
    fn cuu_past_cut_point_refuses_to_trim() {
        let mut big = b"\x1b[?2026h\x1b[H\x1b[2J\x1b[3J".to_vec();
        for i in 0..300 {
            big.extend_from_slice(format!("line {i:04}\r\n").as_bytes());
        }
        // Jumps up 200 lines — above the 100-line cut.
        big.extend_from_slice(b"\x1b[200Aback\x1b[?2026l");
        assert!(trim(&big, Limits::for_rows(24)).is_none());
    }

    #[test]
    fn active_sgr_and_osc8_carry_across_the_cut() {
        let mut big = b"\x1b[?2026h\x1b[H\x1b[2J\x1b[3J".to_vec();
        big.extend_from_slice(b"\x1b[31m\x1b]8;;https://example.com\x1b\\");
        for i in 0..300 {
            big.extend_from_slice(format!("colored link line {i:04}\r\n").as_bytes());
        }
        big.extend_from_slice(b"\x1b]8;;\x1b\\\x1b[0m\x1b[?2026l");
        let trimmed = trim(&big, Limits::for_rows(24)).expect("should trim");
        let text = String::from_utf8(trimmed).unwrap();
        assert!(text.contains("\x1b[31m\x1b]8;;https://example.com\x1b\\colored link line "));
    }

    #[test]
    fn repeated_dec_modes_in_dropped_head_are_deduplicated() {
        let mut big = b"\x1b[?2026h\x1b[H\x1b[2J\x1b[3J".to_vec();
        for i in 0..400 {
            big.extend_from_slice(
                format!("\x1b[?7l\x1b[?25lline {i:04}\x1b[?7h\x1b[?25h\r\n").as_bytes(),
            );
        }
        big.extend_from_slice(b"\x1b[?2026l");
        let trimmed = trim(&big, Limits::for_rows(24)).expect("should trim");
        let text = String::from_utf8(trimmed).unwrap();
        let before_first_line = text.split("line ").next().unwrap();
        // 300 dropped pairs collapsed into 1 final state (`?7h`, `?25h`),
        // followed by the kept line's own opening `?7l`, `?25l`.
        assert_eq!(
            before_first_line,
            "\x1b[?2026h\x1b[0m\x1b[H\x1b[2J\x1b[3J\x1b[?7h\x1b[?25h\x1b[?7l\x1b[?25l"
        );
    }

    #[test]
    fn open_scroll_region_in_head_refuses_to_trim() {
        let mut big = b"\x1b[?2026h\x1b[H\x1b[2J\x1b[3J\x1b[2;20r".to_vec();
        for i in 0..300 {
            big.extend_from_slice(format!("region line {i:04}\r\n").as_bytes());
        }
        big.extend_from_slice(b"\x1b[?2026l");
        assert!(trim(&big, Limits::for_rows(24)).is_none());
    }

    #[test]
    fn byte_budget_tightens_very_long_lines_down_to_min_lines() {
        let mut big = b"\x1b[?2026h\x1b[H\x1b[2J\x1b[3J".to_vec();
        let pad = "x".repeat(2000);
        for i in 0..200 {
            big.extend_from_slice(format!("{i:03} {pad}\r\n").as_bytes());
        }
        big.extend_from_slice(b"end\x1b[?2026l");
        let limits = Limits::for_rows(24);
        let trimmed = trim(&big, limits).expect("should trim");
        let lines = trimmed.iter().filter(|&&b| b == b'\n').count();
        // Tightened down to min_lines (~32) rather than keeping 100 * 2KB = 200KB.
        assert!(lines <= limits.min_lines + 1, "kept {lines} lines");
        assert!(lines >= limits.min_lines - 1, "kept {lines} lines");
    }

    #[test]
    fn alt_screen_frame_is_never_trimmed() {
        let mut big = b"\x1b[?1049h\x1b[H\x1b[2J\x1b[3J".to_vec();
        for i in 0..300 {
            big.extend_from_slice(format!("alt {i:04}\r\n").as_bytes());
        }
        assert!(trim(&big, Limits::for_rows(24)).is_none());
    }
}
