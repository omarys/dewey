//! Centered PTY viewport proxy for TUI markdown viewers like `leaf`.
//!
//! `leaf` wraps content to its terminal width (or `--width`), but always
//! left-aligns its viewport at column 1. Running `leaf` inside a PTY sized to
//! `(outer_rows, min(outer_cols, page_width))` makes `leaf` wrap text, headings,
//! and chrome cleanly to a page-sized column; translating CSI cursor-positioning
//! sequences (`H`, `f`, `G`) rightward by `(outer_cols - inner_cols) / 2` centers
//! the entire viewport in the terminal window. SGR mouse input coordinates are
//! shifted back leftward by the same margin so scrolling and clicks still line up.

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus};

use anyhow::{anyhow, Context, Result};
use crossterm::terminal;

/// Minimum inner viewport width (matches `leaf --width` minimum).
pub const MIN_READING_WIDTH: u16 = 20;

/// Default page-sized reading column width in characters.
pub const DEFAULT_READING_WIDTH: u16 = 80;

/// Computes `(inner_cols, left_margin)` for a target `page_width` inside an
/// outer terminal of `outer_cols` columns.
pub fn viewport_layout(outer_cols: u16, page_width: u16) -> (u16, u16) {
    let target = page_width.max(MIN_READING_WIDTH);
    let inner = outer_cols.min(target).max(1);
    let margin = outer_cols.saturating_sub(inner) / 2;
    (inner, margin)
}

/// Stateful stream filter that shifts ANSI CSI cursor column coordinates
/// (`CSI row;col H`, `CSI row;col f`, `CSI col G`) right by `margin`.
///
/// Handles escape sequences split arbitrarily across `read()` boundaries.
#[derive(Debug, Default)]
pub struct AnsiOffsetFilter {
    pending: Vec<u8>,
}

impl AnsiOffsetFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Processes an incoming chunk of PTY output and appends the translated
    /// bytes to `out`.
    pub fn push(&mut self, input: &[u8], margin: u16, out: &mut Vec<u8>) {
        if margin == 0 && self.pending.is_empty() {
            out.extend_from_slice(input);
            return;
        }

        let mut i = 0;
        while i < input.len() {
            if !self.pending.is_empty() {
                let b = input[i];
                i += 1;
                self.pending.push(b);

                if self.pending.len() == 2 {
                    if b == b'[' {
                        // Confirmed CSI start; keep buffering until final byte.
                        continue;
                    }
                    // Not a CSI sequence (e.g. OSC or 2-byte ESC); flush as-is.
                    out.extend_from_slice(&self.pending);
                    self.pending.clear();
                    continue;
                }

                // Inside CSI: parameter/intermediate bytes are 0x20..=0x3F,
                // final byte is 0x40..=0x7E.
                if (0x40..=0x7E).contains(&b) {
                    let seq = std::mem::take(&mut self.pending);
                    emit_shifted_csi(&seq, margin, out);
                } else if !(0x20..=0x3F).contains(&b) || self.pending.len() > 64 {
                    // Malformed or unexpectedly long sequence: flush verbatim.
                    out.extend_from_slice(&self.pending);
                    self.pending.clear();
                }
                continue;
            }

            // Fast-path: copy everything up to the next ESC byte.
            if let Some(esc_pos) = input[i..].iter().position(|&b| b == 0x1B) {
                out.extend_from_slice(&input[i..i + esc_pos]);
                self.pending.push(0x1B);
                i += esc_pos + 1;
            } else {
                out.extend_from_slice(&input[i..]);
                break;
            }
        }
    }

    /// Flushes any incomplete buffered bytes (e.g. on EOF).
    pub fn flush(&mut self, out: &mut Vec<u8>) {
        if !self.pending.is_empty() {
            out.extend_from_slice(&self.pending);
            self.pending.clear();
        }
    }
}

