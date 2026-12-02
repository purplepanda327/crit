use ratatui::layout::{Position, Rect};
use serde::{Deserialize, Serialize};

/// Fractions of the enclosing pane in ten-thousandths. Zero follows the responsive default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sizes {
    projects: u16,
    preview: u16,
    sidebar: u16,
    compact: u16,
    tools: u16,
    runtime: u16,
    two_lists: u16,
    three_lists_first: u16,
    three_lists_second: u16,
    project_rows: u16,
    workspace_rows: u16,
    sidebar_workspace_rows: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Boundary {
    Projects,
    Preview,
    Sidebar,
    Compact,
    Tools,
    Runtime,
    TwoLists,
    ThreeListsFirst,
    ThreeListsSecond,
    ProjectRows,
    WorkspaceRows,
    SidebarWorkspaceRows,
}

impl Boundary {
    pub(super) fn horizontal(self) -> bool {
        matches!(
            self,
            Self::Compact
                | Self::Tools
                | Self::ProjectRows
                | Self::WorkspaceRows
                | Self::SidebarWorkspaceRows
        )
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Projects | Self::ThreeListsFirst | Self::TwoLists => "Projects",
            Self::Preview | Self::Compact => "Live preview",
            Self::Sidebar => "Sidebar",
            Self::Tools => "Tools",
            Self::Runtime => "Runtime",
            Self::ThreeListsSecond => "Sessions",
            Self::ProjectRows => "Project rows",
            Self::WorkspaceRows | Self::SidebarWorkspaceRows => "Workspace rows",
        }
    }
}

impl Sizes {
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn value(&mut self, boundary: Boundary) -> &mut u16 {
        match boundary {
            Boundary::Projects => &mut self.projects,
            Boundary::Preview => &mut self.preview,
            Boundary::Sidebar => &mut self.sidebar,
            Boundary::Compact => &mut self.compact,
            Boundary::Tools => &mut self.tools,
            Boundary::Runtime => &mut self.runtime,
            Boundary::TwoLists => &mut self.two_lists,
            Boundary::ThreeListsFirst => &mut self.three_lists_first,
            Boundary::ThreeListsSecond => &mut self.three_lists_second,
            Boundary::ProjectRows => &mut self.project_rows,
            Boundary::WorkspaceRows => &mut self.workspace_rows,
            Boundary::SidebarWorkspaceRows => &mut self.sidebar_workspace_rows,
        }
    }

    pub(super) fn reset(&mut self, boundary: Boundary) {
        *self.value(boundary) = 0;
    }
}

/// The same geometry bounds pointer grabs, keyboard steps, and the saved proportion.
#[derive(Clone, Copy, Debug)]
pub(super) struct Rail {
    pub boundary: Boundary,
    pub rect: Rect,
    extent: Rect,
    min: u16,
    max: u16,
}

impl Rail {
    pub(super) fn new(
        boundary: Boundary,
        extent: Rect,
        min: u16,
        max: u16,
        default: u16,
        mut sizes: Sizes,
    ) -> Self {
        let horizontal = boundary.horizontal();
        let span = if horizontal {
            extent.height
        } else {
            extent.width
        };
        let ratio = *sizes.value(boundary);
        let at = if ratio == 0 {
            default
        } else {
            ((u32::from(ratio.min(10_000)) * u32::from(span) + 5000) / 10_000) as u16
        }
        .clamp(min, max);
        let rect = if horizontal {
            Rect::new(extent.x, extent.y + at, extent.width, 1)
        } else {
            Rect::new(extent.x + at, extent.y, 1, extent.height)
        };
        Self {
            boundary,
            rect,
            extent,
            min,
            max,
        }
    }

    /// A neighbor can further limit a drag without changing this divider's layout default.
    pub(super) fn min_at(mut self, position: u16) -> Self {
        let origin = if self.boundary.horizontal() {
            self.extent.y
        } else {
            self.extent.x
        };
        self.min = self.min.max(position - origin);
        self
    }

    pub(super) fn at(self) -> u16 {
        if self.boundary.horizontal() {
            self.rect.y
        } else {
            self.rect.x
        }
    }

    pub(super) fn coordinate(self, point: Position) -> u16 {
        if self.boundary.horizontal() {
            point.y
        } else {
            point.x
        }
    }

    pub(super) fn movable(self) -> bool {
        self.min < self.max
    }

    pub(super) fn move_to(self, sizes: &mut Sizes, absolute: u16) {
        let (origin, span) = if self.boundary.horizontal() {
            (self.extent.y, self.extent.height)
        } else {
            (self.extent.x, self.extent.width)
        };
        let step = absolute.saturating_sub(origin).clamp(self.min, self.max);
        if step != self.at() - origin {
            *sizes.value(self.boundary) =
                ((u32::from(step) * 10_000 + u32::from(span) / 2) / u32::from(span)).max(1) as u16;
        }
    }
}
