use super::{
    Column, Sizes,
    resize::{Boundary, Rail},
};
use ratatui::layout::Rect;

/// Row and heading rectangles are also the pointer targets.
pub(super) struct Layout {
    pub header: Rect,
    pub separator: Rect,
    pub footer: Rect,
    pub heads: [Rect; 3],
    pub rows: [Rect; 3],
    pub preview: Rect,
    pub linked_rows: Rect,
    pub tools: Rect,
    pub rails: [Option<Rail>; 6],
    pub compact: bool,
    pub can_split: bool,
}

impl Layout {
    pub(super) fn new(
        bounds: Rect,
        preview: bool,
        active: Column,
        counts: [usize; 3],
        sidebar: bool,
        tools_focused: bool,
        sizes: Sizes,
    ) -> Self {
        let (mut layout, mut body) = Self::shell(bounds);
        let Rect {
            x, y: top, width, ..
        } = body;
        if body.is_empty() {
            return layout;
        }
        let rails = &mut layout.rails;
        // Share the dashboard vertically until the tool list needs a page of its own.
        // The panel reserves its first row for its title, so it needs no extra gutter.
        let full_tools = tools_focused
            && (width < 50 || body.height < 17 || (bounds.width < 96 && body.height < 21));
        let tools_height = if full_tools {
            body.height
        } else if width >= 50 && body.height >= 17 {
            let compact = bounds.width < 96;
            let min_top = if compact { 12 } else { 9 };
            let desired = if compact {
                body.height / 3
            } else {
                (u32::from(body.height) * 2 / 5) as u16
            };
            let default_height = desired.min(20).min(body.height - min_top);
            let rail = Rail::new(
                Boundary::Tools,
                body,
                min_top,
                body.height - 5,
                body.height - default_height,
                sizes,
            );
            rails[2] = Some(rail);
            body.bottom() - rail.at()
        } else {
            0
        };
        layout.tools = Rect::new(x, body.bottom() - tools_height, width, tools_height);
        rails[3] = runtime_rail(layout.tools, sizes);
        body.height -= tools_height;
        let sections = if counts[2] > 1 { 3 } else { 2 };
        let compact = bounds.width < 96 || body.height < 9;
        // Only split the navigator when a full terminal preview still fits beside it.
        let can_split = preview && !compact && bounds.width >= 140;
        layout.compact = compact;
        layout.can_split = can_split;
        if body.is_empty() {
            return layout;
        }
        if compact {
            // Only the active list takes vertical space. All levels remain directly clickable.
            let mut left = body.x;
            for (i, col) in Column::ALL[..sections].iter().enumerate() {
                let span = col.name().len() as u16 + u16::from(width >= 33) * 2;
                let w = span.min(body.right().saturating_sub(left));
                layout.heads[i] = Rect::new(left, body.y, w, 1);
                left += w + 1;
            }
            let available = body.height.saturating_sub(1);
            let show_preview = preview && available >= 5;
            let rows = if show_preview {
                // Keep room for the terminal even with hundreds of projects.
                (available / 2).clamp(2, 8).min(
                    u16::try_from(counts[..sections].iter().copied().max().unwrap_or(2).max(2))
                        .unwrap_or(u16::MAX),
                )
            } else {
                available
            };
            let rows = if show_preview && available >= 8 {
                let rail = Rail::new(Boundary::Compact, body, 3, body.height - 4, rows + 1, sizes);
                layout.rails[0] = Some(rail);
                rail.at() - body.y - 1
            } else {
                rows
            };
            layout.rows[active as usize] = Rect::new(body.x, body.y + 1, width, rows);
            if show_preview {
                let top = body.y + 1 + rows + u16::from(available >= 8);
                layout.preview = Rect::new(x, top, width, body.bottom().saturating_sub(top));
            }
        } else if preview {
            let split = can_split && !sidebar;
            let mut nav_x = x;
            let default_projects = (width / 6).clamp(20, 32);
            let mut right = if split {
                Rail::new(
                    Boundary::Preview,
                    body,
                    17 + 4 + 18,
                    width - 35,
                    default_projects + 4 + (width / 4).clamp(28, 40) + 1,
                    sizes,
                )
            } else {
                Rail::new(
                    Boundary::Sidebar,
                    body,
                    19,
                    width - 35,
                    (width / 3).clamp(28, 43) + 1,
                    sizes,
                )
            };
            if split {
                let left = Rail::new(
                    Boundary::Projects,
                    body,
                    17,
                    right.at() - x - 22,
                    default_projects + 1,
                    sizes,
                );
                let projects = left.at() - x - 1;
                layout.heads[0] = Rect::new(x, top, projects, 1);
                layout.rows[0] = Rect::new(x, top + 1, projects, body.height - 1);
                layout.rails[0] = Some(left);
                nav_x = left.at() + 3;
                right = right.min_at(left.at() + 22);
            }
            let nav_width = right.at() - nav_x - 1;
            layout.rails[1] = Some(right);
            let preview_x = right.at() + 3;
            layout.preview = Rect::new(preview_x, top, body.right() - preview_x, body.height);
            let gap = if body.height >= 23 { 2 } else { 1 };
            let from = usize::from(split);
            let groups = (sections - from) as u16;
            let mut space = body.height - groups - (groups - 1) * gap;
            let mut heights = [0; 3];
            while space > 0 {
                let before = space;
                for i in from..sections {
                    if space > 0 && usize::from(heights[i]) < counts[i].max(1) {
                        heights[i] += 1;
                        space -= 1;
                    }
                }
                if before == space {
                    break;
                }
            }
            let nav = Rect::new(nav_x, top, nav_width, body.height);
            // Each stacked list needs its heading and one item. Existing gaps are the grips.
            if groups > 1 {
                let first_default = 1 + heights[from];
                let limit = body.height - gap - 2;
                let mut limit_first = limit;
                if groups == 3 {
                    let second = Rail::new(
                        Boundary::SidebarWorkspaceRows,
                        nav,
                        4 + gap,
                        limit,
                        first_default + gap + 1 + heights[from + 1],
                        sizes,
                    );
                    limit_first = second.at() - body.y - gap - 2;
                    layout.rails[5] = Some(second);
                }
                let boundary = if split {
                    Boundary::WorkspaceRows
                } else {
                    Boundary::ProjectRows
                };
                let first = Rail::new(boundary, nav, 2, limit_first, first_default, sizes);
                layout.rails[4] = Some(first);
                if let Some(second) = layout.rails[5] {
                    layout.rails[5] = Some(second.min_at(first.at() + gap + 2));
                }
            }
            let mut top = body.y;
            for i in from..sections {
                let end = if i + 1 == sections {
                    body.bottom()
                } else {
                    layout.rails[4 + i - from].unwrap().at()
                };
                layout.heads[i] = Rect::new(nav_x, top, nav_width, 1);
                layout.rows[i] = Rect::new(nav_x, top + 1, nav_width, end - top - 1);
                top = end + gap;
            }
        } else {
            // Each visible list keeps at least sixteen text cells plus its gutter.
            let last = if sections == 3 {
                Rail::new(
                    Boundary::ThreeListsSecond,
                    body,
                    36,
                    width - 19,
                    (u32::from(width) * 2 / 3) as u16 - 1,
                    sizes,
                )
            } else {
                Rail::new(
                    Boundary::TwoLists,
                    body,
                    17,
                    width - 19,
                    width / 2 - 1,
                    sizes,
                )
            };
            let mut edges = [x, 0, 0, body.right()];
            if sections == 3 {
                let first = Rail::new(
                    Boundary::ThreeListsFirst,
                    body,
                    17,
                    last.at() - x - 18,
                    width / 3 - 1,
                    sizes,
                );
                edges[1] = first.at() + 1;
                edges[2] = last.at() + 1;
                layout.rails[0] = Some(first);
                layout.rails[1] = Some(last.min_at(first.at() + 18));
            } else {
                edges[1] = last.at() + 1;
                edges[2] = body.right();
                layout.rails[0] = Some(last);
            }
            for i in 0..sections {
                let left = edges[i];
                let w = edges[i + 1] - left - 2;
                layout.heads[i] = Rect::new(left, top, w, 1);
                layout.rows[i] = Rect::new(left, top + 1, w, body.height.saturating_sub(1));
            }
        }
        layout
    }

