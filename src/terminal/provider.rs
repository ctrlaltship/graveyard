//! Select the pane provider once, before the interactive sidebar starts.
use super::{Terminals, ghostty::Ghostty, rex::Rex};
use crate::{Result, files, invalid, process};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Copy)]
enum Provider {
    Rex,
    Ghostty,
}

impl Provider {
    fn candidates() -> impl Iterator<Item = Self> {
        [Self::Rex, Self::Ghostty]
            .into_iter()
            .filter(|provider| match provider {
                Self::Rex => super::rex::current_block().is_some(),
                Self::Ghostty => {
                    std::env::var_os("GHOSTTY_SURFACE_ID").is_some_and(|id| !id.is_empty())
                }
            })
    }

    fn connect(self) -> Result<Box<dyn Terminals>> {
        match self {
            Self::Rex => {
                let program = self
                    .program()
                    .ok_or_else(|| invalid("cannot find the Rex CLI"))?;
                Ok(Box::new(Rex::connect(&program)?))
            }
            Self::Ghostty => {
                let app = Ghostty::new();
                let panes = app.inventory()?;
                if panes.is_empty() {
                    return Err(invalid("Ghostty does not own this terminal"));
                }
                Ok(Box::new(app))
            }
        }
    }

    fn program(self) -> Option<PathBuf> {
        match self {
            Self::Rex => std::env::var_os("REX_BIN_DIR")
                .map(|dir| PathBuf::from(dir).join("rex"))
                .filter(|path| files::is_executable(path))
                .or_else(|| files::find_program("rex")),
            Self::Ghostty => files::find_program("ghostty").or_else(|| {
                let app = PathBuf::from("/Applications/Ghostty.app/Contents/MacOS/ghostty");
                files::is_executable(&app).then_some(app)
            }),
        }
    }

    fn version(self) -> Result<String> {
        let (name, args): (_, &[&str]) = match self {
            Self::Rex => ("Rex", &["version"]),
            Self::Ghostty => ("Ghostty", &["+version"]),
        };
        let path = self
            .program()
            .ok_or_else(|| invalid(format!("{name} executable not found")))?;
        let binary = path
            .to_str()
            .ok_or_else(|| invalid("invalid terminal executable path"))?;
        let output = process::output(binary, args, Duration::from_secs(5))?;
        Ok(format!(
            "{name}: {}",
            output.lines().next().unwrap_or("").trim()
        ))
    }
}

pub fn host() -> Result<Box<dyn Terminals>> {
    let mut first_error = None;
    for candidate in Provider::candidates() {
        match candidate.connect() {
            Ok(app) => return Ok(app),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    Err(first_error
        .unwrap_or_else(|| invalid("Open a Ghostty or Rex pane and run graveyard there.")))
}

/// Check the active provider, or locate an installed provider outside either app.
pub fn provider_version() -> Result<String> {
    Provider::candidates()
        .next()
        .or_else(|| {
            [Provider::Ghostty, Provider::Rex]
                .into_iter()
                .find(|provider| provider.program().is_some())
        })
        .ok_or_else(|| invalid("install Ghostty or Rex to open the sidebar"))?
        .version()
}
