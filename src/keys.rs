use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::io::{self, Write};

pub const HELP: &str = "Crit shortcuts
  F12                    Toggle Crit shortcuts / pane keys (persistent)
  Ctrl+Shift+N (⌘N in Ghostty)  New session here with the default program
  Ctrl+Shift+T (⌘T in Ghostty)  New tab (type a project or path, ←/→ program)
  In New tab             Tab opens GitHub, Shift+Tab opens GitLab
  Ctrl+Shift+Q            Close tab: Yes / Yes, delete worktree / No
  Ctrl+Tab / Ctrl+Shift+Right  Next session (wraps into the next open project)
  Ctrl+Shift+Tab / Ctrl+Shift+Left  Previous session
  Ctrl+D                 Sent to the pane: quits OMP / OpenCode, EOF in a shell
  Ctrl+Shift+W            Close focused session
  Ctrl+Shift+[ / ]        Previous / next session or split pane
  Ctrl+Shift+1..9 / 0     Focus session 1..10
  Ctrl+Shift+,            Split with a shell side by side
  Ctrl+Shift+.            Split with a shell top and bottom
  Ctrl+Shift+L            Cycle full / vertical / horizontal layout
  Ctrl+Shift+B (⌘B in Ghostty)  Show / hide the sidebar of every open chat
  F1                     Ask Crit in natural language when OMP is enabled
  F1 then /setting       Edit the agents for this profile (also: crit settings)
  Ctrl+Shift+F            Find in pane: Enter next, Shift+Enter previous, Esc close
  Ctrl+Shift+P            Search manual controls, then Up/Down and Enter
  F2                     Offload a chat between paired devices
  F2 then s              Toggle Auto-sync for the local project on this device
  F6                     Zoom the focused split or tiled pane, or restore the layout
  Alt+Shift+arrows       Pan a linked application screen that exceeds this pane
  Palette: Tile open panes  Arrange this project’s running terminals; select again to restore
  F10                    Exit Crit (confirmation required)
  F10 then d             Leave everything running and close this view
  F10 then m             Hand off eligible chats before quitting
  F10 then u             Restart on a newer build once ↑ Update shows

