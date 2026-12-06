//! Sizing the sidebar in terminal columns.
use std::time::Duration;

pub type Width = fn() -> Option<u16>;

/// The columns of this process's own terminal.
pub fn own_width() -> Option<u16> {
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ writes only into the stack-allocated winsize.
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
    (ok && size.ws_col > 0).then_some(size.ws_col)
}

/// The width the sidebar is drawn for.
pub const SIDEBAR_COLUMNS: u16 = 34;

/// Brings the sidebar back to its own width after the grid was rebuilt.
///
/// The terminal sizes new splits by its own rules, and the result differs from
/// one layout to the next. So the width is measured and corrected, and each
/// correction teaches how far one column is. A few rounds at most; a terminal
/// that does not move the edge is left as it is.
pub fn fit_in_points(width: Width, mut resize: impl FnMut(i32) -> crate::Result<()>) {
    // Points per column: a first guess for a 14 point monospace font.
    let mut per_column = 8.4_f64;
    for _ in 0..4 {
        let Some(now) = width() else {
            return;
        };
        let extra = i32::from(now) - i32::from(SIDEBAR_COLUMNS);
        if extra.abs() <= 1 {
            return;
        }
        let points = (f64::from(extra) * per_column).round() as i32;
        if points == 0 || resize(-points).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_millis(140));
        let Some(after) = width() else {
            return;
        };
        let moved = i32::from(now) - i32::from(after);
        if moved == 0 || moved.signum() != extra.signum() {
            return;
        }
        per_column = (f64::from(points) / f64::from(moved)).clamp(3.0, 40.0);
    }
}
