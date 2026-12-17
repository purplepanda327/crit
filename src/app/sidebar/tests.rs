use super::*;
use crate::app::tests::{interaction_app, sleeping_session};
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
    _jobs: mpsc::Receiver<Job>,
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
            _jobs: jobs,
            _events: events,
            _folder: folder,
        };
        window.draw();
        window
    }

    fn draw(&mut self) {
        ui::resize_sessions(&mut self.app, self.screen.size().unwrap()).unwrap();
        self.screen
            .draw(|frame| {
                ui::draw(frame, &mut self.app);
            })
            .unwrap();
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
                        c => c,
                    })
                    .collect();
                row.trim_end().to_owned()
            })
            .collect()
    }

    fn mouse(&mut self, kind: MouseEventKind, (column, row): (u16, u16)) {
        self.app
            .handle(Event::Input(crossterm::event::Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })))
            .unwrap();
        self.draw();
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
            "▎~ main  claude    working",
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
            " ~ My named chat   working",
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
    window.click("◆ 2 need you");
    assert_eq!(window.focused(), Some(2));
    assert!(window.app.alert.is_none());
    window.click("◆ 2 need you");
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
            "▎~ main  fixture",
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
    window.press(git);
    assert!(matches!(window.app.modal, Some(Modal::NewWorktree { .. })));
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
    assert_eq!(list[1..4], [" harbor", " ~ docs  codex     working", ""]);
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
            " ~ Chat            working",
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
        // Let the highlight finish its sweep.
        std::thread::sleep(Duration::from_millis(400));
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
    for (pairs, ending) in [(8, " working"), (17, "")] {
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
        for (row, name) in rows.iter().zip(["claude #1", "claude #7"]) {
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