Independent sessions in a workspace have tabs labeled with their agent or pane name.
Paired terminals share a tab. Click a tab to return to that view.
A single pane fills the terminal below the tabs. Split panes show their names.
The ⋯ menu opens commands, and + opens a new tab.
The sidebar lists every open chat by device and project in place of the tabs. » at the top
left shows it and « hides it, in windows at least 80 columns wide. Click a chat
to open it, + beside a project to start a session there, and “by
project” to group by what needs you instead. “◆ 1 needs you” opens the next chat waiting
for an answer. A waiting chat shows what it asks when its program reports that.
Below a project's chats are its checkouts that have no tab: click one to open it. 🗑 at the
end of a linked worktree's row removes that checkout once you confirm, and first tells what
uncommitted files or commits on no branch would go with it. The branch is kept.
A worktree whose folder is gone is forgotten by itself when nothing is lost with it.
One that holds a commit on no branch, is locked, or has a tab open stays, as “missing”.
Crit has no form that makes a worktree: ask your agent for one, or ask Crit with F1.
Drag the sidebar's edge to resize it.
When a shell or agent ends, or Ctrl+Shift+W closes a pane, only that instance ends:
a split's other pane goes full width, and the last tab closes Crit.
An agent that ends within a second of starting, even successfully, stays open
for inspection, unless you quit it with Ctrl+C or Ctrl+D. To try again, choose
New agent / shell session in the command palette.
Close-tab choices use Up/Down and Enter; No is selected by default. Esc cancels.
Yes closes only the focused instance and keeps its siblings and checkout.
On a live linked tab, Ctrl+Shift+Q and Ctrl+Shift+W ask to end the chat on its host.
Quitting the viewing window or losing the connection leaves the hosted chat running.
Deletion closes all instances of that checkout and requires a clean, unlocked,
non-main worktree with no active or blocked check runtime using it; the branch stays.
Ordinary folders stay.
Deletion shows progress or a persistent refusal; Enter goes back and Esc dismisses.
Branch labels follow external Git switches and renames without restarting sessions.
A split opens a shell in the same folder, including outside Git, whatever
the focused pane runs. No branch or checkout is created. Closing a split session
leaves its peer at full width.
F2 lists all reported jobs. Left/Right filters by device. Up/Down selects a job.
Enter sends a local chat or brings a remote chat here. Esc closes the picker.
Press s or click Auto-sync in each local copy to sync over the paired connection.
The switch follows the local project's main Git checkout or plain folder.
Choosing another job or device in F2 leaves that target unchanged.
On Linux, one check environment serves each Git project during a check turn.
Opening a checkout does not start Docker. Agents request and release exclusive turns;
The command palette offers Request / Release / Rebuild check environment, Check status and Check logs.
Preview follows the check owner, not the focused checkout. Blocked means startup or
cleanup needs attention: Check status shows the error. Not requested describes Crit,
not any external Docker stack. Closing a session cancels its turn; exiting cleans owned
checks. Checkouts and data volumes remain, and unrelated Docker stacks are not stopped.
Drag terminal text to select and copy it; Ctrl+Shift+C copies the selection again.
In Ghostty on macOS, Cmd+V pastes. Kitty also supports Ctrl+Shift+V and Shift+Insert.
Middle-click pastes the local desktop clipboard. Over SSH, use native terminal paste.
Ctrl+drag selects even in mouse-aware apps; ordinary clicks still reach those apps.
Click a URL or an underlined labelled link to open it with the desktop URL handler.
Font shortcuts stay with the outer terminal. Ctrl+C, Ctrl+Z, Tab, Escape, and
ordinary typing go to the focused terminal.
Typing or pasting returns a scrolled terminal to its live output.
Wheel scrolls history unless the app captures it; Shift+wheel scrolls Crit history.
Click or drag the right-edge scrollbar; its bottom returns to live output.
Drag a divider to resize split or tiled terminals. Balance resets their proportions.
Drag a dialog's lower-right corner or use Alt+Shift+arrows to resize it.
Esc cancels a pending project open or worktree listing without switching tabs.
Below 30x10, UI input pauses except Esc and F12; enlarge the terminal to resume.
F12 switches routing, not a one-shot prefix. Use crit setup ghostty or crit setup kitty for window-specific shortcuts.
Closing the window leaves everything running when F10 offers d, and crit returns to it.
F10 then y stops live processes; the next launch restores saved workspaces and agent chats.
Closed tabs/sessions stay closed. Use crit --fresh to start a new saved workspace.
In Ask Crit: Enter sends, Esc cancels inference, Ctrl+U clears the input.
Answer follow-up questions in the same box; ordinary terminal input is unchanged.
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Zoom,
    ToggleNative,
    Launcher,
    Palette,
    Find,
    OffloadJobs,
    ToggleSidebar,
    Quit,
    /// Restart on a newer build, offered in the top row once one is ready.
    Update,
    NewSessionHere,
    NewTab,
    CloseWorktree,
    CloseSession,
    NextWorktree,
    PreviousWorktree,
    NextSession,
    PreviousSession,
    SplitVertical,
    SplitHorizontal,
    CycleLayout,
    FocusSession(usize),
}

