use super::{tests::interaction_app, *};
use ratatui::{Terminal, backend::TestBackend};

fn key(app: &mut App, code: KeyCode) {
    app.handle(Event::Input(crossterm::event::Event::Key(KeyEvent::new(
        code,
        KeyModifiers::NONE,
    ))))
    .unwrap();
}

fn press(app: &mut App, (column, row): (u16, u16)) {
    app.handle(Event::Input(crossterm::event::Event::Mouse(
        crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        },
    )))
    .unwrap();
}

fn draw(app: &mut App, terminal: &mut Terminal<TestBackend>) {
    ui::resize_sessions(app, terminal.size().unwrap()).unwrap();
    terminal
        .draw(|frame| {
            ui::draw(frame, app);
        })
        .unwrap();
}

fn locate(terminal: &Terminal<TestBackend>, text: &str) -> (u16, u16) {
    let buffer = terminal.backend().buffer();
    for y in 0..buffer.area.height {
        for x in 0..=buffer.area.width - text.len() as u16 {
            if text
                .bytes()
                .enumerate()
                .all(|(i, byte)| buffer[(x + i as u16, y)].symbol().as_bytes() == [byte])
            {
                return (x, y);
            }
        }
    }
    panic!("{text:?} was not visible at 30x10");
}

#[test]
fn quit_actions_require_a_click_on_the_same_visible_control() {
    let (mut app, _jobs, _events) = interaction_app();
    let mut terminal = Terminal::new(TestBackend::new(30, 10)).unwrap();
    let release = |app: &mut App, (column, row)| {
        app.handle(Event::Input(crossterm::event::Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })))
        .unwrap();
    };

    key(&mut app, KeyCode::F(10));
    draw(&mut app, &mut terminal);
    let stay = locate(&terminal, "Stay");
    let exit = locate(&terminal, "Y  Exit");
    release(&mut app, exit);
    press(&mut app, stay);
    release(&mut app, exit);
    key(&mut app, KeyCode::Enter);
    assert!(app.modal.is_some() && !app.should_quit);

    press(&mut app, stay);
    release(&mut app, stay);
    assert!(app.modal.is_none() && !app.should_quit);
    key(&mut app, KeyCode::F(10));
    draw(&mut app, &mut terminal);
    press(&mut app, exit);
    app.handle(Event::Input(crossterm::event::Event::Resize(30, 10)))
        .unwrap();
    release(&mut app, exit);
    assert!(!app.should_quit);
    draw(&mut app, &mut terminal);
    press(&mut app, exit);
    release(&mut app, exit);
    assert!(app.should_quit);
}

#[test]
fn compact_cleanup_reviews_the_clicked_row_and_rejects_footer_click_through() {
    let (mut app, jobs, _events) = interaction_app();
    let other = &app.project.workspaces[1].tree;
    app.project.trees = (1..=6)
        .map(|i| {
            let branch = format!("branch-{i}");
            Worktree {
                id: branch.clone(),
                path: other.path.with_file_name(&branch),
                branch,
                ..other.clone()
            }
        })
        .collect();
    let mut terminal = Terminal::new(TestBackend::new(30, 10)).unwrap();
    key(&mut app, KeyCode::F(4));
    key(&mut app, KeyCode::Char('d'));
    key(&mut app, KeyCode::End);
    draw(&mut app, &mut terminal);
    press(&mut app, locate(&terminal, "branch-5"));
    assert!(matches!(&app.modal, Some(Modal::Cleanup(dialog))
            if dialog.step == CleanupStep::Confirm && dialog.tree().unwrap().id == "branch-5"));

    draw(&mut app, &mut terminal);
    locate(&terminal, "Deletes ignored files");
    locate(&terminal, "Git branch is kept");
    press(&mut app, locate(&terminal, "Esc cancel"));
    assert!(
        matches!(&app.modal, Some(Modal::Cleanup(dialog)) if dialog.step == CleanupStep::Browse)
    );

    draw(&mut app, &mut terminal);
    let enter = locate(&terminal, "Enter  Esc back");
    press(&mut app, enter);
    draw(&mut app, &mut terminal);
    let yes = locate(&terminal, "y confirm");
    assert_eq!(enter.1, yes.1);
    assert!((yes.0..yes.0 + "y confirm".len() as u16).contains(&enter.0));
    press(&mut app, enter);
    assert!(
        matches!(&app.modal, Some(Modal::Cleanup(dialog)) if dialog.step == CleanupStep::Confirm)
    );
    app.handle(Event::Input(crossterm::event::Event::Resize(80, 24)))
        .unwrap();
    // Hit the old confirmation outside the double-click guard.
    press(&mut app, (yes.0 + u16::from(yes.0 == enter.0), yes.1));
    assert!(
        matches!(&app.modal, Some(Modal::Cleanup(dialog)) if dialog.step == CleanupStep::Confirm)
    );
    assert!(jobs.try_recv().is_err());
}

#[test]
fn compact_service_stop_keeps_warning_cancel_and_inert_footer_spacing() {
    let (mut app, jobs, _events) = interaction_app();
    let target = crate::overview::Target {
        slot: None,
        workspace: 1,
        session: None,
    };
    let path = app.project.workspaces[1].tree.path.clone();
    app.finish_service_job(
        &path,
        Ok(vec![compose::Service {
            name: "worker".into(),
            ..Default::default()
        }]),
    );
    let browser = crate::overview::Overview::open(&app);
    app.service_action(target, ServiceAction::Stop("worker".into()))
        .unwrap();
    app.remember_overview(&browser);
    let mut terminal = Terminal::new(TestBackend::new(30, 10)).unwrap();
    draw(&mut app, &mut terminal);
    locate(&terminal, "Stops Compose service");
    let yes = locate(&terminal, "y stop");
    let cancel = locate(&terminal, "Esc cancel");
    press(&mut app, (yes.0 + "y stop".len() as u16, yes.1));
    let Some(Modal::StopService(dialog)) = &mut app.modal else {
        panic!("footer spacing activated a button");
    };
    dialog.click = Some((yes.0, yes.1, Instant::now()));
    press(&mut app, yes);
    assert!(matches!(&app.modal, Some(Modal::StopService(_))));
    app.handle(Event::Input(crossterm::event::Event::Resize(80, 24)))
        .unwrap();
    press(&mut app, (yes.0 + 1, yes.1));
    assert!(matches!(&app.modal, Some(Modal::StopService(_))));
    draw(&mut app, &mut terminal);
    press(&mut app, cancel);
    assert!(matches!(&app.modal, Some(Modal::Overview(_))));
    assert!(jobs.try_recv().is_err());
}
