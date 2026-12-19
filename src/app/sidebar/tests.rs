use super::*;
use crate::app::tests::{inspected, interaction_app, sleeping_session};
use crate::link::PeerView;
use crate::program_status::{Detail, State, Summary};
use ratatui::{
    Terminal as Screen,
    backend::TestBackend,
    style::{Color, Modifier},
};
use unicode_width::UnicodeWidthStr;

struct Window {
    app: App,
    screen: Screen<TestBackend>,
    clock: Duration,
    jobs: mpsc::Receiver<Job>,
    _events: mpsc::Receiver<Event>,
    _folder: tempfile::TempDir,
}

const MAC: &str = "11111111111111111111111111111111";

fn report(state: State, kind: Option<&'static str>) -> Option<Summary> {
    Some(Summary {
        id: String::new(),
        state,
        detail: Detail {
            kind,
            ..Detail::default()
        },
    })
}

fn job(id: char, state: JobState, description: &str) -> link::Published {
    link::Published {
        id: id.to_string().repeat(32).parse().unwrap(),
        state,
        work: false,
        description: Some(description.into()),
    }
}

fn peer(label: &str, device: &str, reachable: bool, jobs: Vec<link::Published>) -> PeerView {
    PeerView {
        device: device.parse().unwrap(),
        label: label.into(),
        work: false,
        work_trusted: false,
        reachable,
        jobs,
    }
}

impl Window {
    /// Two worktrees of one project and a plain folder, each with a live terminal.
    fn new(width: u16, height: u16) -> Self {
        let (mut app, jobs, events) = interaction_app();
        let folder = tempfile::tempdir().unwrap();
        app.window_colors = Some(kitty::WindowColors {
            foreground: [224; 3],
            background: [32; 3],
        });
        let mut notes = Project::terminal_folder(folder.path().join("notes"));
        notes.order = 1;
        for (id, kind, state, why) in [
            (1, "claude", Some(State::Working), None),
            (2, "codex", Some(State::Blocked), Some("permission")),
            (3, "shell", None, None),
        ] {
            let mut pane = sleeping_session(&app, folder.path(), id);
            pane.kind = kind.into();
            pane.program_status = state.and_then(|state| report(state, why));
            match id {
                1 | 2 => app.project.workspaces[id as usize - 1].sessions.push(pane),
                _ => notes.workspaces[0].sessions.push(pane),
            }
        }
        app.next_session = 4;
        app.saved_projects.push(notes);
        app.sidebar.open = true;
        let screen = Screen::new(TestBackend::new(width, height)).unwrap();
        let mut window = Self {
            app,
            screen,
            clock: Duration::from_secs(60),
            jobs,
            _events: events,
            _folder: folder,
        };
        window.draw();
        window
    }

    /// One frame, this many milliseconds after the last. Returns when the next one is due.
    fn frame(&mut self, later: u64) -> Option<Duration> {
        self.clock += Duration::from_millis(later);
        ui::resize_sessions(&mut self.app, self.screen.size().unwrap()).unwrap();
        let mut tick = None;
        self.screen
            .draw(|frame| tick = ui::draw_window_at(frame, &mut self.app, false, self.clock))
            .unwrap();
        tick
    }

    /// What changed, once everything has settled.
    fn draw(&mut self) {
        self.frame(0);
        self.frame(1000);
        assert!(!self.app.navigation_animating());
    }

    fn pair(&mut self, peers: Vec<PeerView>) {
        self.app.set_link_peers(peers);
        self.draw();
    }

    fn row(&self, y: u16) -> String {
        let buffer = self.screen.backend().buffer();
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    /// The sidebar's own rows, without the edge, trailing blanks or animated marks.
    fn list(&self) -> Vec<String> {
        let columns = usize::from(self.app.sidebar.area.width);
        (2..self.screen.size().unwrap().height)
            .map(|y| {
                let row: Vec<_> = self.row(y).chars().take(columns - 1).collect();
                let row: String = row
                    .into_iter()
                    .map(|c| match c {
                        '\u{2800}'..='\u{28ff}' => '~',
                        '◇' => '◆',
                        '•' => '·',
                        c => c,
                    })
                    .collect();
                row.trim_end().to_owned()
            })
            .collect()
    }

    fn mouse(&mut self, kind: MouseEventKind, at: (u16, u16)) {
        self.point(kind, at);
        self.draw();
    }

    /// A mouse event without a frame after it.
    fn point(&mut self, kind: MouseEventKind, (column, row): (u16, u16)) {
        self.app
            .handle(Event::Input(crossterm::event::Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })))
            .unwrap();
    }

    fn resize(&mut self, width: u16, height: u16) {
        self.app
            .handle(Event::Input(crossterm::event::Event::Resize(width, height)))
            .unwrap();
        self.screen.backend_mut().resize(width, height);
        self.screen.autoresize().unwrap();
    }

    fn press(&mut self, at: (u16, u16)) {
        self.mouse(MouseEventKind::Down(MouseButton::Left), at);
        self.mouse(MouseEventKind::Up(MouseButton::Left), at);
    }

    /// Clicks the first cell of `text`.
    fn click(&mut self, text: &str) {
        let height = self.screen.size().unwrap().height;
        let at = (0..height)
            .find_map(|y| {
                let row = self.row(y);
                let start = row.find(text)?;
                Some((row[..start].width() as u16, y))
            })
            .unwrap_or_else(|| panic!("{text:?} is not on screen:\n{}", self.list().join("\n")));
        self.press(at);
    }

    fn focused(&self) -> Option<u64> {
        self.app.focused_session().map(|pane| pane.id)
    }
}

#[test]
fn every_chat_is_listed_by_device_and_project_in_place_of_the_tabs() {
    let mut window = Window::new(120, 30);
    let columns = window.app.sidebar.area.width;
    assert_eq!(columns, 28);
    assert_eq!(
        &window.list()[..8],
        [
            " fixture                 +",
            "▎~ main  claude        ···",
            " ◆ other    needs approval",
            "",
            " notes                   +",
            "   shell",
            "",
            "",
        ]
    );
    let top = window.row(0);
    assert!(
        top.starts_with(" « Sessions     by project │ fixture / main "),
        "{top}"
    );
    assert!(top.ends_with(" ◆ 1 needs you  ⋯  + "), "{top}");
    assert!(window.app.tab_hits.is_empty());
    let rule = window.row(1);
    assert_eq!(rule.chars().nth(27), Some('┼'));
    assert_eq!(rule.matches('─').count(), 119);

    // A paired device adds headings on rules that meet the edge.
    window.pair(vec![
        peer(
            "macbook",
            MAC,
            true,
            vec![
                job('a', JobState::Waiting, "codex · harbor / release-notes"),
                job('b', JobState::Running, "My named chat"),
                job('c', JobState::Stopped, "claude · harbor / gone"),
                job('d', JobState::Idle, "omp · scratch / terminal"),
            ],
        ),
        peer(
            "workbox",
            &"2".repeat(32),
            false,
            vec![job('e', JobState::Running, "x")],
        ),
        peer("studio", &"3".repeat(32), true, Vec::new()),
    ]);
    let list = window.list();
    let start = list
        .iter()
        .position(|row| row.starts_with(" macbook"))
        .unwrap();
    assert_eq!(list[start], format!(" macbook {}", "─".repeat(18)));
    assert_eq!(
        &list[start + 1..start + 10],
        [
            " ~ My named chat       ···",
            "",
            " harbor",
            " ◆ release-notes   waiting",
            "",
            " scratch",
            "   omp",
            "",
            " workbox ───────── offline",
        ]
        .map(String::from)
    );
    assert!(
        list[start + 11].starts_with(" studio ──── no live chats"),
        "{list:#?}"
    );
    assert!(window.row(0).contains("◆ 2 need you"));
}