pub fn action(key: KeyEvent) -> Option<Action> {
    use Action::*;
    use KeyCode::*;
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    if key.modifiers.intersects(
        KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META,
    ) {
        return None;
    }
    match key.code {
        F(12) if key.modifiers.is_empty() => Some(ToggleNative),
        F(1) if key.modifiers.is_empty() => Some(Action::Launcher),
        F(2) if key.modifiers.is_empty() => Some(OffloadJobs),
        F(6) if key.modifiers.is_empty() => Some(Zoom),
        F(10) if key.modifiers.is_empty() => Some(Quit),
        Tab if ctrl && !shift => Some(NextWorktree),
        Tab | BackTab if ctrl && shift => Some(PreviousWorktree),
        Right if ctrl && shift => Some(NextWorktree),
        Left if ctrl && shift => Some(PreviousWorktree),
        Char(c) if ctrl && shift => match c.to_ascii_lowercase() {
            'p' => Some(Palette),
            'f' => Some(Find),
            'n' => Some(NewSessionHere),
            't' => Some(NewTab),
            'q' => Some(CloseWorktree),
            'w' => Some(CloseSession),
            '[' | '{' => Some(PreviousSession),
            ']' | '}' => Some(NextSession),
            ',' | '<' => Some(SplitVertical),
            '.' | '>' => Some(SplitHorizontal),
            'l' => Some(CycleLayout),
            'b' => Some(ToggleSidebar),
            '1'..='9' => Some(FocusSession(c as usize - '1' as usize)),
            '0' => Some(FocusSession(9)),
            _ => None,
        },
        _ => None,
    }
}