    pub(super) fn linked(bounds: Rect, preview: bool, sidebar: bool, count: usize) -> Self {
        let (mut layout, body) = Self::shell(bounds);
        layout.can_split = preview && !layout.compact && bounds.width >= 140;
        layout.linked_rows = body;
        if !preview || body.height < 2 {
            return layout;
        }
        if layout.compact {
            // Keep at least one job visible while making room for the details.
            let max_rows = body.height.saturating_sub(9).max(body.height / 3).max(1);
            layout.linked_rows.height = u16::try_from(count).unwrap_or(u16::MAX).min(max_rows);
            let top = layout.linked_rows.bottom() + u16::from(body.height >= 4);
            layout.preview = Rect::new(body.x, top, body.width, body.bottom() - top);
        } else {
            let width = if layout.can_split && !sidebar {
                (u32::from(body.width) * 2 / 5).clamp(47, 72) as u16
            } else {
                (body.width / 3).clamp(28, 43)
            };
            layout.linked_rows.width = width;
            let x = body.x + width + 3;
            layout.preview = Rect::new(x, body.y, body.right() - x, body.height);
        }
        layout
    }

    fn shell(bounds: Rect) -> (Self, Rect) {
        let pad = if bounds.width >= 96 {
            3
        } else if bounds.width >= 44 {
            2
        } else {
            1
        };
        let x = bounds.x + pad;
        let width = bounds.width.saturating_sub(pad * 2);
        let y = bounds.y + u16::from(bounds.height >= 20);
        let header = Rect::new(x, y, width, 1);
        let separator = Rect::new(x, y + 1, width, 1);
        let footer = Rect::new(x, bounds.bottom().saturating_sub(1), width, 1);
        let top = separator.bottom() + u16::from(bounds.height >= 20);
        let body = Rect::new(
            x,
            top,
            width,
            footer
                .y
                .saturating_sub(top + u16::from(bounds.height >= 18)),
        );
        (
            Self {
                header,
                separator,
                footer,
                heads: [Rect::default(); 3],
                rows: [Rect::default(); 3],
                preview: Rect::default(),
                linked_rows: Rect::default(),
                tools: Rect::default(),
                rails: [None; 6],
                compact: bounds.width < 96 || body.height < 9,
                can_split: false,
            },
            body,
        )
    }
}

