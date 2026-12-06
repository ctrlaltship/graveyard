//! Ghostty automation through its AppleScript dictionary.
//!
//! Each call is one `osascript` run with a deadline. Calls are spaced a little
//! apart, because Ghostty can drop an event that arrives while it is still
//! laying out the previous split.

use super::applescript::{
    CLOSE_SCRIPT, FOCUS_SCRIPT, GRID_SCRIPT, INVENTORY_SCRIPT, RESIZE_SCRIPT, TITLE_SCRIPT,
};
use super::{Grid, Surface, Terminals, parse_inventory, validate_grid, validate_title};
use crate::{Error, FaultKind, Result, fault, invalid, process};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// The name override shown on the sidebar pane.
pub const SIDEBAR_TITLE: &str = "graveyard";
const OSASCRIPT: &str = "/usr/bin/osascript";

pub struct Ghostty {
    last_effect: Mutex<Option<Instant>>,
}

impl Default for Ghostty {
    fn default() -> Self {
        Self::new()
    }
}

impl Ghostty {
    pub fn new() -> Self {
        Self {
            last_effect: Mutex::new(None),
        }
    }

    /// Waits until `gap` has passed since the previous effect, then records this one.
    fn pace(&self, gap: Duration) {
        let Ok(mut last) = self.last_effect.lock() else {
            return;
        };
        if let Some(previous) = *last {
            let waited = previous.elapsed();
            if waited < gap {
                std::thread::sleep(gap - waited);
            }
        }
        *last = Some(Instant::now());
    }

    fn run(&self, args: &[&str], timeout: Duration) -> Result<String> {
        if !cfg!(target_os = "macos") {
            return Err(invalid("Ghostty automation supports macOS only"));
        }
        process::output(OSASCRIPT, args, timeout)
            .map_err(|error| automation_fault(error.to_string()))
    }
}

/// Classifies osascript's error text. Other layers match the kind, not the sentence.
pub fn automation_fault(message: impl AsRef<str>) -> Error {
    let message = message.as_ref();
    if message.contains("Ghostty is not running") {
        fault(FaultKind::Offline, "Ghostty is not running")
    } else if message.contains("-1743") || message.contains("Not authorized") {
        fault(
            FaultKind::Automation,
            "macOS blocked automation of Ghostty. Allow it in System Settings, Privacy & Security, Automation.",
        )
    } else {
        fault(FaultKind::Automation, message.to_owned())
    }
}

impl Terminals for Ghostty {
    fn inventory(&self) -> Result<Vec<Surface>> {
        let tty = crate::native::own_tty()
            .ok_or_else(|| crate::invalid("the sidebar has no controlling terminal"))?;
        let text = self.run(
            &["-e", INVENTORY_SCRIPT, "--", &tty],
            Duration::from_secs(10),
        )?;
        parse_inventory(&text)
    }

    fn focus(&self, id: Uuid) -> Result<()> {
        self.pace(Duration::from_millis(80));
        self.run(
            &["-e", FOCUS_SCRIPT, "--", &id.to_string()],
            Duration::from_secs(10),
        )?;
        Ok(())
    }

    fn close(&self, id: Uuid) -> Result<()> {
        self.pace(Duration::from_millis(80));
        self.run(
            &["-e", CLOSE_SCRIPT, "--", &id.to_string()],
            Duration::from_secs(10),
        )?;
        Ok(())
    }

    fn set_title(&self, id: Uuid, title: &str) -> Result<()> {
        validate_title(title)?;
        self.pace(Duration::from_millis(80));
        self.run(
            &["-e", TITLE_SCRIPT, "--", &id.to_string(), title],
            Duration::from_secs(10),
        )?;
        Ok(())
    }

    fn apply_grid(&self, grid: &Grid) -> Result<Vec<Uuid>> {
        validate_grid(grid)?;
        let capacity = usize::from(grid.rows) * usize::from(grid.cols);
        let mut args = vec![
            "-e".to_owned(),
            GRID_SCRIPT.to_owned(),
            "--".to_owned(),
            grid.sidebar.to_string(),
            SIDEBAR_TITLE.to_owned(),
            grid.rows.to_string(),
            grid.cols.to_string(),
            grid.stale.len().to_string(),
        ];
        args.extend(grid.stale.iter().map(Uuid::to_string));
        for index in 0..capacity {
            // The script reads three items per cell; an empty command ends a row.
            match grid.cells.get(index) {
                Some(cell) => args.extend([
                    cell.cwd.to_string_lossy().into_owned(),
                    cell.title.clone(),
                    cell.command
                        .iter()
                        .map(|arg| crate::sessions::shell_quote(arg))
                        .collect::<Vec<_>>()
                        .join(" "),
                ]),
                None => args.extend([String::new(), String::new(), String::new()]),
            }
        }
        self.pace(Duration::from_millis(150));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.run(&refs, Duration::from_secs(20))?;
        Ok(out
            .lines()
            .filter_map(|line| Uuid::parse_str(line.trim()).ok())
            .collect())
    }

    fn fit_sidebar(&self, sidebar: Uuid, _neighbor: Uuid, width: super::sizing::Width) {
        super::sizing::fit_in_points(width, |points| self.resize(sidebar, points));
    }
}

impl Ghostty {
    fn resize(&self, id: Uuid, points: i32) -> Result<()> {
        if points == 0 {
            return Ok(());
        }
        let direction = if points > 0 { "right" } else { "left" };
        self.pace(Duration::from_millis(40));
        self.run(
            &[
                "-e",
                RESIZE_SCRIPT,
                "--",
                &id.to_string(),
                direction,
                &points.unsigned_abs().min(4_000).to_string(),
            ],
            Duration::from_secs(10),
        )?;
        Ok(())
    }
}
