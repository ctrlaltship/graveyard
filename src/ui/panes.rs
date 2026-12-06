//! Which viewport clients belong to this sidebar, including pending grid slots.
use crate::runtime::ViewportBinding;
use crate::terminal::{Surface, match_surface};
use uuid::Uuid;

#[derive(Clone, Default)]
pub(super) struct SidebarPanes {
    pub sidebar: Option<Uuid>,
    pub surfaces: Vec<Surface>,
}

impl SidebarPanes {
    pub fn owns(&self, viewport: &ViewportBinding) -> bool {
        let Some(sidebar) = self.sidebar else {
            return false;
        };
        match viewport.sidebar_id {
            Some(owner) => owner == sidebar,
            // Earlier versions stored only the tty. Adopt the live viewport only
            // when the provider finds that tty in the sidebar's own tab.
            None => pane_of(viewport, &self.surfaces).is_some(),
        }
    }
}

pub(super) fn pane_of(viewport: &ViewportBinding, surfaces: &[Surface]) -> Option<Uuid> {
    viewport
        .pane_id
        .filter(|id| surfaces.iter().any(|pane| pane.id == *id))
        .or_else(|| match_surface(surfaces, &viewport.viewport_tty).ok())
}
