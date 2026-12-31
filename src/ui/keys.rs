//! What each key does, in every box and panel.

use std::path::Path;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{Action, App};
use crate::{github::parse_users, login::Method, parse_dir};

impl App {
    fn on_users_key(&mut self, code: KeyCode) -> Action {
        let input = self.users.get_or_insert_default();
        match code {
            KeyCode::Enter => {
                let users = parse_users(input);
                self.users = None;
                match users {
                    Ok(users) if users.is_empty() => self.ask_users_if_empty(),
                    Ok(users) => return Action::Load(users),
                    Err(e) => self.notice = Some(("Not loaded", e)),
                }
            }
            KeyCode::Tab => return Action::ChooseLogin,
            KeyCode::Esc if self.repos.is_empty() => return Action::Quit,
            KeyCode::Esc => self.users = None,
            _ => edit(input, code),
        }
        Action::Continue
    }

    fn on_menu_key(&mut self, code: KeyCode) -> Action {
        let Some((methods, state)) = &mut self.menu else {
            return Action::Continue;
        };
        let row = state.selected().unwrap_or(0);
        match code {
            KeyCode::Up | KeyCode::Char('w' | 'W') => state.select(Some(row.saturating_sub(1))),
            KeyCode::Down | KeyCode::Char('s' | 'S') => {
                state.select(Some((row + 1).min(methods.len() - 1)));
            }
            KeyCode::Enter => {
                let method = methods.swap_remove(row);
                self.menu = None;
                if let Method::Token(_) = method {
                    self.token = Some(String::new());
                } else {
                    return Action::LogIn(method);
                }
            }
            KeyCode::Esc | KeyCode::Char('q' | 'Q') => self.menu = None,
            _ => {}
        }
        Action::Continue
    }

    fn on_token_key(&mut self, code: KeyCode) -> Action {
        let input = self.token.get_or_insert_default();
        match code {
            KeyCode::Enter => {
                let token = std::mem::take(input);
                self.token = None;
                return Action::LogIn(Method::Token(token));
            }
            KeyCode::Esc => self.token = None,
            _ => edit(input, code),
        }
        Action::Continue
    }

    fn on_folder_key(&mut self, code: KeyCode) {
        let input = self.folder.get_or_insert_default();
        match code {
            KeyCode::Enter => {
                match parse_dir(Path::new(input.trim())) {
                    Ok(dir) => {
                        self.dir = dir;
                        self.mark_cloned();
                        self.confirming &= self.repos.iter().any(|r| r.selected);
                    }
                    Err(e) => self.notice = Some(("Folder not changed", e)),
                }
                self.folder = None;
            }
            KeyCode::Esc => self.folder = None,
            _ => edit(input, code),
        }
    }

    /// Handles a key in the search box. Returns false when the key closed the box
    /// and should still do its normal job.
    fn on_search_key(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::Char(c) => self.query.push(c),
            KeyCode::Backspace => {
                self.query.pop();
            }
            KeyCode::Esc => {
                self.searching = false;
                self.clear_search();
                self.in_groups = self.visible().is_empty();
                return true;
            }
            _ => {
                self.searching = false;
                if self.visible().is_empty() {
                    let text = format!("Nothing in this group matches \"{}\"", self.query);
                    self.notice = Some(("No match", text));
                    self.clear_search();
                    self.in_groups = self.visible().is_empty();
                    return true;
                }
                return code == KeyCode::Enter;
            }
        }
        self.row.select_first();
        true
    }

    pub(super) fn on_key(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            // The box that gets the keys, in the order checked below; none while the menu is open.
            let open = (self.token.as_mut())
                .or(self.users.as_mut())
                .or(self.folder.as_mut());
            if let (KeyCode::Char('u'), Some(input), None) = (key.code, open, &self.menu) {
                input.clear();
            }
            return if key.code == KeyCode::Char('c') {
                Action::Quit
            } else {
                Action::Continue
            };
        }
        // Closing a notice must not also trigger the key, or Enter would start cloning.
        if self.notice.take().is_some() {
            self.ask_users_if_empty();
            return Action::Continue;
        }
        if self.menu.is_some() {
            return self.on_menu_key(key.code);
        }
        if self.token.is_some() {
            return self.on_token_key(key.code);
        }
        if self.users.is_some() {
            return self.on_users_key(key.code);
        }
        if self.folder.is_some() {
            self.on_folder_key(key.code);
            return Action::Continue;
        }
        if self.confirming {
            match key.code {
                KeyCode::Enter | KeyCode::Char('y' | 'Y') => return Action::Clone,
                KeyCode::Char('o' | 'O') => self.edit_folder(),
                KeyCode::Char('m' | 'M') => self.ssh = !self.ssh,
                KeyCode::Esc | KeyCode::Char('n' | 'N' | 'q' | 'Q') => self.confirming = false,
                _ => {}
            }
            return Action::Continue;
        }
        if self.searching && self.on_search_key(key.code) {
            return Action::Continue;
        }
        // Caps Lock must not disable the letter keys.
        let code = match key.code {
            KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
            code => code,
        };
        match code {
            KeyCode::Char('q') => return Action::Quit,
            KeyCode::Esc => self.clear_search(),
            KeyCode::Enter if self.repos.iter().any(|r| r.selected) => self.confirming = true,
            KeyCode::Char('o') => self.edit_folder(),
            KeyCode::Enter => {
                let text = "Move to a repo and press Space to tick it, then Enter to clone.";
                self.notice = Some(("Nothing ticked", text.into()));
            }
            KeyCode::Char('/') => {
                self.searching = true;
                self.in_groups = false;
                self.query.clear();
                self.row.select_first();
            }
            KeyCode::Char('u') => self.users = Some(String::new()),
            KeyCode::Char('l') => return Action::ChooseLogin,
            KeyCode::Up | KeyCode::Char('w') => self.move_by(-1),
            KeyCode::Down | KeyCode::Char('s') => self.move_by(1),
            KeyCode::PageUp => self.move_by(-10),
            KeyCode::PageDown => self.move_by(10),
            KeyCode::Left | KeyCode::Char('a') => self.in_groups = true,
            KeyCode::Right | KeyCode::Char('d') => self.in_groups = self.visible().is_empty(),
            KeyCode::Char(' ') if !self.in_groups => {
                if let Some(i) = self.current() {
                    let repo = &mut self.repos[i];
                    repo.selected = !repo.selected && !repo.cloned;
                    if repo.cloned {
                        let text = format!("{} is already in the target folder.", repo.full_name);
                        self.notice = Some(("Already cloned", text));
                    }
                }
            }
            KeyCode::Char('t') => {
                let open = |&i: &usize| !self.repos[i].cloned && !self.repos[i].selected;
                self.tick_visible(self.visible().iter().any(open));
            }
            _ => {}
        }
        Action::Continue
    }
}

/// Typing and Backspace in a text box.
fn edit(input: &mut String, code: KeyCode) {
    match code {
        KeyCode::Backspace => {
            input.pop();
        }
        KeyCode::Char(c) => input.push(c),
        _ => {}
    }
}
