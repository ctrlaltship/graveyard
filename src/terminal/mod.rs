//! Terminal providers and the pane operations used by the sidebar.

mod applescript;
pub mod ghostty;
mod provider;
mod rex;
pub mod sizing;
pub use provider::{host, provider_version};

use crate::{Result, invalid};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// One pane as its terminal application reports it: its identity, and the
/// controlling terminal of what runs in it. Nothing else about a pane is used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Surface {
    pub id: Uuid,
    pub tty: String,
}

/// One cell of the grid beside the sidebar: where it starts and what it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GridCell {
    pub cwd: PathBuf,
    pub title: String,
    pub command: Vec<String>,
}

/// A request to rebuild the grid of panes to the right of the sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grid {
    /// The sidebar pane. The grid is built in its tab and nowhere else.
    pub sidebar: Uuid,
    pub rows: u8,
    pub cols: u8,
    /// At most `rows * cols` cells, in row-major order.
    pub cells: Vec<GridCell>,
    /// Panes Graveyard created earlier that this rebuild replaces. Nothing else is closed.
    pub stale: Vec<Uuid>,
}

pub trait Terminals: Send + Sync {
    /// Panes in the window containing this sidebar.
    fn inventory(&self) -> Result<Vec<Surface>>;
    /// Resolve the calling pane in this inventory. TTY-based providers use the default.
    fn sidebar(&self, surfaces: &[Surface], tty: Option<&str>) -> Option<Uuid> {
        match_surface(surfaces, tty?).ok()
    }
    fn focus(&self, id: Uuid) -> Result<()>;
    /// Closes one pane. A pane that is already gone is not an error.
    fn close(&self, id: Uuid) -> Result<()>;
    fn set_title(&self, id: Uuid, title: &str) -> Result<()>;
    /// Builds the grid and returns the new panes in row-major order.
    fn apply_grid(&self, grid: &Grid) -> Result<Vec<Uuid>>;
    /// Fit the sidebar after the grid opens, using the first new pane as its neighbor.
    fn fit_sidebar(&self, sidebar: Uuid, neighbor: Uuid, width: sizing::Width);
}

/// Parses a pane listing, one `id<TAB>tty` per line, and rejects one that
/// cannot be trusted.
pub fn parse_inventory(input: &str) -> Result<Vec<Surface>> {
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    for line in input.lines().filter(|line| !line.trim().is_empty()) {
        let (id, tty) = line
            .split_once('\t')
            .ok_or_else(|| invalid("malformed terminal listing"))?;
        let id = Uuid::parse_str(id.trim()).map_err(|_| invalid("invalid terminal ID"))?;
        if !seen.insert(id) {
            return Err(invalid("duplicate native terminal UUID in inventory"));
        }
        let tty = tty.trim();
        if tty.chars().any(char::is_control) || (!tty.is_empty() && !tty.starts_with("/dev/")) {
            return Err(invalid("invalid terminal TTY"));
        }
        rows.push(Surface {
            id,
            tty: tty.to_owned(),
        });
    }
    Ok(rows)
}

/// The pane whose controlling terminal is `tty`. Two panes claiming one tty match nothing.
pub fn match_surface(rows: &[Surface], tty: &str) -> Result<Uuid> {
    if tty.is_empty() || matches!(tty, "?" | "??") {
        return Err(invalid("this process has no controlling terminal"));
    }
    let name = Path::new(tty)
        .file_name()
        .ok_or_else(|| invalid("invalid controlling terminal"))?;
    let matches: Vec<_> = rows
        .iter()
        .filter(|row| !row.tty.is_empty() && Path::new(&row.tty).file_name() == Some(name))
        .collect();
    match matches.as_slice() {
        [row] => Ok(row.id),
        _ => Err(invalid(
            "could not match exactly one native terminal by TTY",
        )),
    }
}

pub(crate) fn validate_grid(grid: &Grid) -> Result<()> {
    if !(1..=4).contains(&grid.rows) || !(1..=4).contains(&grid.cols) {
        return Err(invalid("grid dimensions must be between 1x1 and 4x4"));
    }
    let capacity = usize::from(grid.rows) * usize::from(grid.cols);
    if grid.cells.is_empty() || grid.cells.len() > capacity {
        return Err(invalid(format!(
            "a {}x{} grid takes 1 to {capacity} panes, got {}",
            grid.rows,
            grid.cols,
            grid.cells.len()
        )));
    }
    for cell in &grid.cells {
        let cwd = cell
            .cwd
            .to_str()
            .ok_or_else(|| invalid("working directory is not valid UTF-8"))?;
        if !cell.cwd.is_absolute() || cwd.chars().any(char::is_control) {
            return Err(invalid(
                "working directory must be an absolute path without control characters",
            ));
        }
        if cell
            .command
            .first()
            .is_none_or(|program| program.is_empty())
            || cell.command.iter().map(String::len).sum::<usize>() > 32_768
            || cell
                .command
                .iter()
                .any(|arg| arg.chars().any(char::is_control))
        {
            return Err(invalid(
                "pane command is empty or contains control characters",
            ));
        }
        validate_title(&cell.title)?;
    }
    if grid.stale.contains(&grid.sidebar) {
        return Err(invalid("the sidebar cannot be one of the panes to replace"));
    }
    Ok(())
}

pub(crate) fn validate_title(title: &str) -> Result<()> {
    if title.len() > 256 || title.chars().any(char::is_control) {
        return Err(invalid(
            "a pane title is at most 256 characters without control characters",
        ));
    }
    Ok(())
}