fn emit_shifted_csi(seq: &[u8], margin: u16, out: &mut Vec<u8>) {
    if margin == 0 || seq.len() < 3 {
        out.extend_from_slice(seq);
        return;
    }

    let final_byte = *seq.last().unwrap();
    let params = &seq[2..seq.len() - 1];

    match final_byte {
        // CUP (H) and HVP (f): ESC [ row ; col H
        b'H' | b'f' => {
            if let Ok(param_str) = std::str::from_utf8(params) {
                // Only rewrite pure numeric/semicolon parameter lists.
                if param_str.bytes().all(|b| b.is_ascii_digit() || b == b';') {
                    let mut parts = param_str.split(';');
                    let row = parts
                        .next()
                        .and_then(|s| s.parse::<u16>().ok())
                        .unwrap_or(1)
                        .max(1);
                    let col = parts
                        .next()
                        .and_then(|s| s.parse::<u16>().ok())
                        .unwrap_or(1)
                        .max(1);
                    if parts.next().is_none() {
                        let shifted = col.saturating_add(margin);
                        let _ = write!(out, "\x1b[{row};{shifted}{}", final_byte as char);
                        return;
                    }
                }
            }
            out.extend_from_slice(seq);
        }
        // CHA (G): ESC [ col G
        b'G' => {
            if let Ok(param_str) = std::str::from_utf8(params) {
                if param_str.bytes().all(|b| b.is_ascii_digit()) {
                    let col = param_str.parse::<u16>().unwrap_or(1).max(1);
                    let shifted = col.saturating_add(margin);
                    let _ = write!(out, "\x1b[{shifted}G");
                    return;
                }
            }
            out.extend_from_slice(seq);
        }
        _ => out.extend_from_slice(seq),
    }
}

/// Stateful stream filter that translates SGR mouse input coordinates
/// (`\x1b[<btn;col;rowM` and `\x1b[<btn;col;rowm`) left by `margin`, clamped to
/// `1..=inner_cols`.
#[derive(Debug, Default)]
pub struct MouseOffsetFilter {
    pending: Vec<u8>,
}

impl MouseOffsetFilter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, input: &[u8], margin: u16, inner_cols: u16, out: &mut Vec<u8>) {
        if margin == 0 && self.pending.is_empty() {
            out.extend_from_slice(input);
            return;
        }

        let mut i = 0;
        while i < input.len() {
            if !self.pending.is_empty() {
                let b = input[i];
                i += 1;
                self.pending.push(b);

                match self.pending.len() {
                    2 if b == b'[' => continue,
                    3 if b == b'<' => continue,
                    2 | 3 => {
                        out.extend_from_slice(&self.pending);
                        self.pending.clear();
                        continue;
                    }
                    _ => {}
                }

                if b == b'M' || b == b'm' {
                    let seq = std::mem::take(&mut self.pending);
                    emit_unshifted_sgr_mouse(&seq, margin, inner_cols, out);
                } else if !(b.is_ascii_digit() || b == b';') || self.pending.len() > 32 {
                    out.extend_from_slice(&self.pending);
                    self.pending.clear();
                }
                continue;
            }

            if let Some(esc_pos) = input[i..].iter().position(|&b| b == 0x1B) {
                out.extend_from_slice(&input[i..i + esc_pos]);
                self.pending.push(0x1B);
                i += esc_pos + 1;
            } else {
                out.extend_from_slice(&input[i..]);
                break;
            }
        }
    }

    /// Flushes any pending bytes (e.g. a bare `Esc` keypress after a short poll
    /// timeout) so single Escape presses are never swallowed.
    pub fn flush(&mut self, out: &mut Vec<u8>) {
        if !self.pending.is_empty() {
            out.extend_from_slice(&self.pending);
            self.pending.clear();
        }
    }
}