#[test]
fn a_click_opens_the_chat_and_its_answer_count_visits_each_waiting_chat() {
    let mut window = Window::new(120, 30);
    window.click("other");
    assert_eq!(window.focused(), Some(2));
    assert!(window.list()[2].starts_with("▎◆ other"));
    assert!(window.row(0).contains("│ fixture / other "));
    // A plain folder in another project.
    window.click("shell");
    assert_eq!(window.focused(), Some(3));
    assert!(window.row(0).contains("│ notes / shell "));
    // This pairing shares only the status of work chats.
    let mut remote = job('a', JobState::Waiting, "codex · harbor / release-notes");
    remote.work = true;
    window.pair(vec![peer("macbook", MAC, true, vec![remote])]);
    window.click("2 need you");
    assert_eq!(window.focused(), Some(2));
    assert!(window.app.alert.is_none());
    window.click("2 need you");
    assert_eq!(window.app.alert.take().unwrap().title, "Status only");
    assert_eq!(window.focused(), Some(2));
}

#[test]
fn activity_order_groups_by_what_needs_you() {
    let mut window = Window::new(120, 30);
    window.app.saved_projects[0].workspaces[0].sessions[0].program_status =
        report(State::Done, None);
    window.app.saved_projects[0].workspaces[0].sessions[0].program_unread = true;
    window.click("by project");
    assert_eq!(
        &window.list()[..9],
        [
            " needs you",
            " ◆ other    needs approval",
            "",
            " finished",
            " ✓ shell  notes",
            "",
            " working",
            "▎~ main  fixture       ···",
            "",
        ]
    );
    let saved = window.app.snapshot().sidebar;
    assert!(saved.open && saved.by_activity);
    window.click("by activity");
    assert!(window.list()[0].starts_with(" fixture"));
}

#[test]
fn plus_starts_work_in_that_project() {
    let mut window = Window::new(120, 30);
    window.click("notes ");
    assert_eq!(window.focused(), Some(1), "a heading is not a button");
    let plus = window.app.sidebar.hits.iter().filter_map(|(area, target)| {
        matches!(target, Target::New(_)).then_some((area.x + 1, area.y))
    });
    let plus: Vec<_> = plus.collect();
    let [git, folder] = plus[..] else {
        panic!("expected one + for each project")
    };
    // In a Git project too it starts a session where the project is open. A worktree is made
    // only on request, by an agent or by Ask Crit.
    window.press(git);
    assert!(matches!(
        window.app.modal,
        Some(Modal::ChooseAgent {
            target: AgentTarget::Session { .. },
            ..
        })
    ));
    // A dialog owns the pointer.
    window.press(folder);
    assert_eq!(window.focused(), Some(1));
    window.app.modal = None;
    window.press(folder);
    assert_eq!(window.focused(), Some(3));
    assert!(matches!(window.app.modal, Some(Modal::ChooseAgent { .. })));
}

