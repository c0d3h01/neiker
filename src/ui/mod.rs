//! The picker: its state, the main loop, and the slow jobs it runs behind a box.

mod draw;
mod keys;
#[cfg(test)]
mod tests;

use std::{collections::HashSet, path::PathBuf, time::Duration};

use ratatui::{
    DefaultTerminal,
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    style::Color,
    widgets::ListState,
};

use crate::{
    clone::clone_all,
    github::{cut_off, fetch_repos, fetch_users},
    login::{self, Access, Login, Method},
    plural,
    repo::{Repo, build_groups},
};
use draw::popup_frame;

enum Action {
    Continue,
    Quit,
    Clone,
    /// Load the repos of these accounts.
    Load(Vec<String>),
    /// Look up the login methods and offer them.
    ChooseLogin,
    LogIn(Method),
}

const LOADING: &str = "Loading";
const FINISHED: &str = "Finished";

pub struct App {
    /// Folder to clone into.
    pub dir: PathBuf,
    pub repos: Vec<Repo>,
    /// Group name and the indices into `repos` it contains.
    pub groups: Vec<(String, Vec<usize>)>,
    group: ListState,
    row: ListState,
    /// Whether the active bar is in the groups panel rather than the repos panel.
    in_groups: bool,
    pub query: String,
    searching: bool,
    /// Usernames being typed, while the box for them is open. With no repos it always is.
    users: Option<String>,
    pub login: Option<Login>,
    /// Whether to clone with the SSH key instead of HTTPS.
    pub ssh: bool,
    /// Login methods to choose from, while that box is open.
    menu: Option<(Vec<Method>, ListState)>,
    /// Access token being typed, while the box for it is open.
    token: Option<String>,
    /// Folder being typed, while the box for it is open.
    folder: Option<String>,
    /// Whether the box asking to confirm the clone is open.
    confirming: bool,
    /// Title and text of a box that stays up until the next key press.
    notice: Option<(&'static str, String)>,
    /// Results of finished clones, printed after the picker closes.
    pub log: Vec<String>,
    pub failed: bool,
}

impl App {
    pub fn new(mut repos: Vec<Repo>, dir: PathBuf) -> Self {
        // A push while pages are loading, or a user named twice, can list a repo twice.
        let mut seen = HashSet::new();
        repos.retain(|r| seen.insert(r.full_name.clone()));
        repos.sort_by_key(|r| r.age_days);
        let mut app = App {
            groups: build_groups(&repos),
            in_groups: repos.is_empty(),
            users: repos.is_empty().then(String::new),
            repos,
            dir,
            group: ListState::default().with_selected(Some(0)),
            row: ListState::default().with_selected(Some(0)),
            query: String::new(),
            searching: false,
            login: None,
            ssh: false,
            menu: None,
            token: None,
            folder: None,
            confirming: false,
            notice: None,
            log: Vec::new(),
            failed: false,
        };
        app.mark_cloned();
        app
    }

    fn mark_cloned(&mut self) {
        for repo in &mut self.repos {
            repo.cloned = self.dir.join(&repo.full_name).exists();
            repo.selected &= !repo.cloned;
        }
    }

    pub fn open_group(&mut self, name: &str) -> bool {
        let group = self
            .groups
            .iter()
            .position(|(g, _)| g.eq_ignore_ascii_case(name));
        self.group.select(Some(group.unwrap_or(0)));
        self.row.select_first();
        group.is_some()
    }

    /// Ticks one repo given as `owner/name` or just `name`, unless it is already cloned.
    pub fn tick(&mut self, name: &str) -> Result<(), String> {
        let matches = |r: &Repo| {
            let short = r.full_name.rsplit('/').next().unwrap_or_default();
            r.full_name.eq_ignore_ascii_case(name) || short.eq_ignore_ascii_case(name)
        };
        let mut found = self.repos.iter_mut().filter(|r| matches(r));
        match (found.next(), found.next()) {
            (Some(repo), None) => {
                repo.selected = !repo.cloned;
                Ok(())
            }
            (Some(_), Some(_)) => Err(format!("{name}: several owners have it, use owner/name")),
            _ => Err(format!("{name}: not among the repos of --user")),
        }
    }

    pub fn tick_visible(&mut self, select: bool) {
        for i in self.visible() {
            self.repos[i].selected = select && !self.repos[i].cloned;
        }
    }

    pub fn ticked(&self) -> Vec<&str> {
        let ticked = self.repos.iter().filter(|r| r.selected);
        ticked.map(|r| r.full_name.as_str()).collect()
    }

    /// Merges in `user`'s repos, keeping every tick, and shows that user's group.
    fn add_repos(&mut self, user: &str, repos: Vec<Repo>) {
        for repo in repos {
            if !self.repos.iter().any(|r| r.full_name == repo.full_name) {
                self.repos.push(repo);
            }
        }
        self.repos.sort_by_key(|r| r.age_days);
        self.mark_cloned();
        self.groups = build_groups(&self.repos);
        self.open_group(&format!("@{user}"));
        self.query.clear();
        self.in_groups = self.visible().is_empty();
    }

    fn load(&mut self, users: &[String]) {
        let mut problems = Vec::new();
        for (user, result) in users.iter().zip(fetch_users(users, self.login.as_ref())) {
            match result {
                Ok(repos) if repos.is_empty() => problems.push(format!("{user}: no repos to show")),
                Ok(repos) => {
                    problems.extend(cut_off(user, &repos, self.login.is_some()));
                    self.add_repos(user, repos);
                }
                Err(e) => problems.push(e),
            }
        }
        self.notice = (!problems.is_empty()).then(|| ("Please note", problems.join("\n")));
    }