fn emit_unshifted_sgr_mouse(seq: &[u8], margin: u16, inner_cols: u16, out: &mut Vec<u8>) {
    if margin == 0 || seq.len() < 6 {
        out.extend_from_slice(seq);
        return;
    }
    let final_byte = *seq.last().unwrap();
    let body = &seq[3..seq.len() - 1];
    if let Ok(text) = std::str::from_utf8(body) {
        let mut parts = text.split(';');
        if let (Some(btn), Some(col_s), Some(row_s), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        {
            if let Ok(col) = col_s.parse::<u16>() {
                let adjusted = col
                    .saturating_sub(margin)
                    .max(1)
                    .min(inner_cols.max(1));
                let _ = write!(out, "\x1b[<{btn};{adjusted};{row_s}{}", final_byte as char);
                return;
            }
        }
    }
    out.extend_from_slice(seq);
}

struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode().context("failed to enable raw mode for centered viewer")?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

fn open_pty(rows: u16, cols: u16) -> Result<(OwnedFd, OwnedFd)> {
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `openpty` initializes `master` and `slave` on success (rc == 0).
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &ws,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error()).context("openpty failed");
    }
    // SAFETY: `master` and `slave` are newly opened file descriptors owned by us.
    let master_fd = unsafe { OwnedFd::from_raw_fd(master) };
    let slave_fd = unsafe { OwnedFd::from_raw_fd(slave) };
    Ok((master_fd, slave_fd))
}

fn set_pty_size(master_fd: RawFd, rows: u16, cols: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `TIOCSWINSZ` takes a pointer to `libc::winsize`.
    unsafe {
        libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws);
    }
}

/// Returns true if both stdin and stdout are attached to a TTY.
pub fn is_interactive_tty() -> bool {
    // SAFETY: `isatty` is safe to call on standard file descriptors.
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 && libc::isatty(libc::STDOUT_FILENO) == 1 }
}