#[test]
fn terminals_give_up_exactly_the_sidebars_columns() {
    let mut window = Window::new(120, 30);
    let size = |window: &Window| {
        let pane = window.app.focused_session().unwrap();
        pane.parser.lock().screen().size()
    };
    let body = window.app.panes[0].body;
    // One blank column keeps an agent's text off the edge.
    assert_eq!((body.x, body.width), (29, 91));
    assert_eq!(size(&window), (28, 91));
    window.click("«");
    assert_eq!(window.app.panes[0].body, Rect::new(0, 2, 120, 28));
    assert_eq!(size(&window), (28, 120));
    assert!(!window.app.tab_hits.is_empty() && window.app.sidebar.hits.len() == 1);
    assert!(window.row(0).starts_with(" » ") && window.row(0).ends_with(" ⋯  + "));
    let key = KeyEvent::new(
        KeyCode::Char('B'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    assert_eq!(keys::action(key), Some(Action::ToggleSidebar));
    window.app.action(Action::ToggleSidebar).unwrap();
    window.draw();
    assert_eq!(window.app.panes[0].body, body);
    // Too narrow for both: the tabs return, and the choice is remembered.
    window.screen = Screen::new(TestBackend::new(79, 30)).unwrap();
    window.draw();
    assert_eq!(window.app.panes[0].body.x, 0);
    assert!(!window.row(0).contains(['«', '»']) && window.app.sidebar.open);
    assert!(!window.app.tab_hits.is_empty());
}

#[test]
fn one_button_shows_and_hides_the_sidebar_from_the_same_place() {
    let mut window = Window::new(120, 30);
    window.pair(vec![peer("macbook", MAC, true, Vec::new())]);
    let filter = window.app.chat_strip.filter_hit;
    assert!(window.row(0).starts_with(" « All ▾ "));
    window.mouse(MouseEventKind::Down(MouseButton::Left), (1, 0));
    assert!(window.row(0).starts_with(" » All ▾ "), "{}", window.row(0));
    assert_eq!(
        window.app.chat_strip.filter_hit.map(|hit| hit.x),
        filter.map(|hit| hit.x)
    );
    assert!(window.app.tab_hits.iter().all(|hit| hit.area.x >= 3));
    window.mouse(MouseEventKind::Down(MouseButton::Left), (1, 0));
    assert!(window.row(0).starts_with(" « All ▾ "));
    // Without a pairing the tabs follow the button.
    window.pair(Vec::new());
    window.click("«");
    assert_eq!(window.app.tab_hits[0].area.x, 3);
    // No button where the sidebar cannot show.
    for (columns, native_window) in [(79, false), (120, true)] {
        window.app.sidebar.native_window = native_window;
        window.screen = Screen::new(TestBackend::new(columns, 30)).unwrap();
        window.draw();
        assert!(!window.row(0).contains('»'), "{}", window.row(0));
        assert_eq!(window.app.tab_hits[0].area.x, 0);
        assert!(window.app.sidebar.hits.is_empty());
    }
}

#[test]
fn dragging_the_edge_resizes_and_is_saved() {
    let mut window = Window::new(120, 30);
    let down = MouseEventKind::Down(MouseButton::Left);
    let drag = MouseEventKind::Drag(MouseButton::Left);
    window.app.state_dirty = false;
    window.mouse(down, (27, 20));
    window.mouse(drag, (39, 20));
    assert_eq!(window.app.sidebar.area.width, 40);
    assert_eq!(window.app.panes[0].body.x, 41);
    for (to, columns) in [(2, 25), (119, 60)] {
        window.mouse(drag, (to, 20));
        assert_eq!(window.app.sidebar.area.width, columns);
    }
    window.mouse(MouseEventKind::Up(MouseButton::Left), (35, 20));
    assert!(window.app.state_dirty && !window.app.sidebar.dragging);
    let saved = window.app.snapshot().sidebar;
    assert_eq!(saved.columns, Some(36));
    let restored = Sidebar::restore(Some(&saved), false);
    assert_eq!(restored.columns(120), 36);
    assert_eq!(Sidebar::restore(Some(&saved), true).columns(120), 0);
    // Losing focus in the middle of a drag ends it.
    window.mouse(down, (35, 20));
    window
        .app
        .handle(Event::Input(crossterm::event::Event::FocusLost))
        .unwrap();
    window.mouse(drag, (50, 20));
    assert_eq!(window.app.sidebar.area.width, 36);
}

#[test]
fn a_long_list_scrolls_and_follows_the_focus() {
    let mut window = Window::new(120, 24);
    for id in 10..60 {
        let mut tree = window.app.project.workspaces[1].tree.clone();
        tree.id = format!("tree-{id}");
        tree.branch = format!("branch-{id}");
        let mut work = Workspace::new(tree);
        work.sessions
            .push(sleeping_session(&window.app, Path::new("/"), id));
        window.app.project.workspaces.push(work);
    }
    window.app.tab_views.clear();
    window.draw();
    assert!(window.list()[0].starts_with(" fixture") && !window.list().join("").contains("notes"));
    let wheel = |window: &mut Window, kind, times| {
        for _ in 0..times {
            window.mouse(kind, (5, 10));
        }
    };
    wheel(&mut window, MouseEventKind::ScrollDown, 100);
    assert_eq!(window.list().last().unwrap().trim_start(), "shell");
    assert_eq!(
        window.focused(),
        Some(1),
        "the wheel does not move the focus"
    );
    assert!((0..24).any(|y| window.row(y).chars().nth(27) == Some('┃')));
    wheel(&mut window, MouseEventKind::ScrollUp, 2);
    assert!(window.list().last().unwrap().starts_with("   branch-"));
    // A chat focused by key scrolls into view.
    let (_, workspace, session) = window.app.find_session(40).unwrap();
    window
        .app
        .focus_tab(None, workspace, Some(session))
        .unwrap();
    window.draw();
    assert!(
        window
            .list()
            .iter()
            .any(|row| row.starts_with("▎  branch-40"))
    );
    window.app.action(Action::PreviousWorktree).unwrap();
    window.draw();
    assert!(
        window
            .list()
            .iter()
            .any(|row| row.starts_with("▎  branch-39"))
    );
}

#[test]
fn the_focused_chat_keeps_its_side_of_a_split_and_its_zoom() {
    let mut window = Window::new(140, 30);
    let peer = sleeping_session(&window.app, Path::new("/"), 9);
    window.app.project.workspaces[0].sessions.push(peer);
    let project = &mut window.app.project;
    project.layout = LayoutMode::Vertical;
    project.secondary = Some(0);
    project.secondary_session = Some(1);
    project.focus_secondary = true;
    window.app.tab_views.clear();
    window.draw();
    assert_eq!(window.app.panes.len(), 2);
    assert_eq!(window.focused(), Some(9));
    assert!(window.app.panes.iter().all(|pane| pane.area.x >= 28));
    window.app.action(Action::Zoom).unwrap();
    window.draw();
    window.click("main");
    assert_eq!(window.focused(), Some(9));
    assert!(window.app.zoomed);
    window.app.action(Action::ToggleSidebar).unwrap();
    assert!(window.app.zoomed && window.focused() == Some(9));
}

#[test]
fn any_window_size_and_name_draws_within_the_sidebar() {
    let mut window = Window::new(120, 30);
    let long = "feature/京都-checkout-flow-with-a-name-that-never-ends";
    window.app.project.workspaces[0].tree.branch = long.into();
    window.app.project.workspaces[1].tree.branch = "界".into();
    window.app.project.name = "プロジェクト-with-a-long-name-of-its-own".into();
    window.app.tab_views.clear();
    window.pair(vec![peer(
        "a-device-with-a-long-name-京都",
        MAC,
        true,
        vec![
            job('a', JobState::Waiting, &format!("codex · harbor / {long}")),
            job('b', JobState::Idle, long),
        ],
    )]);
    for order in [Order::Project, Order::Activity] {
        window.app.sidebar.order = order;
        for width in [30, 79, 80, 81, 100, 160, 240] {
            for height in [10, 11, 23, 24, 60] {
                for wanted in [None, Some(1), Some(24), Some(60), Some(u16::MAX)] {
                    window.app.sidebar.width = wanted;
                    window.screen = Screen::new(TestBackend::new(width, height)).unwrap();
                    window.draw();
                    let area = window.app.sidebar.area;
                    assert_eq!(area.is_empty(), width < MIN_WINDOW);
                    if area.is_empty() {
                        continue;
                    }
                    let buffer = window.screen.backend().buffer();
                    for y in 0..height {
                        let edge = buffer[(area.right() - 1, y)].symbol();
                        assert!(
                            ["│", "┼", "┤", "┃"].contains(&edge),
                            "{width}x{height}: {edge:?}"
                        );
                    }
                    assert!(
                        window
                            .app
                            .panes
                            .iter()
                            .all(|pane| pane.area.x == area.right())
                    );
                }
            }
        }
    }
}

#[test]
fn the_device_filter_keeps_its_place_and_hides_the_other_devices() {
    let mut window = Window::new(120, 30);
    assert!(window.row(0).starts_with(" « Sessions "));
    window.pair(vec![
        peer(
            "macbook",
            MAC,
            true,
            vec![job('a', JobState::Running, "codex · harbor / docs")],
        ),
        peer("studio", &"3".repeat(32), true, Vec::new()),
    ]);
    assert!(window.row(0).starts_with(" « All ▾ "), "{}", window.row(0));
    let choose = |window: &mut Window, filter: &str, steps: usize| {
        window.click(filter);
        assert!(matches!(window.app.modal, Some(Modal::ChatMenu(_))));
        for code in std::iter::repeat_n(KeyCode::Down, steps).chain([KeyCode::Enter]) {
            let key = KeyEvent::new(code, KeyModifiers::NONE);
            window
                .app
                .handle(Event::Input(crossterm::event::Event::Key(key)))
                .unwrap();
        }
        window.draw();
    };
    choose(&mut window, "All ▾", 2);
    assert!(window.row(0).starts_with(" « macbook ▾ "));
    let list = window.list();
    assert!(list[0].starts_with(" macbook ──"), "{list:#?}");
    assert_eq!(list[1..4], [" harbor", " ~ docs  codex         ···", ""]);
    assert!(list[4..].iter().all(String::is_empty));
    // The title and the count still speak for every device.
    assert!(window.row(0).contains("│ fixture / main "));
    window.click("◆ 1 needs you");
    assert_eq!(window.focused(), Some(2));
    // Back to this device only.
    let here = link::local_host_name();
    window.app.open_chat_filter();
    for code in [KeyCode::Up, KeyCode::Enter] {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        window
            .app
            .handle(Event::Input(crossterm::event::Event::Key(key)))
            .unwrap();
    }
    window.draw();
    let list = window.list().join("\n");
    assert!(
        list.contains(" notes") && !list.contains("macbook"),
        "{list}"
    );
    assert!(list.trim_start().starts_with(&here[..here.len().min(8)]));
}

#[test]
fn work_chats_of_a_paired_device_are_labelled() {
    let mut window = Window::new(120, 30);
    let mut secret = job('a', JobState::Running, "");
    secret.work = true;
    secret.description = None;
    let mut named = job('b', JobState::Idle, "claude · harbor / docs");
    named.work = true;
    window.pair(vec![peer("macbook", MAC, true, vec![secret, named])]);
    let list = window.list();
    let start = list
        .iter()
        .position(|row| row.starts_with(" macbook"))
        .unwrap();
    assert_eq!(
        list[start + 1..start + 6],
        [
            " [Work]",
            " ~ Chat                ···",
            "",
            " harbor [Work]",
            "   docs  claude",
        ]
    );
}

/// How far `color` lies from `from` towards `to`, if it is a blend of the two.
fn blend(color: Color, from: [u8; 3], to: [u8; 3]) -> Option<f32> {
    let Color::Rgb(r, g, b) = color else {
        return None;
    };
    let parts = [r, g, b];
    let wide = (0..3).max_by_key(|&i| from[i].abs_diff(to[i]))?;
    let [f, t, c] = [from[wide], to[wide], parts[wide]].map(f32::from);
    let share = (c - f) / (t - f);
    let near = (0..3).all(|i| {
        let want = f32::from(from[i]) + share * (f32::from(to[i]) - f32::from(from[i]));
        (f32::from(parts[i]) - want).abs() <= 1.5
    });
    ((0.0..=1.0).contains(&share) && near).then_some(share)
}

#[test]
fn colours_follow_the_terminal_and_only_a_status_has_its_own() {
    let mut window = Window::new(120, 30);
    let remote = job('a', JobState::Idle, "codex · harbor / docs");
    window.pair(vec![
        peer("macbook", MAC, true, vec![remote]),
        peer("workbox", &"2".repeat(32), false, Vec::new()),
    ]);
    // Text and background of a few themes: neutral, warm, blue, low contrast, and light ones.
    let themes = [
        ([224, 224, 224], [32, 32, 32]),
        ([233, 224, 228], [40, 30, 39]),
        ([205, 214, 244], [30, 30, 46]),
        ([131, 148, 150], [0, 43, 54]),
        ([255, 255, 255], [0, 0, 0]),
        ([56, 58, 66], [250, 250, 250]),
        ([101, 123, 131], [253, 246, 227]),
    ];
    for (foreground, background) in themes {
        window.app.window_colors = Some(kitty::WindowColors {
            foreground,
            background,
        });
        window.draw();
        let buffer = window.screen.backend().buffer();
        let width = window.app.sidebar.area.width;
        let mut status = std::collections::BTreeSet::new();
        for y in 0..30 {
            for x in 0..width {
                let cell = &buffer[(x, y)];
                let tint = blend(cell.bg, background, foreground);
                assert!(
                    cell.bg == Color::Reset || tint.is_some_and(|share| share < 0.2),
                    "{:?} behind {x},{y}",
                    cell.bg
                );
                if cell.symbol() != " "
                    && cell.fg != Color::Reset
                    && !["•", "·"].contains(&cell.symbol())
                    && blend(cell.fg, background, foreground).is_none()
                {
                    status.insert(format!("{:?}", cell.fg));
                }
            }
        }
        // Working (as the device filter is), and waiting.
        assert_eq!(
            status.len(),
            2,
            "{foreground:?} on {background:?}: {status:?}"
        );
        // Headings stay below the rows in weight, and above the lines.
        let shade = |(x, y): (u16, u16)| blend(buffer[(x, y)].fg, background, foreground).unwrap();
        let heading = shade((1, 3));
        assert!((0.65..0.8).contains(&heading), "{heading}");
        assert!(shade((width - 1, 20)) < 0.3);
    }
    // Where the colours are unknown, the terminal's own text is dimmed instead.
    window.app.window_colors = None;
    window.draw();
    let buffer = window.screen.backend().buffer();
    let heading = &buffer[(1, 3)];
    assert_eq!(heading.fg, Color::Reset);
    assert!(heading.modifier.contains(Modifier::DIM));
    let mut marks = 0;
    for y in 0..30 {
        for x in 0..window.app.sidebar.area.width {
            let cell = &buffer[(x, y)];
            assert_eq!(cell.bg, Color::Reset);
            // A word in a status colour could be too pale for the background.
            assert!(cell.fg == Color::Reset || x == 1, "{x},{y}: {cell:?}");
            marks += usize::from(cell.fg != Color::Reset);
        }
    }
    assert_eq!(marks, 2);
    let row = window.row(0);
    let at = row[..row.find('◆').unwrap()].width() as u16;
    assert_ne!(buffer[(at, 0)].fg, Color::Reset);
    assert_eq!(buffer[(at + 2, 0)].fg, Color::Reset);
}

#[test]
fn a_name_that_draws_wider_than_it_measures_stays_in_its_column() {
    let mut window = Window::new(120, 30);
    for (pairs, ending) in [(8, " ···"), (17, "")] {
        let pane = &mut window.app.project.workspaces[0].sessions[0];
        pane.label = Some("لا".repeat(pairs));
        if ending.is_empty() {
            pane.program_status = None;
        }
        window.app.tab_views.clear();
        window.draw();
        assert!(window.list()[1].ends_with(ending), "{}", window.list()[1]);
        for y in 2..30 {
            let cell = &window.screen.backend().buffer()[(27, y)];
            assert!(["│", "┤"].contains(&cell.symbol()), "{y}: {cell:?}");
        }
    }
}

#[test]
fn an_edge_drag_interrupted_by_a_dialog_leaves_the_pointer_working() {
    let mut window = Window::new(120, 30);
    window.mouse(MouseEventKind::Down(MouseButton::Left), (27, 20));
    window.app.show_alert("Chat", "It ended.");
    // The dialog takes the release.
    window.mouse(MouseEventKind::Up(MouseButton::Left), (60, 20));
    window.app.alert = None;
    let at = |kind| MouseEvent {
        kind,
        column: 60,
        row: 20,
        modifiers: KeyModifiers::NONE,
    };
    assert!(!window.app.drag_sidebar(at(MouseEventKind::ScrollDown)));
    assert!(!window.app.drag_sidebar(at(MouseEventKind::Moved)));
    window.mouse(MouseEventKind::Drag(MouseButton::Left), (60, 20));
    assert_eq!(window.app.sidebar.area.width, 28);
}

#[test]
fn pane_key_mode_offers_no_dialog_that_would_lack_the_keyboard() {
    let mut window = Window::new(120, 30);
    let starts = |window: &Window| {
        let hits = window.app.sidebar.hits.iter();
        hits.filter(|(_, target)| matches!(target, Target::New(_)))
            .count()
    };
    assert_eq!(starts(&window), 2);
    window.app.native_keys = true;
    window.draw();
    assert_eq!(starts(&window), 0);
    assert!(!window.list().join("").contains('+'));
    window.click("shell");
    assert_eq!(window.focused(), Some(3));
}

#[test]
fn needs_you_passes_over_chats_that_only_share_their_status() {
    let mut window = Window::new(120, 30);
    window.app.project.workspaces[1].sessions[0].program_status = None;
    let mut secret = job('a', JobState::Waiting, "");
    secret.work = true;
    let open = job('b', JobState::Waiting, "codex · harbor / docs");
    let studio = "3".repeat(32);
    window.pair(vec![
        peer("macbook", MAC, true, vec![secret]),
        peer("studio", &studio, true, vec![open]),
    ]);
    assert!(window.row(0).contains("◆ 2 need you"));
    let next = |window: &Window| match window.app.next_waiting() {
        Some(Target::Job(chat)) => chat.device.unwrap(),
        _ => panic!("expected a chat on a paired device"),
    };
    assert_eq!(next(&window), studio.parse().unwrap());
    // With nothing else to answer, the click explains the one that is left.
    window.app.remote_jobs.retain(|job| job.work);
    assert_eq!(next(&window), MAC.parse().unwrap());
    window.app.remote_jobs.clear();
    assert!(window.app.next_waiting().is_none());
}

#[test]
fn every_supported_terminal_sends_the_shortcut() {
    let ghostty = include_str!("../../../integrations/ghostty.conf");
    for key in ["ctrl+shift+b", "super+b"] {
        assert!(ghostty.contains(&format!("keybind = crit/{key}=csi:98;6u\n")));
    }
    let kitty = include_str!("../../../integrations/kitty.conf");
    assert!(kitty.contains("ctrl+shift+b send_text all \\x1b[98;6u\n"));
    for code in ['b', 'B'] {
        let key = KeyEvent::new(
            KeyCode::Char(code),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert_eq!(keys::action(key), Some(Action::ToggleSidebar));
    }
}

#[test]
fn needs_you_finds_its_chat_before_the_next_frame() {
    let mut window = Window::new(120, 30);
    let row = window.row(0);
    let column = row[..row.find('◆').unwrap()].width() as u16;
    // What a rename, or a report from a paired device, does after a frame.
    window.app.tab_views.clear();
    window.mouse(MouseEventKind::Down(MouseButton::Left), (column, 0));
    assert_eq!(window.focused(), Some(2));
}

#[test]
fn numbers_start_over_once_their_chats_are_closed() {
    let mut window = Window::new(120, 30);
    let mut next = 2;
    for round in 0..3 {
        for _ in 0..2 {
            let mut pane = sleeping_session(&window.app, Path::new("/"), next);
            pane.kind = "omp".into();
            next += 1;
            window.app.project.workspaces[0].sessions.push(pane);
        }
        window.app.tab_views.clear();
        window.draw();
        let list = window.list().join("\n");
        assert!(list.contains("omp #1") && list.contains("omp #2"), "{list}");
        assert!(!list.contains("omp #3"), "round {round}: {list}");
        let opened = next - 2;
        window.app.project.workspaces[0]
            .sessions
            .retain(|session| session.id < opened);
    }
}

#[test]
fn programs_in_one_worktree_stay_distinct() {
    // 28 columns: the word for the status would take the place of the names.
    let mut window = Window::new(120, 30);
    let mut pane = sleeping_session(&window.app, Path::new("/"), 7);
    pane.kind = "claude".into();
    pane.program_status = report(State::Working, None);
    window.app.project.workspaces[0].sessions.push(pane);
    window.app.tab_views.clear();
    window.draw();
    for order in ["by project", "by activity"] {
        assert!(window.row(0).contains(order));
        let list = window.list();
        let rows: Vec<_> = list.iter().filter(|row| row.contains("main")).collect();
        assert_eq!(rows.len(), 2, "{list:#?}");
        for (row, name) in rows.iter().zip(["claude #1", "claude #2"]) {
            assert!(row.contains(name), "{list:#?}");
        }
        window.click(order);
    }
}

#[test]
fn a_tab_without_a_session_says_so() {
    let mut window = Window::new(120, 30);
    window.app.saved_projects[0].workspaces[0].sessions.clear();
    window.app.tab_views.clear();
    window.draw();
    let list = window.list();
    let at = list.iter().position(|row| row.starts_with(" notes"));
    assert_eq!(list[at.unwrap() + 1].trim(), "no session", "{list:#?}");
}

impl Window {
    /// Adds an idle chat as the worktree at `index`. The focus stays where it is.
    fn add_chat(&mut self, index: usize, id: u64, branch: &str) {
        let mut tree = self.app.project.workspaces[1].tree.clone();
        tree.id = format!("tree-{id}");
        tree.branch = branch.into();
        let mut work = Workspace::new(tree);
        work.sessions
            .push(sleeping_session(&self.app, Path::new("/"), id));
        let project = &mut self.app.project;
        project.workspaces.insert(index, work);
        project.active += usize::from(project.active >= index);
        self.app.tab_views.clear();
    }

    fn focus(&mut self, id: u64) {
        let (slot, workspace, session) = self.app.find_session(id).unwrap();
        self.app.focus_tab(slot, workspace, Some(session)).unwrap();
    }

    fn line(&self, text: &str) -> Option<usize> {
        self.list().iter().position(|row| row.contains(text))
    }

    /// What a terminal shows, where a wide character covers the cell after it.
    fn cells(&self) -> Vec<ratatui::buffer::Cell> {
        let mut cells = self.screen.backend().buffer().content.clone();
        for at in 1..cells.len() {
            if cells[at - 1].symbol().width() > 1 {
                cells[at].reset();
            }
        }
        cells
    }

    /// How much of the highlight each row of the list has, from 0 to 1.
    fn light(&self) -> Vec<f32> {
        let buffer = self.screen.backend().buffer();
        let tint = |y| blend(buffer[(1, y)].bg, [32; 3], [224; 3]).unwrap_or(0.0);
        (2..buffer.area.height).map(|y| tint(y) * 8.0).collect()
    }

    /// Leaves nothing that moves on its own.
    fn calm(&mut self) {
        for work in self.app.all_workspaces_mut() {
            for pane in &mut work.sessions {
                pane.program_status = None;
            }
        }
    }
}

#[test]
fn the_sidebar_slides_and_turns_back_without_a_jump() {
    for height in [30, 20] {
        let mut window = Window::new(120, height);
        window.calm();
        for pane in window
            .app
            .project
            .workspaces
            .iter_mut()
            .flat_map(|w| &mut w.sessions)
        {
            pane.parser
                .lock()
                .process("\r\n\r\nprompt 日本語".as_bytes());
        }
        window.draw();
        let shown = window.cells();
        let width = window.app.panes[0].body.width;
        window.app.toggle_sidebar();
        window.draw();
        let hidden = window.cells();
        assert_ne!(shown, hidden);
        // Where the program's output starts.
        let edge = |window: &Window| {
            (0..height).find_map(|y| {
                let row = window.row(y);
                Some(row[..row.find("prompt")?].width())
            })
        };
        assert_eq!(edge(&window), Some(0));
        let mut last = 0;
        let mut seen = std::collections::BTreeSet::new();
        window.app.toggle_sidebar();
        for at in 0..8 {
            let tick = window.frame(if at == 0 { 0 } else { 16 });
            assert_eq!(tick, Some(Duration::from_millis(16)));
            // Programs get their final size at once and only the picture moves.
            assert_eq!(window.app.panes[0].body.width, width);
            let now = edge(&window).unwrap();
            assert!(now >= last && now <= 28, "{last} then {now}");
            assert_eq!(window.row(0).chars().nth(1), Some('«'));
            assert!(window.row(0).trim_end().ends_with('+'));
            last = now;
            seen.insert(now);
        }
        assert!(seen.len() > 5 && last > 14, "{seen:?}");
        // Turning back goes on from here. Beside the sidebar a terminal has a margin.
        window.app.toggle_sidebar();
        window.frame(0);
        assert_eq!(edge(&window), Some(last - 1));
        assert_eq!(window.row(0).chars().nth(1), Some('»'));
        assert_eq!(window.row(0).matches(['«', '»']).count(), 1);
        window.frame(16);
        assert!(edge(&window).unwrap() < last);
        window.draw();
        assert!(window.cells() == hidden, "{height} rows");
        window.app.toggle_sidebar();
        window.draw();
        assert!(window.cells() == shown, "{height} rows");
        // A dialog does not wait for it, and nor does a dragged edge slide.
        window.app.toggle_sidebar();
        window.app.show_alert("Title", "Text");
        assert_eq!(window.frame(0), None);
        window.app.alert = None;
        assert_eq!(window.frame(0), None);
        assert!(window.cells() == hidden, "{height} rows");
    }
}

#[test]
fn a_press_during_the_slide_reaches_only_what_stays_in_place() {
    let mut window = Window::new(120, 30);
    window.calm();
    window.draw();
    let left = MouseButton::Left;
    for opening in [false, true] {
        assert_eq!(window.app.sidebar.open, !opening);
        window.app.toggle_sidebar();
        window.frame(0);
        window.frame(48);
        // Chats, tabs, the edge and the terminals are all on their way.
        for y in 0..30 {
            for x in 0..114 {
                if y > 0 || x >= 3 {
                    window.point(MouseEventKind::Down(left), (x, y));
                    window.point(MouseEventKind::Up(left), (x, y));
                }
            }
        }
        window.point(MouseEventKind::ScrollDown, (5, 10));
        let app = &window.app;
        assert!(app.modal.is_none() && app.selection.is_none() && app.mouse_capture.is_none());
        assert!(!app.sidebar.dragging && app.sidebar.scroll == 0);
        assert_eq!(
            (window.focused(), window.app.sidebar.open),
            (Some(1), opening)
        );
        // They work again from the first frame that has everything in place.
        let mut last = window.cells();
        while window.app.sidebar.motion.sliding() {
            last = window.cells();
            window.frame(8);
        }
        let settled = window.cells();
        window.draw();
        assert!(window.cells() == settled && last != settled);
        window.app.toggle_sidebar();
        window.frame(0);
        window.frame(48);
        window.app.toggle_sidebar();
        window.frame(0);
        // The button turns it back, and the toolbar works.
        window.point(MouseEventKind::Down(left), (1, 0));
        assert_eq!(window.app.sidebar.open, !opening);
        window.frame(0);
        window.point(MouseEventKind::Down(left), (1, 0));
        window.frame(0);
        assert!(window.app.sidebar.motion.sliding());
        let menu = window.row(0).find('⋯').unwrap();
        let menu = window.row(0)[..menu].width() as u16;
        window.point(MouseEventKind::Down(left), (menu, 0));
        assert!(window.app.modal.take().is_some());
        window.draw();
        assert!(!window.app.sidebar.motion.sliding());
    }
    window.click("other");
    assert_eq!(window.focused(), Some(2));
}

#[test]
fn chats_come_go_and_move_smoothly() {
    let mut window = Window::new(120, 30);
    window.calm();
    window.draw();
    assert_eq!(window.frame(0), None, "a list at rest needs no frames");
    let shade = |window: &Window, text: &str| {
        let y = window.line(text)? as u16 + 2;
        let cell = &window.screen.backend().buffer()[(3, y)];
        blend(cell.fg, [32; 3], [224; 3])
    };
    // A new chat fades in where the others make room for it.
    window.add_chat(1, 7, "extra");
    let mut last = 0.0;
    for _ in 0..12 {
        assert!(window.frame(16).is_some());
        if let Some(now) = shade(&window, "extra") {
            assert!(now >= last, "{last} then {now}");
            last = now;
        }
        assert!(window.line("main") == Some(1) && window.line("other").is_some());
    }
    window.draw();
    assert_eq!(window.line("extra"), Some(2));
    assert_eq!(window.line("other"), Some(3));
    assert!(shade(&window, "extra") > Some(0.75));
    let settled = window.cells();
    // One that closes fades out, and the others close the gap over it.
    window.app.project.workspaces.remove(1);
    window.app.tab_views.clear();
    window.frame(0);
    assert_eq!(window.line("extra"), Some(2));
    window.frame(32);
    assert!(shade(&window, "extra") < Some(0.6));
    window.frame(64);
    assert_eq!(
        (window.line("extra"), window.line("other")),
        (None, Some(2))
    );
    // It comes back in the middle of that.
    window.add_chat(1, 7, "extra");
    window.draw();
    assert!(window.cells() == settled);
    // The first paired device puts a heading over the others, which only move down.
    window
        .app
        .set_link_peers(vec![peer("macbook", MAC, true, Vec::new())]);
    window.frame(0);
    window.frame(100);
    for name in ["fixture", "notes"] {
        let y = window.line(name).unwrap() as u16 + 2;
        let cell = &window.screen.backend().buffer()[(1, y)];
        assert!(blend(cell.fg, [32; 3], [224; 3]) > Some(0.65), "{name}");
    }
    window.pair(Vec::new());
    assert!(window.cells() == settled);
    // In another order every chat travels to its new place, and can be clicked on the way.
    window.app.project.workspaces[2].sessions[0].program_status = report(State::Blocked, None);
    window.draw();
    window.app.toggle_sidebar_order();
    let mut path = Vec::new();
    for _ in 0..14 {
        window.frame(16);
        path.extend(window.line("other"));
        // Nothing passes over the focused one and its highlight.
        let lit = window.light().iter().position(|&share| share > 0.9);
        assert!(window.list()[lit.unwrap()].contains("main"));
    }
    path.dedup();
    assert_eq!(path, [3, 2, 1]);
    window.app.toggle_sidebar_order();
    let line = loop {
        window.frame(16);
        match window.line("other") {
            Some(line @ 2) => break line,
            _ => assert!(window.app.navigation_animating()),
        }
    };
    let y = line as u16 + 2;
    window.press((5, y));
    assert_eq!(window.focused(), Some(2));
}

#[test]
fn the_highlight_glides_to_the_focused_chat_and_stays_on_it() {
    let mut window = Window::new(120, 30);
    window.calm();
    for id in 10..16 {
        window.add_chat(1, id, &format!("branch-{id}"));
    }
    window.draw();
    let on = |window: &Window| {
        let light = window.light();
        let total: f32 = light.iter().sum();
        assert!((total - 1.0).abs() < 0.12, "{light:?}");
        let sum: f32 = (0_u16..)
            .zip(&light)
            .map(|(y, share)| f32::from(y) * share)
            .sum();
        sum / total
    };
    assert_eq!(on(&window), 1.0);
    window.focus(10);
    let target = window.line("branch-10").unwrap() as f32;
    let mut last = 1.0;
    let mut between = 0;
    for _ in 0..12 {
        assert!(window.frame(16).is_some());
        let now = on(&window);
        assert!(now >= last - 0.1 && now <= target, "{last} then {now}");
        between += usize::from(now.fract() > 0.1);
        last = now;
    }
    assert!(between > 3);
    window.frame(32);
    assert_eq!(on(&window), target);
    // When the list moves under it, it keeps to its chat.
    window.add_chat(1, 20, "extra");
    for _ in 0..14 {
        window.frame(16);
        assert_eq!(on(&window), window.line("branch-10").unwrap() as f32);
    }
    // Without known colours only the marker moves.
    window.app.window_colors = None;
    window.draw();
    window.focus(1);
    let mut path = Vec::new();
    for _ in 0..14 {
        window.frame(16);
        let marked: Vec<_> = (0..28)
            .filter(|&y| window.list()[y].starts_with('▎'))
            .collect();
        assert_eq!(marked.len(), 1);
        path.extend(marked);
    }
    path.dedup();
    assert!(path.len() > 4 && path.last() == Some(&1), "{path:?}");
}

#[test]
fn working_dots_light_up_in_turn_and_give_way_to_a_percentage() {
    let mut window = Window::new(120, 30);
    window.draw();
    let y = window.line("main").unwrap() as u16 + 2;
    let mut turns = Vec::new();
    for _ in 0..16 {
        let tick = window.frame(125).unwrap();
        assert!(tick <= Duration::from_millis(125));
        let buffer = window.screen.backend().buffer();
        let light = [23, 24, 25].map(|x| {
            assert_eq!(buffer[(x, y)].symbol(), "•");
            blend(buffer[(x, y)].fg, [32; 3], [144, 191, 255]).unwrap()
        });
        turns.push((0..3).find(|&dot| light[dot] > 0.9));
    }
    turns.dedup();
    let cycle = [Some(0), Some(1), Some(2), None];
    let start = cycle.iter().position(|turn| *turn == turns[0]).unwrap();
    for (at, turn) in turns.iter().enumerate() {
        assert_eq!(*turn, cycle[(start + at) % 4], "{turns:?}");
    }
    let pane = &mut window.app.project.workspaces[0].sessions[0];
    pane.program_status.as_mut().unwrap().detail.progress = Some(42);
    window.draw();
    assert!(window.list()[1].ends_with(" 42%"));
}

#[test]
fn a_waiting_chat_says_what_it_asks_and_scrolls_what_does_not_fit() {
    let mut window = Window::new(120, 30);
    let ask = |window: &mut Window, text: &str| {
        let pane = &mut window.app.project.workspaces[1].sessions[0];
        pane.program_status.as_mut().unwrap().detail.message = Some(text.into());
        window.frame(0);
    };
    let shown = |window: &Window| window.list()[2].clone();
    ask(&mut window, "Run\n tests?");
    assert_eq!(shown(&window), " ◆ other        Run tests?");
    let long = "Allow pnpm db:migrate on staging?";
    ask(&mut window, long);
    // It rests long enough to read its start, then goes by once and starts again.
    assert_eq!(shown(&window), " ◆ other  Allow pnpm db:mi");
    window.frame(2400);
    assert_eq!(shown(&window), " ◆ other  Allow pnpm db:mi");
    window.frame(300);
    assert_eq!(shown(&window), " ◆ other  llow pnpm db:mig");
    window.frame(200 * 20);
    assert_eq!(shown(&window), " ◆ other   on staging?  ·");
    // A new message starts at its beginning.
    ask(&mut window, "Use the production database for this?");
    assert_eq!(shown(&window), " ◆ other  Use the producti");
    // A name keeps its whole length while the message has some room, and a longer one gives way.
    window.app.project.workspaces[1].custom_name = Some("apple-pay-set".into());
    window.app.tab_views.clear();
    window.frame(0);
    assert_eq!(shown(&window), " ◆ apple-pay-set  Use the");
    window.app.project.workspaces[1].custom_name = Some("feature/apple-pay-checkout".into());
    window.app.tab_views.clear();
    window.frame(0);
    let row = shown(&window);
    assert!(
        row.ends_with("  Use the prod") && row.contains('…'),
        "{row}"
    );
    // With too little room for a message, the reason still shows.
    window.app.sidebar.width = Some(25);
    window.draw();
    assert!(shown(&window).ends_with("  approval"), "{}", shown(&window));
    // Agents that do not report through their terminal say it through their plug-in.
    window.app.sidebar.width = None;
    let work = &mut window.app.project.workspaces[1];
    work.custom_name = None;
    let pane = &mut work.sessions[0];
    pane.program_status = None;
    pane.state = integration::AgentState::Blocked;
    pane.message = Some("Which file?".into());
    window.app.tab_views.clear();
    window.frame(0);
    assert_eq!(shown(&window), " ◆ other       Which file?");
    let pane = &mut window.app.project.workspaces[1].sessions[0];
    pane.state = integration::AgentState::Working;
    window.draw();
    assert!(!shown(&window).contains("Which"));
}

#[test]
fn a_waiting_mark_beats_twice_and_rests() {
    let mut window = Window::new(120, 30);
    window.app.project.workspaces[0].sessions[0].program_status = None;
    window.draw();
    let mut marks = String::new();
    let end = window.clock + Duration::from_millis(3000);
    let mut tick = window.frame(0).unwrap();
    while window.clock < end {
        tick = window.frame(tick.as_millis() as u64).unwrap();
        let row = window.row(4);
        let mark = row.chars().nth(1).unwrap();
        // The count in the title keeps time with the rows.
        assert!(window.row(0).contains(&format!("{mark} 1 needs you")));
        marks.push(mark);
    }
    // Two beats in a second and a half, and a frame only when the mark changes.
    assert!((8..10).contains(&marks.chars().count()), "{marks}");
    assert!("◆◇◆◇◆◇◆◇◆◇".contains(&marks), "{marks}");
}

#[test]
fn a_long_list_fades_at_its_ends_and_scrolls_smoothly() {
    let mut window = Window::new(120, 24);
    window.calm();
    for id in 10..60 {
        window.add_chat(1, id, &format!("branch-{id}"));
    }
    window.draw();
    let buffer = |window: &Window| window.screen.backend().buffer().clone();
    let shade = |window: &Window, y: u16| {
        let row = &buffer(window);
        (1..20).find_map(|x| {
            (row[(x, y)].symbol() != " ").then(|| blend(row[(x, y)].fg, [32; 3], [224; 3]))
        })
    };
    let faint = |shade: Option<Option<f32>>| shade.flatten().unwrap() < 0.45;
    // At the top only the far end fades.
    assert!(!faint(shade(&window, 2)) && faint(shade(&window, 23)));
    let wheel = |window: &mut Window, kind| {
        window.point(kind, (5, 10));
    };
    let top = window.list()[5].clone();
    wheel(&mut window, MouseEventKind::ScrollDown);
    let mut path = Vec::new();
    for _ in 0..14 {
        window.frame(16);
        path.extend(window.list().iter().position(|row| *row == top));
    }
    path.dedup();
    assert_eq!(path, [5, 4, 3, 2]);
    assert!(faint(shade(&window, 2)) && faint(shade(&window, 23)));
    // A chat that gets the focus stops clear of the fade, from either side.
    for id in [30, 59, 12, 10, 58] {
        window.focus(id);
        window.draw();
        let line = window.line(&format!("branch-{id}")).unwrap();
        assert!((1..21).contains(&line), "{id} at {line}");
    }
    // At the far end only the near one fades.
    for _ in 0..30 {
        wheel(&mut window, MouseEventKind::ScrollDown);
    }
    window.draw();
    assert!(faint(shade(&window, 2)) && !faint(shade(&window, 23)));
}

#[test]
fn nothing_moves_when_the_window_opens_or_changes_size() {
    let mut window = Window::new(120, 30);
    window.calm();
    window.app.sidebar.motion = Default::default();
    assert_eq!(window.frame(0), None);
    let settled = window.cells();
    window.draw();
    assert!(window.cells() == settled);
    for (width, height) in [
        (100, 30),
        (100, 9),
        (100, 10),
        (79, 30),
        (120, 11),
        (160, 50),
    ] {
        window.resize(width, height);
        assert_eq!(window.frame(0), None, "{width}x{height}");
    }
    // A slide ends with the size it began in, also when it was never drawn.
    window.resize(120, 20);
    window.draw();
    window.app.toggle_sidebar();
    window.frame(0);
    assert!(window.frame(16).is_some());
    window.resize(120, 30);
    assert_eq!(window.frame(16), None);
    assert_eq!(window.app.sidebar.area, Rect::default());
    window.resize(20, 5);
    window.app.toggle_sidebar();
    window.frame(0);
    window.resize(120, 30);
    assert_eq!(window.frame(16), None);
    assert_eq!(window.app.sidebar.area.width, 28);
    // Nor does a dragged edge slide.
    window.mouse(MouseEventKind::Down(MouseButton::Left), (27, 20));
    for column in [36, 40, 33] {
        window.point(MouseEventKind::Drag(MouseButton::Left), (column, 20));
        assert_eq!(window.frame(0), None);
        assert_eq!(window.app.sidebar.area.width, column + 1);
    }
}

#[test]
fn any_moment_of_a_motion_stays_within_the_sidebar() {
    for (palette, (width, height)) in [(true, (120, 24)), (false, (80, 14)), (true, (200, 60))] {
        let mut window = Window::new(width, height);
        if !palette {
            window.app.window_colors = None;
        }
        window.pair(vec![peer(
            "macbook",
            MAC,
            true,
            vec![job(
                'a',
                JobState::Waiting,
                "codex · harbor / 日本語で相談している",
            )],
        )]);
        let mut seed = 7_u64;
        let mut roll = |sides: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % sides
        };
        let mut next = 10;
        for _ in 0..400 {
            let count = window.app.project.workspaces.len() as u64;
            match roll(11) {
                0 | 1 if count < 40 => {
                    let at = roll(count + 1) as usize;
                    window.add_chat(at.max(1), next, &format!("枝-{next}"));
                    next += 1;
                }
                2 if count > 3 => {
                    let at = 1 + roll(count - 1) as usize;
                    if window.app.project.active != at {
                        window.app.project.workspaces.remove(at);
                        window.app.project.active -= usize::from(window.app.project.active > at);
                        window.app.tab_views.clear();
                    }
                }
                3 => window.app.toggle_sidebar_order(),
                4 => window.app.toggle_sidebar(),
                5 => {
                    let at = roll(count) as usize;
                    window.focus(window.app.project.workspaces[at].sessions[0].id);
                }
                6 => {
                    let at = roll(count) as usize;
                    window.app.project.workspaces[at].sessions[0].program_status = report(
                        [State::Working, State::Blocked, State::Done][roll(3) as usize],
                        None,
                    );
                }
                7 => window.app.sidebar.scroll += roll(30) as usize,
                8 => {
                    let sizes = [(29, 9), (79, 30), (85, 12), (90, 23), (200, 60)];
                    let (wide, high) = sizes[roll(5) as usize];
                    window.resize(wide, high);
                    window.frame(roll(90));
                    window.resize(width, height);
                }
                9 => window.app.show_alert("Title", "Text"),
                _ => window.app.sidebar.scroll = 0,
            }
            window.frame(roll(90));
            let dialog = window.app.alert.take().is_some();
            let columns = window.app.sidebar.area.width;
            let buffer = window.screen.backend().buffer();
            if columns > 0 && !dialog && !window.app.sidebar.motion.sliding() {
                for y in 2..height {
                    let edge = buffer[(columns - 1, y)].symbol();
                    assert!(["│", "┤", "┃"].contains(&edge), "{y}: {edge:?}");
                }
            }
            for (hit, _) in &window.app.sidebar.hits {
                assert!(hit.right() <= width && hit.bottom() <= height);
            }
        }
        // It ends as a window would that never moved anything.
        window.draw();
        let moved = window.cells();
        let scroll = window.app.sidebar.scroll;
        window.app.sidebar.motion = Default::default();
        window.clock -= Duration::from_millis(1000);
        window.frame(1000);
        assert_eq!(window.app.sidebar.scroll, scroll);
        assert!(window.cells() == moved);
    }
}

impl Window {
    /// Has Git list the open checkouts of the fixture's project and three that have no tab:
    /// one on a branch, one detached, and one whose directory is gone.
    fn list_checkouts(&mut self) {
        let other = self.app.project.workspaces[1].tree.clone();
        let spare = |id: &str, branch: &str, prunable| Worktree {
            id: id.into(),
            path: other.path.with_file_name(id),
            branch: branch.into(),
            head: "1".repeat(40),
            prunable,
            ..other.clone()
        };
        let open = self.app.project.workspaces.iter();
        let mut trees: Vec<_> = open.map(|work| work.tree.clone()).collect();
        trees.extend([
            spare("spare", "spare", false),
            spare("wb1", "", false),
            spare("gone", "gone", true),
        ]);
        self.app.project.trees = trees;
        self.draw();
    }

    /// Where the 🗑 of each row is, with the checkout it removes.
    fn trashes(&self) -> Vec<(String, (u16, u16))> {
        let hits = self.app.sidebar.hits.iter();
        hits.filter_map(|(area, target)| match target {
            Target::Trash { tree, .. } => Some((tree.clone(), (area.x + 1, area.y))),
            _ => None,
        })
        .collect()
    }

    fn trash(&mut self, tree: &str) {
        let trashes = self.trashes();
        let (_, at) = trashes.iter().find(|(id, _)| id == tree).unwrap();
        self.press(*at);
    }

    fn key(&mut self, code: KeyCode) {
        self.app
            .modal_key(KeyEvent::new(code, KeyModifiers::NONE))
            .unwrap();
        self.draw();
    }

    fn screen(&self) -> String {
        let height = self.screen.size().unwrap().height;
        (0..height).map(|y| self.row(y) + "\n").collect()
    }
}

#[test]
fn every_checkout_is_listed_and_a_linked_one_ends_in_a_trash() {
    // Its cell stays under the `+` only while the glyph takes one column.
    assert_eq!("🗑".width(), 1);
    let mut window = Window::new(120, 30);
    assert!(window.trashes().is_empty(), "Git lists no checkout yet");
    window.list_checkouts();
    assert_eq!(
        &window.list()[..8],
        [
            " fixture                 +",
            "▎~ main  claude        ···",
            " ◆ other  needs approval 🗑",
            "   spare                 🗑",
            "   wb1  detached         🗑",
            "   gone  missing         🗑",
            "",
            " notes                   +",
        ]
    );
    // A repository keeps its main checkout, and a plain folder has none to remove.
    let trees: Vec<_> = window.trashes().into_iter().map(|(tree, _)| tree).collect();
    assert_eq!(trees, ["other", "spare", "wb1", "gone"]);

    // The rest of a row opens the checkout, if it is still there.
    window.click("spare");
    assert!(matches!(
        &window.app.modal,
        Some(Modal::ChooseAgent { target: AgentTarget::Checkout { tree, .. }, .. })
            if tree.id == "spare"
    ));
    window.app.modal = None;
    window.click("gone");
    assert!(window.app.modal.is_none());
    let alert = window.app.alert.take().unwrap();
    assert!(alert.text.contains("missing"), "{}", alert.text);

    // The order by activity is of chats alone.
    window.click("by project");
    let list = window.list().join("\n");
    assert!(window.trashes().is_empty(), "{list}");
    assert!(!list.contains("spare") && !list.contains('🗑'), "{list}");
    window.click("by activity");
    assert_eq!(window.trashes().len(), 4);

    // In pane-key mode a dialog would not get the keyboard, and each of these takes one.
    window.app.native_keys = true;
    window.draw();
    assert!(window.trashes().is_empty() && window.line("spare").is_none());
}

#[test]
fn a_trash_asks_first_and_names_the_work_that_would_be_lost() {
    let mut window = Window::new(120, 30);
    window.list_checkouts();
    let reviewing = |window: &Window, tree: &str| {
        matches!(&window.app.modal, Some(Modal::Cleanup(dialog))
            if dialog.direct
                && dialog.step == CleanupStep::Confirm
                && dialog.tree().unwrap().id == tree)
    };
    let shows = |window: &Window, texts: &[&str]| {
        let screen = window.screen();
        for text in texts {
            assert!(
                screen.contains(text),
                "{text:?} is not on screen:\n{screen}"
            );
        }
    };
    let removed = |window: &mut Window, tree: &str, result| {
        let tree = tree.into();
        let scratch = None;
        let event = Event::Removed {
            tree,
            result,
            scratch,
        };
        window.app.handle(event).unwrap();
        window.draw();
    };

    // Uncommitted work. Until Git has told of it there is nothing to confirm.
    window.trash("spare");
    assert!(reviewing(&window, "spare"));
    shows(&window, &["Delete checkout?", "Checking for changes"]);
    window.key(KeyCode::Char('y'));
    assert!(reviewing(&window, "spare"));
    let dirty = worktree::Loss {
        files: 2,
        commits: 0,
    };
    inspected(&mut window.app, &window.jobs, dirty);
    window.draw();
    let warned = [
        "Deletes 2 uncommitted files",
        "Git branch is kept",
        "y delete anyway",
    ];
    shows(&window, &warned);
    // Backing out keeps everything, and there is no list of checkouts to go back to.
    window.key(KeyCode::Enter);
    assert!(window.app.modal.is_none() && window.jobs.try_recv().is_err());
    window.trash("spare");
    inspected(&mut window.app, &window.jobs, dirty);
    window.key(KeyCode::Char('y'));
    assert!(matches!(
        window.jobs.try_recv(),
        Ok(Job::Remove { tree, discard: true, .. }) if tree.id == "spare"
    ));
    assert!(window.line("spare  removing").is_some());
    assert!(!window.trashes().iter().any(|(tree, _)| tree == "spare"));
    removed(&mut window, "spare", Ok(()));
    assert!(window.app.modal.is_none() && window.line("spare").is_none());

    // Commits that only a detached checkout holds.
    window.trash("wb1");
    let unheld = worktree::Loss {
        files: 0,
        commits: 3,
    };
    inspected(&mut window.app, &window.jobs, unheld);
    window.draw();
    shows(
        &window,
        &["Drops 3 commits that no branch holds", "y delete anyway"],
    );
    assert!(!window.screen().contains("Detached commit kept"));
    window.key(KeyCode::Esc);
    assert!(window.app.modal.is_none());

    // A directory that is gone has nothing in it to lose.
    window.trash("gone");
    inspected(&mut window.app, &window.jobs, worktree::Loss::default());
    window.draw();
    shows(
        &window,
        &[
            "Remove Git registration?",
            "Directory is missing",
            "y confirm",
        ],
    );
    window.key(KeyCode::Esc);

    // A refusal says why, and so does a checkout that cannot be removed at all.
    window.trash("wb1");
    inspected(&mut window.app, &window.jobs, worktree::Loss::default());
    window.key(KeyCode::Char('y'));
    assert!(matches!(
        window.jobs.try_recv(),
        Ok(Job::Remove { discard: false, .. })
    ));
    removed(
        &mut window,
        "wb1",
        Err("refusing to remove dirty worktree".into()),
    );
    assert!(window.app.modal.is_none() && window.line("wb1").is_some());
    assert!(window.app.alert.take().unwrap().text.contains("dirty"));
    let trees = &mut window.app.project.trees;
    trees
        .iter_mut()
        .find(|tree| tree.id == "wb1")
        .unwrap()
        .locked = true;
    window.draw();
    window.trash("wb1");
    assert!(window.app.modal.is_none() && window.jobs.try_recv().is_err());
    assert!(window.app.alert.take().unwrap().text.contains("locked"));

    // The checkout of an open tab: its chat ends with it.
    window.trash("other");
    inspected(&mut window.app, &window.jobs, worktree::Loss::default());
    window.draw();
    shows(&window, &["Ends 1 open pane", "y confirm"]);
    window.key(KeyCode::Char('y'));
    assert!(matches!(
        window.jobs.try_recv(),
        Ok(Job::Remove { tree, discard: false, .. }) if tree.id == "other"
    ));
    removed(&mut window, "other", Ok(()));
    assert!(window.app.modal.is_none() && window.line("other").is_none());
    assert_eq!(window.app.project.workspaces.len(), 1);
}