pub(super) fn runtime_rail(area: Rect, sizes: Sizes) -> Option<Rail> {
    (area.width >= 102 && area.height >= 6).then(|| {
        let default = area.width - (area.width / 4).clamp(28, 42) - 2;
        let region = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
        Rail::new(
            Boundary::Runtime,
            region,
            48,
            area.width - 23,
            default,
            sizes,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(bounds: Rect, preview: bool, count: usize, sidebar: bool, sizes: Sizes) -> Layout {
        Layout::new(
            bounds,
            preview,
            Column::Project,
            [50, 14, count],
            sidebar,
            false,
            sizes,
        )
    }

    #[test]
    fn every_dashboard_boundary_clamps_and_uses_its_own_responsive_preference() {
        let cases = [
            (160, 40, true, 3, false, Boundary::Projects),
            (160, 40, true, 3, false, Boundary::Preview),
            (160, 40, true, 3, true, Boundary::Sidebar),
            (80, 36, true, 3, false, Boundary::Compact),
            (120, 40, true, 3, false, Boundary::Tools),
            (160, 40, true, 3, false, Boundary::Runtime),
            (160, 40, true, 3, false, Boundary::WorkspaceRows),
            (120, 40, true, 3, true, Boundary::ProjectRows),
            (120, 40, true, 3, true, Boundary::SidebarWorkspaceRows),
            (120, 40, false, 1, false, Boundary::TwoLists),
            (120, 40, false, 3, false, Boundary::ThreeListsFirst),
            (120, 40, false, 3, false, Boundary::ThreeListsSecond),
        ];
        let preferences = Sizes::default();
        for (w, h, preview, count, sidebar, boundary) in cases {
            let bounds = Rect::new(4, 7, w, h);
            let read = |sizes| {
                let layout = layout(bounds, preview, count, sidebar, sizes);
                let rail = layout
                    .rails
                    .iter()
                    .flatten()
                    .find(|r| r.boundary == boundary)
                    .copied()
                    .unwrap();
                (layout, rail)
            };
            let (_, default) = read(preferences);
            assert!(default.movable());
            let mut moved = preferences;
            for target in [u16::MAX, 0] {
                let (_, prior) = read(moved);
                prior.move_to(&mut moved, target);
                let (layout, rail) = read(moved);
                assert_eq!(rail.rect.intersection(bounds), rail.rect);
                assert_ne!(rail.at(), default.at(), "{boundary:?}");
                for rect in layout
                    .heads
                    .into_iter()
                    .chain(layout.rows)
                    .chain([layout.tools, layout.preview])
                {
                    if !rect.is_empty() {
                        assert_eq!(rect.intersection(bounds), rect);
                    }
                }
                assert!(layout.tools.height >= 5);
                if !layout.compact && preview {
                    assert!(layout.preview.width >= 32 && layout.preview.height >= 9);
                }
                if layout.compact && preview {
                    assert!(layout.rows[0].height >= 2 && layout.preview.height >= 3);
                }
                if !layout.compact {
                    for list in layout.heads.into_iter().filter(|r| !r.is_empty()) {
                        assert!(list.width >= 16, "{boundary:?} at {target}, {list:?}");
                    }
                }
            }
            let restored: Sizes =
                serde_json::from_str(&serde_json::to_string(&moved).unwrap()).unwrap();
            assert_eq!(read(restored).1.at(), read(moved).1.at());
            moved.reset(boundary);
            assert_eq!(moved, preferences);
            assert_eq!(read(moved).1.at(), default.at());
        }
    }

    #[test]
    fn dragging_the_neighboring_column_keeps_other_divider_still() {
        let bounds = Rect::new(0, 0, 160, 42);
        for preview in [false, true] {
            let mut sizes = Sizes::default();
            let original = layout(bounds, preview, 3, false, sizes);
            let left = original.rails[0].unwrap();
            let right = original.rails[1].unwrap();
            left.move_to(&mut sizes, u16::MAX);
            let stretched = layout(bounds, preview, 3, false, sizes);
            assert_eq!(stretched.rails[1].unwrap().at(), right.at());
            let new_left = stretched.rails[0].unwrap().at();
            assert!(new_left > left.at());
            stretched.rails[1].unwrap().move_to(&mut sizes, 0);
            let stopped = layout(bounds, preview, 3, false, sizes);
            assert_eq!(stopped.rails[0].unwrap().at(), new_left);
            assert_eq!(stopped.rails[1].unwrap().at(), right.at());
        }
    }
}