pub fn write_key(
    writer: &mut impl Write,
    key: KeyEvent,
    application_cursor: bool,
    kitty_keyboard: bool,
) -> io::Result<()> {
    use KeyCode::*;
    let modifiers = key.modifiers;
    let modifier_number = 1
        + u8::from(modifiers.contains(KeyModifiers::SHIFT))
        + 2 * u8::from(modifiers.contains(KeyModifiers::ALT))
        + 4 * u8::from(modifiers.contains(KeyModifiers::CONTROL))
        + 8 * u8::from(modifiers.contains(KeyModifiers::SUPER))
        + 16 * u8::from(modifiers.contains(KeyModifiers::HYPER))
        + 32 * u8::from(modifiers.contains(KeyModifiers::META));
    let printable =
        matches!(key.code, Char(_)) && modifiers.difference(KeyModifiers::SHIFT).is_empty();
    if kitty_keyboard && !printable && (modifier_number > 1 || key.code == Esc) {
        let code = match key.code {
            Char(c) => Some(if modifiers.contains(KeyModifiers::SHIFT) {
                c.to_ascii_lowercase()
            } else {
                c
            } as u32),
            Enter => Some(13),
            Tab | BackTab => Some(9),
            Esc => Some(27),
            Backspace => Some(127),
            _ => None,
        };
        if let Some(code) = code {
            return write!(writer, "\x1b[{code};{modifier_number}u");
        }
    }
    if modifiers.contains(KeyModifiers::ALT)
        && matches!(key.code, Char(_) | Enter | Backspace | Tab | BackTab | Esc)
    {
        writer.write_all(b"\x1b")?;
    }
    match key.code {
        Char(c) => {
            if modifiers.contains(KeyModifiers::CONTROL) {
                let byte = match c.to_ascii_lowercase() {
                    letter @ 'a'..='z' => letter as u8 - b'a' + 1,
                    '@' | ' ' | '2' => 0,
                    '[' | '3' => 27,
                    '\\' | '4' => 28,
                    ']' | '5' => 29,
                    '^' | '~' | '6' => 30,
                    '_' | '/' | '7' => 31,
                    '?' | '8' => 127,
                    _ => {
                        let mut bytes = [0; 4];
                        return writer.write_all(c.encode_utf8(&mut bytes).as_bytes());
                    }
                };
                writer.write_all(&[byte])
            } else {
                let mut bytes = [0; 4];
                writer.write_all(c.encode_utf8(&mut bytes).as_bytes())
            }
        }
        Enter => writer.write_all(b"\r"),
        Backspace if modifiers.contains(KeyModifiers::CONTROL) => writer.write_all(b"\x08"),
        Backspace => writer.write_all(b"\x7f"),
        Tab if !modifiers.contains(KeyModifiers::SHIFT) => writer.write_all(b"\t"),
        Tab | BackTab => writer.write_all(b"\x1b[Z"),
        Esc => writer.write_all(b"\x1b"),
        Up | Down | Right | Left | Home | End => {
            let suffix = match key.code {
                Up => 'A',
                Down => 'B',
                Right => 'C',
                Left => 'D',
                Home => 'H',
                _ => 'F',
            };
            if modifier_number > 1 {
                write!(writer, "\x1b[1;{modifier_number}{suffix}")
            } else if application_cursor && !kitty_keyboard {
                write!(writer, "\x1bO{suffix}")
            } else {
                write!(writer, "\x1b[{suffix}")
            }
        }
        Insert | Delete | PageUp | PageDown | F(5..=12) => {
            let number = match key.code {
                Insert => 2,
                Delete => 3,
                PageUp => 5,
                PageDown => 6,
                F(5) => 15,
                F(6) => 17,
                F(7) => 18,
                F(8) => 19,
                F(9) => 20,
                F(10) => 21,
                F(11) => 23,
                _ => 24,
            };
            if modifier_number > 1 {
                write!(writer, "\x1b[{number};{modifier_number}~")
            } else {
                write!(writer, "\x1b[{number}~")
            }
        }
        F(3) if kitty_keyboard => {
            if modifier_number > 1 {
                write!(writer, "\x1b[13;{modifier_number}~")
            } else {
                writer.write_all(b"\x1b[13~")
            }
        }
        F(number @ 1..=4) => {
            let suffix = char::from(b'P' + number - 1);
            if modifier_number > 1 {
                write!(writer, "\x1b[1;{modifier_number}{suffix}")
            } else if kitty_keyboard {
                write!(writer, "\x1b[{suffix}")
            } else {
                write!(writer, "\x1bO{suffix}")
            }
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shell_controls_are_not_app_actions() {
        for c in ['c', 'd', 'z', 't', 'q', 'w'] {
            let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
            assert_eq!(action(key), None);
        }
        assert_eq!(
            action(KeyEvent::new(
                KeyCode::Char('T'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            Some(Action::NewTab)
        );
    }
    #[test]
    fn only_unmodified_f2_opens_offload_jobs() {
        assert_eq!(
            action(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE)),
            Some(Action::OffloadJobs)
        );
        for modifiers in [
            KeyModifiers::SHIFT,
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
        ] {
            assert_eq!(action(KeyEvent::new(KeyCode::F(2), modifiers)), None);
        }
    }
    #[test]
    fn f3_and_f4_belong_to_the_pane() {
        for key in [KeyCode::F(3), KeyCode::F(4)] {
            assert_eq!(action(KeyEvent::new(key, KeyModifiers::NONE)), None);
        }
    }
    #[test]
    fn ctrl_d_is_terminal_input() {
        let key = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(action(key), None);
        let mut bytes = Vec::new();
        write_key(&mut bytes, key, false, false).unwrap();
        assert_eq!(bytes, b"\x04");
        bytes.clear();
        write_key(&mut bytes, key, false, true).unwrap();
        assert_eq!(bytes, b"\x1b[100;5u");
    }
    #[test]
    fn modifier_and_unicode_input_survives_terminal_encoding() {
        let mut bytes = Vec::new();
        write_key(
            &mut bytes,
            KeyEvent::new(KeyCode::Char('界'), KeyModifiers::NONE),
            false,
            false,
        )
        .unwrap();
        write_key(
            &mut bytes,
            KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL),
            false,
            false,
        )
        .unwrap();
        write_key(
            &mut bytes,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            false,
            false,
        )
        .unwrap();
        assert_eq!(bytes, "界\x1b[1;5D\x03".as_bytes());
        bytes.clear();
        write_key(
            &mut bytes,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            false,
            true,
        )
        .unwrap();
        assert_eq!(bytes, b"\x1b[13;2u");
    }
    #[test]
    fn shifted_text_stays_utf8_when_keyboard_disambiguation_is_enabled() {
        let mut bytes = Vec::new();
        for (c, modifiers) in [
            ('A', KeyModifiers::SHIFT),
            ('z', KeyModifiers::NONE),
            ('!', KeyModifiers::SHIFT),
            ('?', KeyModifiers::SHIFT),
            ('Ä', KeyModifiers::SHIFT),
            ('界', KeyModifiers::NONE),
        ] {
            write_key(
                &mut bytes,
                KeyEvent::new(KeyCode::Char(c), modifiers),
                false,
                true,
            )
            .unwrap();
        }
        assert_eq!(bytes, "Az!?Ä界".as_bytes());
        bytes.clear();
        write_key(
            &mut bytes,
            KeyEvent::new(
                KeyCode::Char('A'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            false,
            true,
        )
        .unwrap();
        assert_eq!(bytes, b"\x1b[97;6u");
    }
    #[test]
    fn legacy_control_keys_preserve_unmapped_text_and_backspace() {
        let mut bytes = Vec::new();
        for (code, modifiers) in [
            (KeyCode::Char('1'), KeyModifiers::CONTROL),
            (KeyCode::Char('界'), KeyModifiers::CONTROL),
            (
                KeyCode::Char('Ä'),
                KeyModifiers::ALT | KeyModifiers::CONTROL,
            ),
            (KeyCode::Backspace, KeyModifiers::CONTROL),
            (
                KeyCode::Backspace,
                KeyModifiers::ALT | KeyModifiers::CONTROL,
            ),
            (
                KeyCode::Char('C'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            (KeyCode::BackTab, KeyModifiers::ALT | KeyModifiers::SHIFT),
            (KeyCode::Char('/'), KeyModifiers::CONTROL),
            (KeyCode::Char('~'), KeyModifiers::CONTROL),
        ] {
            write_key(&mut bytes, KeyEvent::new(code, modifiers), false, false).unwrap();
        }
        assert_eq!(
            bytes,
            "1界\x1bÄ\x08\x1b\x08\x03\x1b\x1b[Z\x1f\x1e".as_bytes()
        );
    }

    #[test]
    fn disambiguated_function_keys_never_use_ss3_or_cursor_reports() {
        for (code, expected) in [
            (KeyCode::Up, "\x1b[A"),
            (KeyCode::Home, "\x1b[H"),
            (KeyCode::F(1), "\x1b[P"),
            (KeyCode::F(2), "\x1b[Q"),
            (KeyCode::F(3), "\x1b[13~"),
            (KeyCode::F(4), "\x1b[S"),
        ] {
            let mut bytes = Vec::new();
            write_key(
                &mut bytes,
                KeyEvent::new(code, KeyModifiers::NONE),
                true,
                true,
            )
            .unwrap();
            assert_eq!(bytes, expected.as_bytes());
        }
        let mut bytes = Vec::new();
        write_key(
            &mut bytes,
            KeyEvent::new(KeyCode::F(3), KeyModifiers::CONTROL),
            false,
            true,
        )
        .unwrap();
        assert_eq!(bytes, b"\x1b[13;5~");
        bytes.clear();
        write_key(
            &mut bytes,
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            true,
            false,
        )
        .unwrap();
        assert_eq!(bytes, b"\x1bOA");
    }

    #[test]
    fn disambiguated_hyper_and_meta_do_not_turn_into_plain_text() {
        let mut bytes = Vec::new();
        for modifiers in [KeyModifiers::HYPER, KeyModifiers::META] {
            write_key(
                &mut bytes,
                KeyEvent::new(KeyCode::Char('界'), modifiers),
                false,
                true,
            )
            .unwrap();
        }
        assert_eq!(bytes, b"\x1b[30028;17u\x1b[30028;33u");
    }
}