    /// Switches the account. Private repos of the previous one go, as the new one may not see them.
    fn set_login(&mut self, login: Option<Login>) {
        self.login = login;
        self.repos.retain(|r| !r.private);
        self.groups = build_groups(&self.repos);
        self.open_group("All");
        self.query.clear();
        self.in_groups = self.repos.is_empty();
    }

    fn log_in(&mut self, method: &Method) -> Result<(), String> {
        let Some(login) = login::connect(method)? else {
            self.set_login(None);
            self.ask_users_if_empty();
            return Ok(());
        };
        let repos = fetch_repos("user/repos?", Some(&login.token))?;
        let name = login.name.clone();
        let warning = cut_off(&name, &repos, true);
        self.set_login(Some(login));
        self.add_repos(&name, repos);
        self.open_group("All");
        self.users = None;
        self.notice = warning.map(|text| ("Please note", text));
        self.ask_users_if_empty();
        Ok(())
    }

    pub fn access(&self) -> Access {
        Access {
            token: self.login.as_ref().map(|login| login.token.clone()),
            ssh: self.ssh,
        }
    }

    pub fn visible(&self) -> Vec<usize> {
        let query = self.query.to_lowercase();
        let (_, members) = &self.groups[self.group.selected().unwrap_or(0)];
        let matches = |&i: &usize| self.repos[i].full_name.to_lowercase().contains(&query);
        members.iter().copied().filter(matches).collect()
    }

    fn current(&self) -> Option<usize> {
        self.visible().get(self.row.selected()?).copied()
    }

    /// Shows the whole group again, with the bar still on the same repo.
    fn clear_search(&mut self) {
        let current = self.current();
        self.query.clear();
        let row = self.visible().iter().position(|&i| Some(i) == current);
        self.row.select(Some(row.unwrap_or(0)));
    }

    /// Moves the bar within its panel, stopping at the first and last entry.
    fn move_by(&mut self, step: isize) {
        let (list, len) = if self.in_groups {
            (&mut self.group, self.groups.len())
        } else {
            let len = self.visible().len();
            (&mut self.row, len)
        };
        let old = list.selected().unwrap_or(0);
        let new = old.saturating_add_signed(step).min(len.saturating_sub(1));
        list.select(Some(new));
        if self.in_groups && new != old {
            // A search left over from another group could hide everything in this one.
            self.query.clear();
            self.row.select_first();
        }
    }

    fn ask_users_if_empty(&mut self) {
        if self.repos.is_empty() {
            self.users = Some(String::new());
        }
    }

    fn edit_folder(&mut self) {
        self.folder = Some(self.dir.display().to_string());
    }

    /// Clones the ticked repos, showing progress where the confirmation was.
    fn clone_ticked(&mut self, terminal: &mut DefaultTerminal) -> std::io::Result<()> {
        self.confirming = false;
        let names: Vec<String> = self.ticked().into_iter().map(Into::into).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let dir = self.dir.clone();
        let mut going = true;
        let progress = clone_all(&names, &dir, &self.access(), |progress, _| {
            terminal.draw(|frame| {
                self.draw(frame);
                let title = format!("Cloning {} {}", progress.total, plural(progress.total));
                let hint = if going { "Esc stop" } else { "stopping..." };
                let area = popup_frame(frame, &title, hint, Color::Cyan, 80, progress.height());
                progress.draw(frame, area);
            })?;
            while event::poll(Duration::ZERO)? {
                if let Event::Key(key) = event::read()? {
                    let ctrl_c = key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL);
                    going &= !(ctrl_c || key.code == KeyCode::Esc);
                }
            }
            Ok(going)
        })?;
        self.mark_cloned();
        let mut report = vec![progress.summary(&dir)];
        self.failed |= !progress.failures.is_empty();
        let title = if progress.cloned == progress.total {
            FINISHED
        } else {
            "Not all cloned"
        };
        report.extend(progress.failures);
        self.notice = Some((title, report.join("\n")));
        self.log.extend(report);
        Ok(())
    }

    /// Does slow `work` behind a "Loading" box.
    fn wait(
        &mut self,
        terminal: &mut DefaultTerminal,
        text: &str,
        work: impl FnOnce(&mut Self),
    ) -> std::io::Result<()> {
        self.notice = Some((LOADING, text.into()));
        terminal.draw(|frame| self.draw(frame))?;
        self.notice = None;
        work(self);
        // Drop keys pressed while waiting: a stray Enter would start cloning.
        while event::poll(Duration::ZERO)? {
            event::read()?;
        }
        Ok(())
    }

    /// Runs until the user quits.
    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> std::io::Result<()> {
        loop {
            terminal.draw(|frame| self.draw(frame))?;
            if let Event::Key(key) = event::read()?
                && key.kind != KeyEventKind::Release
            {
                match self.on_key(key) {
                    Action::Continue => {}
                    Action::Quit => return Ok(()),
                    Action::Clone => self.clone_ticked(terminal)?,
                    Action::Load(users) => {
                        self.wait(terminal, &users.join(", "), |app| app.load(&users))?;
                    }
                    Action::ChooseLogin => {
                        self.wait(terminal, "Looking for logins on this computer", |app| {
                            app.menu = Some((
                                login::methods(),
                                ListState::default().with_selected(Some(0)),
                            ));
                        })?;
                    }
                    Action::LogIn(mut method) => {
                        if let Method::Browser = method {
                            ratatui::restore();
                            let result = login::browser();
                            *terminal = ratatui::try_init()?;
                            if let Err(e) = result {
                                self.notice = Some(("Not logged in", e));
                                continue;
                            }
                            method = Method::Gh(None);
                        }
                        self.wait(terminal, "Your repos", |app| {
                            if let Err(e) = app.log_in(&method) {
                                app.notice = Some(("Not logged in", e));
                            }
                        })?;
                    }
                }
            }
        }
    }
}
