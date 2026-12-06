//! Control the Rex session that actually owns the sidebar through its local CLI.
use super::{Grid, GridCell, Surface, Terminals, sizing, validate_grid, validate_title};
use crate::{Result, invalid, native, process};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use uuid::Uuid;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const INITIAL_SIDEBAR_RATIO: f64 = 0.25;
const BLOCK_PREFIX: &str = "block:";

fn parse_block(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value.strip_prefix(BLOCK_PREFIX)?).ok()
}

pub(super) fn current_block() -> Option<Uuid> {
    parse_block(&std::env::var("REX_BLOCK").ok()?)
}

fn block(id: Uuid) -> String {
    format!("{BLOCK_PREFIX}{id}")
}

struct Client {
    program: String,
    endpoint: Option<String>,
}

impl Client {
    fn request<T: serde::de::DeserializeOwned>(&self, args: &[&str]) -> Result<T> {
        let mut command = vec!["--autostart=false"];
        if let Some(endpoint) = &self.endpoint {
            command.extend(["-S", endpoint.as_str()]);
        }
        command.extend_from_slice(args);
        let output = process::output(&self.program, &command, REQUEST_TIMEOUT)?;
        Ok(serde_json::from_str(&output)?)
    }
}

pub(super) struct Rex {
    client: Client,
    session: String,
    sidebar: Uuid,
}

impl Rex {
    pub fn connect(program: &Path) -> Result<Self> {
        let sidebar = current_block().ok_or_else(|| invalid("invalid Rex block ID"))?;
        let client = Client {
            program: program
                .to_str()
                .ok_or_else(|| invalid("invalid Rex CLI path"))?
                .to_owned(),
            endpoint: std::env::var("REX_SERVER").ok().filter(|v| !v.is_empty()),
        };
        #[derive(Deserialize)]
        struct Description {
            session_id: String,
        }
        let description: Description =
            client.request(&["block", "inspect", &block(sidebar), "--json"])?;
        let rex = Self {
            client,
            session: description.session_id,
            sidebar,
        };
        // A nested terminal can inherit another block's environment.
        let processes = rex.call(
            "com.superlogical.terminal.process",
            json!({"block_id":block(sidebar), "args":{}}),
        )?;
        let root_pid = processes
            .pointer("/child/pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok());
        if !root_pid.is_some_and(|pid| {
            native::shares_terminal_session(pid)
                && native::brief(pid)
                    .is_ok_and(|root| native::has_ancestor_key(std::process::id(), &root.key()))
        }) {
            return Err(invalid("the named Rex pane does not own this process"));
        }
        Ok(rex)
    }

    fn call(&self, method: &str, args: Value) -> Result<Value> {
        self.client.request(&[
            "api",
            "call",
            "-s",
            &self.session,
            method,
            &args.to_string(),
        ])
    }

    fn window_blocks(&self) -> Result<Vec<Surface>> {
        #[derive(Deserialize)]
        struct Session {
            windows: Vec<Window>,
        }
        #[derive(Deserialize)]
        struct Window {
            layers: Vec<Layer>,
        }
        #[derive(Deserialize)]
        struct Layer {
            blocks: Vec<Block>,
        }
        #[derive(Deserialize)]
        struct Block {
            block_id: String,
        }
        let session: Session =
            self.client
                .request(&["session", "inspect", &self.session, "--json"])?;
        for window in session.windows {
            let ids = window
                .layers
                .into_iter()
                .flat_map(|layer| layer.blocks)
                .filter_map(|b| parse_block(&b.block_id))
                .collect::<Vec<_>>();
            if ids.contains(&self.sidebar) {
                return Ok(ids
                    .into_iter()
                    .map(|id| Surface {
                        id,
                        tty: String::new(),
                    })
                    .collect());
            }
        }
        Err(invalid(
            "the Graveyard sidebar is no longer placed in this Rex session",
        ))
    }
}

impl Terminals for Rex {
    fn inventory(&self) -> Result<Vec<Surface>> {
        self.window_blocks()
    }

    fn sidebar(&self, surfaces: &[Surface], _: Option<&str>) -> Option<Uuid> {
        surfaces.iter().find(|p| p.id == self.sidebar).map(|p| p.id)
    }

    fn focus(&self, id: Uuid) -> Result<()> {
        self.call("session.focus_block", json!({"block_id":block(id)}))?;
        Ok(())
    }

    fn close(&self, id: Uuid) -> Result<()> {
        if let Err(error) = self.call("block.close", json!({"block_id":block(id)})) {
            // An attach process can exit and close its block before this request.
            if self.window_blocks()?.iter().any(|pane| pane.id == id) {
                return Err(error);
            }
        }
        Ok(())
    }

    fn set_title(&self, id: Uuid, title: &str) -> Result<()> {
        validate_title(title)?;
        self.call(
            "session.set_block_label",
            json!({"block_id":block(id), "label":title}),
        )?;
        Ok(())
    }

    fn apply_grid(&self, grid: &Grid) -> Result<Vec<Uuid>> {
        validate_grid(grid)?;
        for &id in &grid.stale {
            self.close(id)?;
        }
        self.set_title(grid.sidebar, "graveyard")?;
        let rows = grid
            .cells
            .chunks(usize::from(grid.cols))
            .map(|row| split_evenly("horizontal", row.iter().map(terminal)))
            .collect::<Result<Vec<_>>>()?;
        let layout = split_evenly("vertical", rows.into_iter())?;
        // One request commits the layout, or Rex rolls back all new blocks.
        let result = self.call(
            "session.new_split",
            json!({
                "anchor_id": block(grid.sidebar), "direction":"horizontal", "side":"after",
                "ratio":INITIAL_SIDEBAR_RATIO, "focus": false, "layout":layout
            }),
        )?;
        let ids = result["block_ids"]
            .as_array()
            .ok_or_else(|| invalid("Rex omitted the new grid's block IDs"))?;
        ids.iter()
            .map(|v| {
                v.as_str()
                    .and_then(parse_block)
                    .ok_or_else(|| invalid("invalid block ID returned by Rex"))
            })
            .collect()
    }

    fn fit_sidebar(&self, sidebar: Uuid, neighbor: Uuid, width: sizing::Width) {
        if let Some(columns) = width().filter(|&n| n > 0) {
            let ratio =
                INITIAL_SIDEBAR_RATIO * f64::from(sizing::SIDEBAR_COLUMNS) / f64::from(columns);
            let _ = self.call(
                "session.resize_pane",
                json!({
                    "before_block_id":block(sidebar), "after_block_id":block(neighbor),
                    "direction":"horizontal", "ratio":ratio.clamp(0.05, 0.85)
                }),
            );
        }
    }
}

fn terminal(cell: &GridCell) -> Value {
    json!({"block":{"flavor":"com.superlogical.terminal.shell", "label":cell.title,
        "options":{"shell":"none", "command":cell.command, "cwd":cell.cwd}}})
}

/// The first pane gets one share, and the remaining panes divide the rest.
fn split_evenly(direction: &str, nodes: impl DoubleEndedIterator<Item = Value>) -> Result<Value> {
    let mut reversed = nodes.rev();
    let mut layout = reversed
        .next()
        .ok_or_else(|| invalid("a split needs at least one pane"))?;
    for (offset, before) in reversed.enumerate() {
        let shares = offset + 2;
        layout = json!({"split":{"direction":direction, "ratio":1.0 / shares as f64, "before":before, "after":layout}});
    }
    Ok(layout)
}