/// Runs `program` with `args` inside a centered PTY viewport of at most
/// `page_width` columns and waits for it to exit.
pub fn run_centered<S: AsRef<OsStr>>(
    program: &str,
    args: &[S],
    page_width: u16,
) -> Result<ExitStatus> {
    let (mut outer_cols, mut outer_rows) =
        terminal::size().context("failed to query terminal size")?;
    let (mut inner_cols, mut margin) = viewport_layout(outer_cols, page_width);

    let (master_fd, slave_fd) = open_pty(outer_rows, inner_cols)?;
    let slave_raw = slave_fd.as_raw_fd();
    let master_raw = master_fd.as_raw_fd();

    let mut cmd = Command::new(program);
    cmd.args(args);

    // SAFETY: `pre_exec` runs in the forked child before `exec`. Only async-signal-safe
    // libc syscalls (`setsid`, `ioctl`, `dup2`, `close`) are called.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::dup2(slave_raw, libc::STDIN_FILENO) == -1
                || libc::dup2(slave_raw, libc::STDOUT_FILENO) == -1
                || libc::dup2(slave_raw, libc::STDERR_FILENO) == -1
            {
                return Err(io::Error::last_os_error());
            }
            if slave_raw > libc::STDERR_FILENO {
                libc::close(slave_raw);
            }
            if master_raw > libc::STDERR_FILENO {
                libc::close(master_raw);
            }
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow!("Failed to launch `{}`: {}", program, e))?;

    // Parent no longer needs the slave end; closing it ensures EOF on master
    // when the child exits.
    drop(slave_fd);

    let _raw_guard = RawModeGuard::enter()?;

    let mut stdout = io::stdout();
    let mut stdin = io::stdin();
    let stdin_raw = libc::STDIN_FILENO;

    let mut out_filter = AnsiOffsetFilter::new();
    let mut in_filter = MouseOffsetFilter::new();
    let mut read_buf = [0u8; 8192];
    let mut out_buf = Vec::with_capacity(16384);
    let mut in_buf = Vec::with_capacity(1024);

    loop {
        let mut fds = [
            libc::pollfd {
                fd: master_raw,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stdin_raw,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        // 40ms poll timeout keeps resize detection responsive and lets bare
        // `Esc` keypresses flush promptly if no follow-up byte arrives.
        // SAFETY: `fds` is a valid 2-element `pollfd` array.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 40) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("poll failed in centered PTY proxy");
        }

        // Handle outer terminal resize.
        if let Ok((new_cols, new_rows)) = terminal::size() {
            if new_cols != outer_cols || new_rows != outer_rows {
                outer_cols = new_cols;
                outer_rows = new_rows;
                let (new_inner, new_margin) = viewport_layout(outer_cols, page_width);
                inner_cols = new_inner;
                margin = new_margin;
                // Clear outer margins before leaf redraws at the new size.
                let _ = stdout.write_all(b"\x1b[0m\x1b[2J");
                let _ = stdout.flush();
                set_pty_size(master_raw, outer_rows, inner_cols);
            }
        }

        // Flush a pending bare Escape key if stdin was idle for the poll window.
        if ready == 0 && !in_filter.pending.is_empty() {
            in_buf.clear();
            in_filter.flush(&mut in_buf);
            let _ = write_all_fd(master_raw, &in_buf);
        }

        // Forward PTY output -> stdout with column offset.
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            // SAFETY: `master_raw` is valid for the lifetime of `master_fd`.
            let n = unsafe {
                libc::read(
                    master_raw,
                    read_buf.as_mut_ptr().cast(),
                    read_buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
            out_buf.clear();
            out_filter.push(&read_buf[..n as usize], margin, &mut out_buf);
            if !out_buf.is_empty() {
                let _ = stdout.write_all(&out_buf);
                let _ = stdout.flush();
            }
        }

        // Forward stdin -> PTY master with SGR mouse coordinate un-offset.
        if fds[1].revents & libc::POLLIN != 0 {
            match stdin.read(&mut read_buf) {
                Ok(0) => {}
                Ok(n) => {
                    in_buf.clear();
                    in_filter.push(&read_buf[..n], margin, inner_cols, &mut in_buf);
                    if !in_buf.is_empty() {
                        let _ = write_all_fd(master_raw, &in_buf);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }

        if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
            && fds[0].revents & libc::POLLIN == 0
        {
            break;
        }
    }

    out_buf.clear();
    out_filter.flush(&mut out_buf);
    if !out_buf.is_empty() {
        let _ = stdout.write_all(&out_buf);
        let _ = stdout.flush();
    }

    let status = child
        .wait()
        .context("failed waiting for centered viewer process")?;
    Ok(status)
}

fn write_all_fd(fd: RawFd, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        // SAFETY: `fd` is a valid open file descriptor.
        let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        data = &data[n as usize..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_layout_centers_narrow_page_in_wide_terminal() {
        assert_eq!(viewport_layout(160, 80), (80, 40));
        assert_eq!(viewport_layout(141, 80), (80, 30));
        assert_eq!(viewport_layout(60, 80), (60, 0));
        assert_eq!(viewport_layout(100, 10), (20, 40));
    }

    #[test]
    fn ansi_filter_shifts_cup_hvp_and_cha_sequences() {
        let mut filter = AnsiOffsetFilter::new();
        let mut out = Vec::new();
        let input = b"\x1b[?1049h\x1b[2J\x1b[1;1HHello\x1b[5;12fWorld\x1b[3G!\x1b[H";
        filter.push(input, 20, &mut out);
        filter.flush(&mut out);

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b[?1049h\x1b[2J\x1b[1;21HHello\x1b[5;32fWorld\x1b[23G!\x1b[1;21H"
        );
    }

    #[test]
    fn ansi_filter_handles_split_escape_sequences_across_chunks() {
        let mut filter = AnsiOffsetFilter::new();
        let mut out = Vec::new();
        for byte in b"\x1b[12;4HChapter 1\x1b[38;2;255;255;255mText" {
            filter.push(&[*byte], 15, &mut out);
        }
        filter.flush(&mut out);

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b[12;19HChapter 1\x1b[38;2;255;255;255mText"
        );
    }

    #[test]
    fn mouse_filter_unshifts_sgr_mouse_columns_and_preserves_keys() {
        let mut filter = MouseOffsetFilter::new();
        let mut out = Vec::new();
        filter.push(b"j\x1b[<64;55;10M\x1b[<0;5;3m\x1b[A", 20, 80, &mut out);
        filter.flush(&mut out);

        // col 55 - 20 = 35; col 5 - 20 clamps to 1; arrow key `\x1b[A` untouched.
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "j\x1b[<64;35;10M\x1b[<0;1;3m\x1b[A"
        );
    }
}
