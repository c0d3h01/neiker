mod login;

use std::{
    collections::{BTreeMap, HashSet},
    env,
    error::Error,
    io::{BufReader, IsTerminal, Read, Write, stdin, stdout},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use clap::{ArgGroup, Parser};
use login::{Access, Login, Method};
use ratatui::{
    DefaultTerminal, Frame, Terminal, TerminalOptions, Viewport,
    backend::CrosstermBackend,
    crossterm::{
        event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
        style as ansi,
    },
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::Line,
    widgets::{Block, BorderType, Clear, Gauge, List, ListState, Padding, Paragraph, Widget, Wrap},
};
use serde::Deserialize;

/// Pick GitHub repos, anyone's public ones or your private ones, and clone them into DIR/<owner>/<repo>.
///
/// Asks for a GitHub username and opens a picker, unless options say otherwise.
/// Needs only `git`; logging in is optional and adds your private repos.
#[derive(Parser)]
#[command(version, group(ArgGroup::new("source").multiple(true)))]
struct Cli {
    /// Folder to clone into [default: current directory]
    #[arg(value_name = "DIR")]
    target: Option<PathBuf>,
    /// Same as DIR
    #[arg(long, value_name = "DIR", conflicts_with = "target")]
    dir: Option<PathBuf>,
    /// Load the repos of these users or orgs (repeat or separate by commas)
    #[arg(long, value_name = "NAME", group = "source")]
    user: Vec<String>,
    /// Log in, and load your own repos unless --user is given: gh or gh:NAME (GitHub CLI account),
    /// git (login saved in git), token (from the GITHUB_TOKEN environment variable)
    #[arg(long, value_name = "METHOD", group = "source")]
    login: Option<Method>,
    /// Clone with your SSH key instead of HTTPS
    #[arg(long)]
    ssh: bool,
    /// Only this group, as named in the picker: "Last 7 days", Private, Forks, @owner, Rust...
    #[arg(long, value_name = "GROUP", requires = "source")]
    group: Option<String>,
    /// Only repos with this text in their name (needs --user or --login)
    #[arg(
        long,
        value_name = "TEXT",
        default_value = "",
        hide_default_value = true
    )]
    search: String,
    /// Tick this repo, as owner/name or name (repeatable); with --clone, clone only these
    #[arg(
        long,
        value_name = "REPO",
        requires = "source",
        conflicts_with = "list"
    )]
    repo: Vec<String>,
    /// Print the matching repos and exit
    #[arg(long, requires = "source", conflicts_with = "clone")]
    list: bool,
    /// Clone all matching repos without opening the picker
    #[arg(long, requires = "source")]
    clone: bool,
    /// Do not ask for confirmation
    #[arg(long, requires = "clone")]
    yes: bool,
}

const PARALLEL: usize = 4;
/// Pages of 100 repos to load per account: GitHub allows 60 requests an hour, or 5000 with a login.
fn max_pages(logged_in: bool) -> usize {
    if logged_in { 50 } else { 10 }
}

/// A repo as the GitHub API sends it.
#[derive(Deserialize)]
struct ApiRepo {
    full_name: String,
    private: bool,
    fork: bool,
    archived: bool,
    language: Option<String>,
    pushed_at: Option<String>,
    created_at: String,
}

struct Repo {
    full_name: String,
    private: bool,
    fork: bool,
    archived: bool,
    language: Option<String>,
    age_days: i64,
    cloned: bool,
    selected: bool,
}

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

fn build_groups(repos: &[Repo]) -> Vec<(String, Vec<usize>)> {
    let pick = |name: &str, keep: fn(&Repo) -> bool| {
        let members = (0..repos.len()).filter(|&i| keep(&repos[i])).collect();
        (name.to_string(), members)
    };
    let mut groups = vec![
        pick("All", |_| true),
        pick("Last 7 days", |r| r.age_days < 7),
        pick("Last 30 days", |r| r.age_days < 30),
        pick("Private", |r| r.private),
        pick("Forks", |r| r.fork),
        pick("Archived", |r| r.archived),
    ];
    let (mut owners, mut languages) = (BTreeMap::new(), BTreeMap::new());
    for (i, repo) in repos.iter().enumerate() {
        let owner = repo.full_name.split('/').next().unwrap_or_default();
        let owner: &mut Vec<_> = owners.entry(format!("@{owner}")).or_default();
        owner.push(i);
        if let Some(language) = &repo.language {
            let language: &mut Vec<_> = languages.entry(language.clone()).or_default();
            language.push(i);
        }
    }
    groups.extend(owners);
    groups.extend(languages);
    groups.retain(|(name, members)| name == "All" || !members.is_empty());
    groups
}

/// Bar on the entry the keys act on.
const ACTIVE: Style = Style::new()
    .fg(Color::Black)
    .bg(Color::Cyan)
    .add_modifier(Modifier::BOLD);
/// Lighter bar on the open group while the keys act on the repos panel.
const OPEN_GROUP: Style = Style::new().fg(Color::Black).bg(Color::Indexed(152));
const KEY_BAR: Style = Style::new().fg(Color::White).bg(Color::Indexed(236));
const LOADING: &str = "Loading";
const FINISHED: &str = "Finished";

struct App {
    /// Folder to clone into.
    dir: PathBuf,
    repos: Vec<Repo>,
    /// Group name and the indices into `repos` it contains.
    groups: Vec<(String, Vec<usize>)>,
    group: ListState,
    row: ListState,
    /// Whether the active bar is in the groups panel rather than the repos panel.
    in_groups: bool,
    query: String,
    searching: bool,
    /// Usernames being typed, while the box for them is open. With no repos it always is.
    users: Option<String>,
    login: Option<Login>,
    /// Whether to clone with the SSH key instead of HTTPS.
    ssh: bool,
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
    log: Vec<String>,
    failed: bool,
}

impl App {
    fn new(mut repos: Vec<Repo>, dir: PathBuf) -> Self {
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

    fn open_group(&mut self, name: &str) -> bool {
        let group = self
            .groups
            .iter()
            .position(|(g, _)| g.eq_ignore_ascii_case(name));
        self.group.select(Some(group.unwrap_or(0)));
        self.row.select_first();
        group.is_some()
    }

    /// Ticks one repo given as `owner/name` or just `name`, unless it is already cloned.
    fn tick(&mut self, name: &str) -> Result<(), String> {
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

    fn tick_visible(&mut self, select: bool) {
        for i in self.visible() {
            self.repos[i].selected = select && !self.repos[i].cloned;
        }
    }

    fn ticked(&self) -> Vec<&str> {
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

    fn access(&self) -> Access {
        Access {
            token: self.login.as_ref().map(|login| login.token.clone()),
            ssh: self.ssh,
        }
    }

    fn visible(&self) -> Vec<usize> {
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

    fn edit_folder(&mut self) {
        self.folder = Some(self.dir.display().to_string());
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

    fn on_key(&mut self, key: KeyEvent) -> Action {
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

    fn draw(&mut self, frame: &mut Frame) {
        let [main, footer] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(frame.area());
        let [left, right] =
            Layout::horizontal([Constraint::Length(28), Constraint::Min(0)]).areas(main);
        let panel = |title: String, active: bool| {
            let color = if active { Color::Cyan } else { Color::DarkGray };
            Block::bordered()
                .border_style(color)
                .title(title.fg(color).bold())
        };

        let account = match &self.login {
            Some(login) => Line::from(vec![
                " as ".into(),
                tail(&login.name, 12).green().bold(),
                " (l) ".dark_gray(),
            ]),
            None => Line::from(vec![" No login".into(), " (l logs in) ".dark_gray()]),
        };
        let groups = self.groups.iter().map(|(name, members)| {
            let color = if name.starts_with('@') {
                Color::Magenta
            } else {
                Color::Reset
            };
            Line::from(vec![
                name.clone().fg(color),
                format!(" ({})", members.len()).dark_gray(),
            ])
        });
        let groups = List::new(groups)
            .block(panel(" Groups ".into(), self.in_groups).title_bottom(account))
            .highlight_style(if self.in_groups { ACTIVE } else { OPEN_GROUP });
        frame.render_stateful_widget(groups, left, &mut self.group);

        let rows = self.visible();
        let group = self.groups[self.group.selected().unwrap_or(0)].0.clone();
        let mut title = format!(" {group} ({}) ", rows.len());
        if !self.query.is_empty() {
            title += &format!("/{} (Esc shows all) ", self.query);
        }
        let hint = " (o changes) ";
        let room = (right.width as usize).saturating_sub(hint.len() + " Clone into ".len() + 2);
        let location = Line::from(vec![
            " Clone into ".into(),
            tail(&self.dir.display().to_string(), room).green().bold(),
            hint.dark_gray(),
        ]);
        let repos = List::new(rows.iter().map(|&i| repo_line(&self.repos[i])))
            .block(panel(title, !self.in_groups).title_bottom(location))
            .highlight_style(if self.in_groups { Style::new() } else { ACTIVE });
        frame.render_stateful_widget(repos, right, &mut self.row);

        let count = self.repos.iter().filter(|r| r.selected).count();
        let mut bar = vec![format!("{count} ticked ").green().bold()];
        for (key, action) in [
            ("WASD", "move"),
            ("Space", "tick"),
            ("t", "all"),
            ("/", "search"),
            ("u", "users"),
            ("Enter", "clone"),
            ("q", "quit"),
        ] {
            bar.extend([
                format!(" {key}").yellow().bold(),
                format!(" {action} ").into(),
            ]);
        }
        frame.render_widget(Paragraph::new(Line::from(bar)).style(KEY_BAR), footer);

        if let Some((title, text)) = &self.notice {
            let (color, hint) = match *title {
                LOADING => (Color::Blue, "please wait"),
                FINISHED => (Color::Green, "press any key to go on"),
                _ => (Color::Red, "press any key"),
            };
            popup(frame, title, text, hint, color);
        } else if let Some((methods, state)) = &mut self.menu {
            let hint = "↑↓ move · Enter choose · Esc back";
            let height = methods.len() as u16;
            let area = popup_frame(frame, "Log in", hint, Color::Green, POPUP_WIDTH, height);
            let list = List::new(methods.iter().map(Method::label)).highlight_style(ACTIVE);
            frame.render_stateful_widget(list, area, state);
        } else if let Some(input) = &self.token {
            let hidden = typed(&"•".repeat(input.chars().count()));
            let text = format!(
                "{hidden}\n\nMake one at github.com/settings/tokens (scope: repo).\nIt is used for this run only and never saved."
            );
            popup(
                frame,
                "Paste an access token",
                &text,
                "Enter log in · Esc cancel",
                Color::Green,
            );
        } else if let Some(input) = &self.users {
            let (title, hint) = if self.repos.is_empty() {
                (
                    "Enter a GitHub username",
                    "spaces between names · Enter load · Tab log in · Esc quit",
                )
            } else {
                (
                    "Add GitHub usernames",
                    "space between names · Enter load · Esc cancel",
                )
            };
            popup(frame, title, &typed(input), hint, Color::Green);
        } else if let Some(input) = &self.folder {
            let hint = "Ctrl+U empties · Enter use · Esc cancel";
            popup(
                frame,
                "Clone into folder",
                &typed(input),
                hint,
                Color::Green,
            );
        } else if self.confirming {
            let title = format!("Clone {count} {}?", plural(count));
            let with = match (&self.login, self.ssh) {
                (_, true) => "your SSH key".into(),
                (Some(login), _) => format!("HTTPS, logged in as {}", login.name),
                (None, _) => "HTTPS, no login".into(),
            };
            let text = format!("Into {}/<owner>/<repo>\nWith {with}", self.dir.display());
            let hint = "Enter clone · o folder · m HTTPS/SSH · Esc back";
            popup(frame, &title, &text, hint, Color::Green);
        } else if self.searching {
            let title = format!("Search in {group}: {} found", rows.len());
            popup(
                frame,
                &title,
                &typed(&self.query),
                "Enter or ↑↓ go to results · Esc cancel",
                Color::Yellow,
            );
        }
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
    fn run(&mut self, terminal: &mut DefaultTerminal) -> std::io::Result<()> {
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

fn repo_line(r: &Repo) -> Line<'_> {
    let age = match r.age_days {
        ..1 => "today".to_string(),
        days => format!("{days}d ago"),
    };
    let mark = if r.selected {
        "[x] ".green().bold()
    } else {
        "[ ] ".dark_gray()
    };
    let name = r.full_name.as_str();
    let name = if r.selected {
        name.green().bold()
    } else {
        name.into()
    };
    let mut line = vec![mark, name, format!("  {age}").dark_gray()];
    let mut tag = |text: &str, color| line.push(format!(" · {text}").fg(color));
    if let Some(language) = &r.language {
        tag(language, Color::Blue);
    }
    for (show, text, color) in [
        (r.private, "private", Color::Yellow),
        (r.fork, "fork", Color::Magenta),
        (r.archived, "archived", Color::Red),
        (r.cloned, "cloned", Color::Green),
    ] {
        if show {
            tag(text, color);
        }
    }
    let line = Line::from(line);
    if r.cloned { line.dim() } else { line }
}

const POPUP_WIDTH: u16 = 64;

/// The last `max` characters, marked when something was cut.
fn tail(text: &str, max: usize) -> String {
    let len = text.chars().count();
    if len <= max {
        return text.into();
    }
    let kept = text.chars().skip(len - max.saturating_sub(1));
    std::iter::once('…').chain(kept).collect()
}

/// Typed text with a cursor, which stays in sight when the text outgrows the box.
fn typed(input: &str) -> String {
    tail(input, POPUP_WIDTH as usize - 8) + "█"
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "repo" } else { "repos" }
}

fn popup(frame: &mut Frame, title: &str, text: &str, hint: &str, color: Color) {
    let width = POPUP_WIDTH.min(frame.area().width);
    let inner = width.saturating_sub(4).max(1) as usize;
    // Word wrap can need one more line than the character count suggests.
    let lines = |line: &str| match line.chars().count() {
        n if n <= inner => 1,
        n => n / inner + 2,
    };
    let height = text.lines().map(lines).sum::<usize>() as u16;
    let area = popup_frame(frame, title, hint, color, POPUP_WIDTH, height);
    frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), area);
}

/// Draws an empty box in the centre and returns the area inside it.
fn popup_frame(
    frame: &mut Frame,
    title: &str,
    hint: &str,
    color: Color,
    width: u16,
    height: u16,
) -> Rect {
    let area = frame
        .area()
        .centered(Constraint::Length(width), Constraint::Length(height + 2));
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(color)
        .padding(Padding::horizontal(1))
        .title(format!(" {title} ").fg(color).bold())
        .title_bottom(Line::from(format!(" {hint} ")).right_aligned());
    let inside = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    inside
}

/// Splits typed usernames, rejecting anything that could alter the API path.
fn parse_users(input: &str) -> Result<Vec<String>, String> {
    input
        .split([' ', ','])
        .map(|name| name.trim_start_matches('@'))
        .filter(|name| !name.is_empty())
        .map(|name| {
            let valid = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
            if name.chars().all(valid) {
                Ok(name.to_string())
            } else {
                Err(format!("{name}: not a GitHub username"))
            }
        })
        .collect()
}

/// Makes the folder absolute. `~` is expanded here because the shell leaves it in `--dir=~/x`.
fn parse_dir(dir: &Path) -> Result<PathBuf, String> {
    let expanded = match (dir.strip_prefix("~"), env::home_dir()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => dir.to_path_buf(),
    };
    let dir = std::path::absolute(&expanded).map_err(|e| format!("{}: {e}", dir.display()))?;
    if dir.exists() && !dir.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    Ok(dir)
}

/// A warning when an account has more repos than are loaded.
fn cut_off(user: &str, repos: &[Repo], logged_in: bool) -> Option<String> {
    let max = max_pages(logged_in) * 100;
    (repos.len() >= max)
        .then(|| format!("{user}: only the {max} most recently pushed repos are loaded"))
}

/// Where to list `user`'s repos. GitHub lists private repos only when asked for "my" repos,
/// not by name.
fn endpoint(user: &str, login: Option<&str>) -> String {
    match login {
        Some(login) if login.eq_ignore_ascii_case(user) => "user/repos?affiliation=owner&".into(),
        _ => format!("users/{user}/repos?"),
    }
}

/// Fetches several accounts at a time; results are in the order of `users`.
fn fetch_users(users: &[String], login: Option<&Login>) -> Vec<Result<Vec<Repo>, String>> {
    let fetch = |user: &String| {
        let path = endpoint(user, login.map(|login| login.name.as_str()));
        let token = login.map(|login| login.token.as_str());
        fetch_repos(&path, token).map_err(|e| format!("{user}: {e}"))
    };
    let mut results = Vec::new();
    for batch in users.chunks(PARALLEL) {
        thread::scope(|scope| {
            let jobs: Vec<_> = batch
                .iter()
                .map(|user| scope.spawn(move || fetch(user)))
                .collect();
            results.extend(
                jobs.into_iter()
                    .map(|job| job.join().expect("fetch thread panicked")),
            );
        });
    }
    results
}

/// Days since 1970-01-01 of a GitHub timestamp such as "2024-08-21T15:25:42Z".
fn days_since_epoch(timestamp: &str) -> Option<i64> {
    let mut parts = timestamp
        .get(..10)?
        .splitn(3, '-')
        .map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    // Counting years from March puts the leap day last.
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let leap_days = year / 4 - year / 100 + year / 400;
    Some(year * 365 + leap_days + (month * 153 + 2) / 5 + day - 719_469)
}

fn seconds_since_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64)
}

/// Asks GitHub's API, logged in when there is a token.
fn api(path: &str, token: Option<&str>) -> Result<ureq::http::Response<ureq::Body>, String> {
    let mut request = ureq::get(format!("https://api.github.com/{path}"))
        .config()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .header("User-Agent", "neiker")
        .header("Accept", "application/vnd.github+json");
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let response = request
        .call()
        .map_err(|e| format!("cannot reach GitHub ({e})"))?;
    let header = |name| {
        response
            .headers()
            .get(name)?
            .to_str()
            .ok()?
            .parse::<i64>()
            .ok()
    };
    match response.status().as_u16() {
        200 => Ok(response),
        401 => Err("GitHub does not accept this login; it may have expired".into()),
        404 => Err("no such user".into()),
        403 | 429 if header("x-ratelimit-remaining") == Some(0) => {
            let wait = header("x-ratelimit-reset").unwrap_or(0) - seconds_since_epoch();
            let minutes = wait.max(0) / 60 + 1;
            let advice = if token.is_none() { "log in or " } else { "" };
            Err(format!(
                "GitHub's hourly limit is used up, {advice}try again in {minutes} min"
            ))
        }
        status => Err(format!("GitHub answered with error {status}")),
    }
}

/// Lists all repos of an API endpoint, which must end in `?` or `&`.
fn fetch_repos(endpoint: &str, token: Option<&str>) -> Result<Vec<Repo>, String> {
    let today = seconds_since_epoch() / 86400;
    let mut repos = Vec::new();
    for page in 1..=max_pages(token.is_some()) {
        let mut response = api(
            &format!("{endpoint}per_page=100&sort=pushed&page={page}"),
            token,
        )?;
        let batch: Vec<ApiRepo> = response
            .body_mut()
            .read_json()
            .map_err(|e| format!("unexpected answer ({e})"))?;
        let last = batch.len() < 100;
        repos.extend(batch.into_iter().map(|repo| {
            let pushed = repo.pushed_at.as_ref().unwrap_or(&repo.created_at);
            Repo {
                age_days: today - days_since_epoch(pushed).unwrap_or(0),
                full_name: repo.full_name,
                private: repo.private,
                fork: repo.fork,
                archived: repo.archived,
                language: repo.language,
                cloned: false,
                selected: false,
            }
        }));
        if last {
            break;
        }
    }
    Ok(repos)
}

/// How far a clone is, from one line of git's progress output: percent and phase.
fn parse_progress(line: &str) -> Option<(u16, &'static str)> {
    let (name, rest) = line.split_once(':')?;
    let (start, share, phase) = match name {
        "Receiving objects" => (0, 80, "downloading"),
        "Resolving deltas" => (80, 15, "unpacking"),
        "Updating files" => (95, 5, "writing files"),
        _ => return None,
    };
    let percent: u16 = rest.trim_start().split_once('%')?.0.parse().ok()?;
    // git can still be writing files without any output.
    let phase = if percent == 100 && name != "Receiving objects" {
        "finishing"
    } else {
        phase
    };
    Some((start + percent.min(100) * share / 100, phase))
}

/// Process ids of the running clones, or None once the user stopped them.
type Running = Mutex<Option<Vec<u32>>>;

/// Stops every clone and keeps new ones from starting.
fn stop(running: &Running) {
    for pid in running.lock().unwrap().take().unwrap_or_default() {
        // A plain `kill` lets git delete the half-finished folder; Rust's own is too abrupt for that.
        let mut command = if cfg!(windows) {
            let mut command = Command::new("taskkill");
            command.args(["/F", "/T", "/PID"]);
            command
        } else {
            Command::new("kill")
        };
        let quiet = command
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // It fails only when the clone has just ended by itself.
        let _ = quiet.status();
    }
}

fn clone_repo(
    name: &str,
    dir: &Path,
    access: &Access,
    running: &Running,
    on_progress: impl Fn(u16, &'static str),
) -> Result<(), String> {
    let mut command = access.clone_command(name, dir);
    command
        // Output is captured, so a credential prompt would hang unseen: fail instead.
        .env("GIT_TERMINAL_PROMPT", "0")
        // Translated progress lines could not be parsed.
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // An abrupt kill (taskkill /F on Windows) leaves git no time to delete its half folder.
    // shortcut: a folder someone else makes between this check and git's start is deleted on
    // failure too; fine for one person at a terminal.
    let target = dir.join(name);
    let fresh = !target.exists();
    let mut child = {
        // Held while starting, so a stop cannot slip in between and miss this clone.
        let mut running = running.lock().unwrap();
        let pids = running.as_mut().ok_or("stopped")?;
        let child = command
            .spawn()
            .map_err(|e| format!("cannot run `git` ({e}); install it from https://git-scm.com"))?;
        pids.push(child.id());
        child
    };
    let mut errors = String::new();
    let mut line = Vec::new();
    // git ends progress lines with \r and all others with \n.
    for byte in BufReader::new(child.stderr.take().expect("stderr is piped")).bytes() {
        let byte = byte.map_err(|e| e.to_string())?;
        line.push(byte);
        if byte == b'\r' || byte == b'\n' {
            let text = String::from_utf8_lossy(&line);
            if let Some((percent, phase)) = parse_progress(&text) {
                on_progress(percent, phase);
            } else if byte == b'\n' {
                errors += &text;
            }
            line.clear();
        }
    }
    errors += &String::from_utf8_lossy(&line);
    // Before `wait`, after which the system may give the id to another program.
    if let Some(pids) = running.lock().unwrap().as_mut() {
        pids.retain(|&pid| pid != child.id());
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if status.success() {
        return Ok(());
    }
    if fresh {
        // Nothing to do when git removed it already.
        let _ = std::fs::remove_dir_all(&target);
    }
    Err(errors.trim().to_string())
}

enum Update {
    Progress(u16, &'static str),
    Done(Result<(), String>),
}

struct Progress<'a> {
    /// What each worker is cloning: name, percent and phase.
    active: Vec<Option<(&'a str, u16, &'static str)>>,
    total: usize,
    cloned: usize,
    /// Names that failed, with the reason.
    failures: Vec<String>,
}

impl Progress<'_> {
    fn height(&self) -> u16 {
        self.active.len() as u16 + 1
    }

    fn draw(&self, frame: &mut Frame, area: Rect) {
        let rows = Layout::vertical(vec![Constraint::Length(1); self.active.len() + 1]).split(area);
        let mut bar = |row: usize, name: &str, percent: u16, label: String, color| {
            let [left, right] =
                Layout::horizontal([Constraint::Percentage(45), Constraint::Min(0)])
                    .areas(rows[row]);
            frame.render_widget(name.fg(color), left);
            let gauge = Gauge::default()
                .gauge_style(Style::new().fg(color).bg(Color::Indexed(236)))
                .percent(percent.min(100))
                .label(label);
            frame.render_widget(gauge, right);
        };
        let done = self.cloned + self.failures.len();
        let mut sum = done * 100;
        for (row, clone) in self.active.iter().enumerate() {
            if let Some((name, percent, phase)) = clone {
                sum += *percent as usize;
                bar(
                    row,
                    name,
                    *percent,
                    format!("{percent}% {phase}"),
                    Color::Cyan,
                );
            }
        }
        let percent = (sum / self.total.max(1)) as u16;
        let name = format!("Total: {done} of {} finished", self.total);
        bar(
            self.active.len(),
            &name,
            percent,
            format!("{percent}%"),
            Color::Green,
        );
    }

    fn summary(&self, dir: &Path) -> String {
        let (failed, dir) = (self.failures.len(), dir.display());
        let mut summary = format!("{} cloned into {dir}, {failed} failed", self.cloned);
        let stopped = self.total - self.cloned - failed;
        if stopped > 0 {
            summary += &format!(", {stopped} stopped");
        }
        summary
    }
}

/// Clones every name, a few at a time. `show` is called several times a second, with a line
/// such as "ok" and the name when a clone ends; it returns false to stop everything.
fn clone_all<'a>(
    names: &[&'a str],
    dir: &Path,
    access: &Access,
    mut show: impl FnMut(&Progress, Option<(bool, &str)>) -> std::io::Result<bool>,
) -> std::io::Result<Progress<'a>> {
    let workers = PARALLEL.min(names.len());
    let active = vec![None; workers];
    let mut progress = Progress {
        active,
        total: names.len(),
        cloned: 0,
        failures: Vec::new(),
    };
    let running = Running::new(Some(Vec::new()));
    let next = AtomicUsize::new(0);
    let (sender, updates) = mpsc::channel();
    thread::scope(|scope| -> std::io::Result<()> {
        for worker in 0..workers {
            let (sender, next, running) = (sender.clone(), &next, &running);
            scope.spawn(move || {
                while let Some(&name) = names.get(next.fetch_add(1, Ordering::Relaxed)) {
                    // Sending only fails once the screen is gone, and then nobody is watching.
                    let send = |update| drop(sender.send((worker, name, update)));
                    send(Update::Progress(0, "starting"));
                    let result = clone_repo(name, dir, access, running, |percent, phase| {
                        send(Update::Progress(percent, phase));
                    });
                    send(Update::Done(result));
                }
            });
        }
        drop(sender);
        let mut stopped = false;
        loop {
            let mut ended = None;
            match updates.recv_timeout(Duration::from_millis(50)) {
                Ok((worker, name, Update::Progress(percent, phase))) => {
                    progress.active[worker] = Some((name, percent, phase));
                }
                Ok((worker, name, Update::Done(result))) => {
                    progress.active[worker] = None;
                    ended = (result.is_ok() || !stopped).then_some((result.is_ok(), name));
                    match result {
                        Ok(()) => progress.cloned += 1,
                        Err(_) if stopped => {}
                        Err(e) => progress.failures.push(format!("{name}: {e}")),
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            let shown = show(&progress, ended);
            if !stopped && !matches!(shown, Ok(true)) {
                stopped = true;
                stop(&running);
            }
            shown?;
        }
    })?;
    Ok(progress)
}

/// Clones for `--clone`: bars at the bottom of a terminal, plain lines in scripts and logs.
fn clone_in_shell<'a>(
    names: &[&'a str],
    dir: &Path,
    access: &Access,
) -> std::io::Result<Progress<'a>> {
    let mut terminal = if stdout().is_terminal() {
        let viewport = Viewport::Inline(PARALLEL.min(names.len()) as u16 + 1);
        let backend = CrosstermBackend::new(stdout());
        Some(Terminal::with_options(
            backend,
            TerminalOptions { viewport },
        )?)
    } else {
        None
    };
    let progress = clone_all(names, dir, access, |progress, ended| {
        let status = |ok| if ok { "ok      " } else { "FAILED  " };
        let Some(terminal) = &mut terminal else {
            if let Some((ok, name)) = ended {
                println!("{}{name}", status(ok));
            }
            return Ok(true);
        };
        if let Some((ok, name)) = ended {
            let color = if ok { Color::Green } else { Color::Red };
            let line = Line::from(vec![status(ok).fg(color), name.into()]);
            terminal.insert_before(1, |buffer| line.render(buffer.area, buffer))?;
        }
        terminal.draw(|frame| {
            let area = frame.area();
            progress.draw(frame, area);
            // Keeps the cursor visible, so Ctrl-C does not leave the shell without one.
            frame.set_cursor_position((area.x, area.bottom().saturating_sub(1)));
        })?;
        Ok(true)
    })?;
    if let Some(terminal) = &mut terminal {
        terminal.clear()?;
    }
    Ok(progress)
}

/// Colours a message, but leaves it plain when output goes to a file or script.
fn paint(color: ansi::Color, text: &str) -> String {
    if stdout().is_terminal() {
        ansi::Stylize::with(ansi::style(text), color).to_string()
    } else {
        text.into()
    }
}

/// Asks on the terminal before a `--clone`. Anything but yes, or no input at all, means no.
fn confirm(names: &[&str], dir: &Path) -> std::io::Result<bool> {
    for name in names {
        println!("  {name}");
    }
    print!(
        "Clone {} {} into {}? [y/N] ",
        names.len(),
        plural(names.len()),
        dir.display()
    );
    stdout().flush()?;
    let mut answer = String::new();
    stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

fn run(cli: Cli) -> Result<ExitCode, Box<dyn Error>> {
    let dir = parse_dir(&cli.dir.or(cli.target).unwrap_or(".".into()))?;
    let users = parse_users(&cli.user.join(","))?;
    if users.is_empty() && !cli.user.is_empty() {
        return Err("--user needs a name".into());
    }

    if users.is_empty() && cli.login.is_none() && !cli.search.is_empty() {
        return Err("--search needs --user or --login".into());
    }

    let login = cli.login.as_ref().map_or(Ok(None), login::connect)?;
    let mut repos = Vec::new();
    if login.is_some() || !users.is_empty() {
        eprintln!("{}", paint(ansi::Color::Cyan, "Fetching repos..."));
    }
    let results = match &login {
        Some(login) if users.is_empty() => {
            vec![(
                login.name.as_str(),
                fetch_repos("user/repos?", Some(&login.token)),
            )]
        }
        _ => users
            .iter()
            .map(String::as_str)
            .zip(fetch_users(&users, login.as_ref()))
            .collect(),
    };
    for (user, result) in results {
        let found = result?;
        if let Some(warning) = cut_off(user, &found, login.is_some()) {
            eprintln!("{warning}");
        }
        repos.extend(found);
    }

    let mut app = App::new(repos, dir);
    app.login = login;
    app.ssh = cli.ssh;
    if let Some(group) = &cli.group
        && !app.open_group(group)
    {
        let names: Vec<_> = app.groups.iter().map(|(name, _)| name.as_str()).collect();
        return Err(format!("No group \"{group}\". Groups: {}", names.join(", ")).into());
    }
    app.query = cli.search;
    if !app.query.is_empty() && app.visible().is_empty() {
        return Err(format!("No repo matches \"{}\"", app.query).into());
    }
    for name in &cli.repo {
        app.tick(name)?;
    }

    if cli.list {
        let names: String = app
            .visible()
            .iter()
            .map(|&i| format!("{}\n", app.repos[i].full_name))
            .collect();
        stdout().write_all(names.as_bytes())?;
        return Ok(ExitCode::SUCCESS);
    }
    if cli.clone {
        if cli.repo.is_empty() {
            app.tick_visible(true);
        }
        if app.ticked().is_empty() {
            println!(
                "Nothing to clone: no repos, or all are already in {}",
                app.dir.display()
            );
            return Ok(ExitCode::SUCCESS);
        }
        if !cli.yes && !confirm(&app.ticked(), &app.dir)? {
            println!("Nothing cloned");
            return Ok(ExitCode::FAILURE);
        }
    } else {
        let mut terminal = ratatui::try_init()?;
        let result = app.run(&mut terminal);
        ratatui::restore();
        for line in &app.log {
            println!("{line}");
        }
        result?;
        return Ok(if app.failed {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }

    let names = app.ticked();
    println!(
        "Cloning {} {} into {}",
        names.len(),
        plural(names.len()),
        app.dir.display()
    );
    let progress = clone_in_shell(&names, &app.dir, &app.access())?;
    for failure in &progress.failures {
        eprintln!("{} {failure}", paint(ansi::Color::Red, "FAILED "));
    }
    let summary = progress.summary(&app.dir);
    if progress.failures.is_empty() {
        println!("{}", paint(ansi::Color::Green, &summary));
        Ok(ExitCode::SUCCESS)
    } else {
        println!("{}", paint(ansi::Color::Red, &summary));
        Ok(ExitCode::FAILURE)
    }
}

fn main() -> ExitCode {
    run(Cli::parse()).unwrap_or_else(|e| {
        eprintln!("{e}");
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;

    use super::*;

    fn repo(full_name: &str, age_days: i64, language: Option<&str>) -> Repo {
        Repo {
            full_name: full_name.into(),
            private: false,
            fork: false,
            archived: false,
            language: language.map(Into::into),
            age_days,
            cloned: false,
            selected: false,
        }
    }

    fn app(repos: Vec<Repo>) -> App {
        App::new(repos, "/no/such/folder".into())
    }

    fn press(app: &mut App, keys: &str) {
        for c in keys.chars() {
            let code = match c {
                '\n' => KeyCode::Enter,
                '<' => KeyCode::Left,
                '>' => KeyCode::Right,
                'v' => KeyCode::Down,
                '^' => KeyCode::Up,
                c => KeyCode::Char(c),
            };
            app.on_key(code.into());
        }
    }

    fn selected(app: &App) -> Vec<&str> {
        app.repos
            .iter()
            .filter(|r| r.selected)
            .map(|r| r.full_name.as_str())
            .collect()
    }

    #[test]
    fn groups_by_age_owner_and_language() {
        let repos = [
            repo("me/a", 6, Some("Rust")),
            repo("org/b", 7, None),
            repo("me/c", 30, None),
        ];
        let groups = build_groups(&repos);
        let expected: [(&str, &[usize]); 6] = [
            ("All", &[0, 1, 2]),
            ("Last 7 days", &[0]),
            ("Last 30 days", &[0, 1]),
            ("@me", &[0, 2]),
            ("@org", &[1]),
            ("Rust", &[0]),
        ];
        assert_eq!(
            groups,
            expected.map(|(name, m)| (name.to_string(), m.to_vec()))
        );
    }

    #[test]
    fn select_all_covers_only_listed_uncloned_repos_and_survives_group_switch() {
        let repos = vec![
            repo("me/app", 1, None),
            repo("me/app2", 1, None),
            repo("me/x", 1, None),
        ];
        let mut app = app(repos);
        app.repos[1].cloned = true;
        press(&mut app, "/APP\nt<v");
        assert_eq!(selected(&app), ["me/app"]);
        press(&mut app, "t");
        assert_eq!(selected(&app), ["me/app", "me/x"]);
        press(&mut app, "t");
        assert!(selected(&app).is_empty());
    }

    #[test]
    fn enter_clones_only_when_something_is_ticked_and_no_notice_is_open() {
        let mut app = app(vec![repo("me/a", 1, None)]);
        assert!(matches!(
            app.on_key(KeyCode::Enter.into()),
            Action::Continue
        ));
        assert!(app.notice.is_some());
        press(&mut app, "\n ");
        app.notice = Some(("Not loaded", String::new()));
        assert!(matches!(
            app.on_key(KeyCode::Enter.into()),
            Action::Continue
        ));
        assert!(matches!(
            app.on_key(KeyCode::Enter.into()),
            Action::Continue
        ));
        assert!(app.confirming);
        app.on_key(KeyCode::Esc.into());
        assert!(!app.confirming);
        press(&mut app, "\n");
        assert!(matches!(app.on_key(KeyCode::Enter.into()), Action::Clone));
    }

    #[test]
    fn highlight_moves_between_panels_and_stops_at_the_edges() {
        for keys in ["^vvv<<^vvvvvvvvv>>", "wsssaawsssssssssdd"] {
            let mut app = app(vec![repo("me/a", 1, None), repo("me/b", 90, None)]);
            press(&mut app, &keys[..4]);
            assert_eq!((app.in_groups, app.row.selected()), (false, Some(1)));
            press(&mut app, &keys[4..16]);
            assert_eq!(
                (app.in_groups, app.group.selected()),
                (true, Some(app.groups.len() - 1))
            );
            press(&mut app, &keys[16..]);
            assert_eq!((app.in_groups, app.row.selected()), (false, Some(0)));
        }
    }

    #[test]
    fn bar_cannot_enter_an_empty_repo_list() {
        let mut app = app(vec![]);
        app.users = None;
        press(&mut app, ">");
        assert!(app.in_groups);
    }

    #[test]
    fn search_always_leads_back_to_the_repos() {
        let new = || {
            app(vec![
                repo("me/a1", 1, None),
                repo("me/b", 2, None),
                repo("me/a2", 90, None),
            ])
        };

        // Arrows leave the box and move through the matches.
        let mut app = new();
        press(&mut app, "/ME/A");
        app.on_key(KeyCode::Down.into());
        press(&mut app, " ");
        assert_eq!(selected(&app), ["me/a2"]);
        // Esc shows everything, still on the same repo.
        app.on_key(KeyCode::Esc.into());
        assert_eq!((app.visible().len(), app.row.selected()), (3, Some(2)));

        // No match: a notice, then the full list, from either panel.
        for start in ["", "<"] {
            let mut app = new();
            press(&mut app, start);
            press(&mut app, "/zzz\n");
            assert!(app.notice.is_some());
            press(&mut app, "\n ");
            assert_eq!(selected(&app), ["me/a1"]);
        }

        // Another group is never hidden by an old search.
        let mut app = new();
        press(&mut app, "/a2\n<v>");
        assert!(!app.in_groups);
        assert_eq!(app.visible(), [0, 1]);
    }

    #[test]
    fn open_group_keeps_a_light_bar_and_boxes_are_centred() {
        let mut terminal = Terminal::new(TestBackend::new(90, 21)).unwrap();
        let mut app = app(vec![repo("me/a", 1, None)]);
        let mut bars = |app: &mut App| {
            let frame = terminal.draw(|frame| app.draw(frame)).unwrap();
            let bars = [2, 30].map(|x| frame.buffer[(x, 1)].bg);
            let middle: String = (0..90).map(|x| frame.buffer[(x, 10)].symbol()).collect();
            (bars, middle)
        };
        assert_eq!(bars(&mut app).0, [Color::Indexed(152), Color::Cyan]);
        press(&mut app, "<");
        assert_eq!(bars(&mut app).0, [Color::Cyan, Color::Reset]);
        press(&mut app, "uoctocat");
        assert!(bars(&mut app).1.contains("│ octocat█"));
        app.users = Some("x".repeat(500));
        assert!(bars(&mut app).1.contains("x█"));
    }

    #[test]
    fn typed_usernames_are_split_and_checked() {
        let mut app = app(vec![]);
        press(&mut app, "@ann, bob-1  c_d");
        let Action::Load(users) = app.on_key(KeyCode::Enter.into()) else {
            panic!("expected a load");
        };
        assert_eq!(users, ["ann", "bob-1", "c_d"]);
        for bad in ["../user", "a?b", "a/b"] {
            assert!(parse_users(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn adding_people_keeps_ticks_and_skips_repos_already_listed() {
        let mut app = app(vec![repo("me/a", 5, None)]);
        press(&mut app, " ");
        app.add_repos("ann", vec![repo("Ann/x", 1, None), repo("me/a", 5, None)]);
        assert_eq!(app.repos.len(), 2);
        press(&mut app, " ");
        app.add_repos("bob", vec![repo("bob/y", 9, None)]);
        press(&mut app, " ");
        assert_eq!(selected(&app), ["Ann/x", "me/a", "bob/y"]);
    }

    #[test]
    fn git_progress_lines_become_one_rising_percentage() {
        let parsed = [
            "Receiving objects:   0% (1/1649)\r",
            "Receiving objects:  50% (825/1649), 60.00 MiB | 4.00 MiB/s\r",
            "Resolving deltas: 100% (9/9), done.\n",
            "Updating files: 100% (3/3), done.\n",
        ]
        .map(|line| parse_progress(line).unwrap().0);
        assert_eq!(parsed, [0, 40, 95, 100]);
        assert_eq!(
            parse_progress("Resolving deltas: 100% (9/9), done.\n"),
            Some((95, "finishing"))
        );
        assert_eq!(
            parse_progress("remote: Counting objects:  50% (1/2)\r"),
            None
        );
        assert_eq!(parse_progress("fatal: repository not found\n"), None);
    }

    #[test]
    fn total_bar_counts_finished_and_running_clones() {
        let mut terminal = Terminal::new(TestBackend::new(80, 3)).unwrap();
        let active = vec![Some(("me/a", 50, "downloading")), None];
        let progress = Progress {
            active,
            total: 3,
            cloned: 0,
            failures: vec!["me/x: no".into()],
        };
        let frame = terminal
            .draw(|frame| progress.draw(frame, frame.area()))
            .unwrap();
        let row = |y| {
            (0..80)
                .map(|x| frame.buffer[(x, y)].symbol())
                .collect::<String>()
        };
        assert!(row(0).starts_with("me/a") && row(0).contains("50% downloading"));
        assert!(row(2).starts_with("Total: 1 of 3 finished"));
        // 1 finished and 1 half done, of 3.
        assert!(row(2).contains("50%"));
    }

    #[test]
    fn changing_the_folder_rechecks_what_is_cloned() {
        let here = env::current_dir().unwrap();
        // "src/main.rs" stands in for a repo that already exists in the new folder.
        let mut app = app(vec![repo("src/main.rs", 1, None), repo("me/b", 2, None)]);
        press(&mut app, "t\no");
        app.folder = Some(here.display().to_string());
        press(&mut app, "\n");
        assert_eq!((app.dir.clone(), app.confirming), (here.clone(), true));
        assert_eq!(app.ticked(), ["me/b"]);
        // A file is refused and the folder stays.
        app.edit_folder();
        press(&mut app, "/Cargo.toml\n");
        assert!(app.notice.is_some());
        assert_eq!(app.dir, here);
    }

    #[test]
    fn folder_expands_home() {
        let home = env::home_dir().unwrap();
        assert_eq!(parse_dir(Path::new("~/x y")).unwrap(), home.join("x y"));
        assert_eq!(parse_dir(Path::new("/a/~")).unwrap(), Path::new("/a/~"));
        assert!(parse_dir(Path::new("")).is_err());
    }

    #[test]
    fn repo_option_needs_one_exact_match() {
        let mut app = app(vec![
            repo("me/a", 1, None),
            repo("ann/a", 1, None),
            repo("me/ab", 1, None),
        ]);
        assert!(app.tick("a").is_err());
        assert!(app.tick("zzz").is_err());
        app.tick("ME/a").unwrap();
        app.tick("ab").unwrap();
        assert_eq!(app.ticked(), ["me/a", "me/ab"]);
    }

    #[test]
    fn username_box_stays_open_until_there_are_repos() {
        let mut app = app(vec![]);
        press(&mut app, "\n");
        assert_eq!(app.users.as_deref(), Some(""));
        press(&mut app, "a/b\n");
        assert!(app.notice.is_some());
        press(&mut app, "\n");
        assert_eq!(app.users.as_deref(), Some(""));
        assert!(matches!(app.on_key(KeyCode::Esc.into()), Action::Quit));

        app.users = None;
        app.add_repos("ann", vec![repo("ann/x", 1, None)]);
        press(&mut app, "u");
        assert!(matches!(app.on_key(KeyCode::Esc.into()), Action::Continue));
        assert_eq!(app.users, None);
    }

    #[test]
    fn timestamps_become_days() {
        for (timestamp, days) in [
            ("1970-01-01T00:00:00Z", 0),
            ("2000-02-29T23:59:59Z", 11016),
            ("2000-03-01T00:00:00Z", 11017),
            ("2024-12-31T00:00:00Z", 20088),
            ("2025-01-01T00:00:00Z", 20089),
        ] {
            assert_eq!(days_since_epoch(timestamp), Some(days), "{timestamp}");
        }
        assert_eq!(days_since_epoch("soon"), None);
    }

    #[test]
    fn nothing_starts_after_a_stop() {
        let running = Running::new(Some(Vec::new()));
        stop(&running);
        let result = clone_repo(
            "me/a",
            Path::new("/no/such/folder"),
            &Access::default(),
            &running,
            |_, _| {},
        );
        assert_eq!(result, Err("stopped".into()));
    }

    #[test]
    fn failed_clone_never_deletes_a_folder_that_was_there() {
        let dir = env::temp_dir().join(format!("neiker-test-{}", std::process::id()));
        let keep = dir.join("me/a/keep.txt");
        std::fs::create_dir_all(keep.parent().unwrap()).unwrap();
        std::fs::write(&keep, "mine").unwrap();
        // git refuses a non-empty folder before it goes online.
        let running = Running::new(Some(Vec::new()));
        let result = clone_repo("me/a", &dir, &Access::default(), &running, |_, _| {});
        let kept = keep.exists();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(result.unwrap_err().contains("already exists"));
        assert!(kept);
    }

    #[test]
    fn own_name_asks_for_private_repos() {
        assert_eq!(endpoint("Me", Some("me")), "user/repos?affiliation=owner&");
        assert_eq!(endpoint("ann", Some("me")), "users/ann/repos?");
        assert_eq!(endpoint("me", None), "users/me/repos?");
    }

    #[test]
    fn ctrl_u_empties_every_box() {
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        let mut app = app(vec![repo("me/a", 1, None)]);
        for open in [
            |app: &mut App| app.users = Some(String::new()),
            |app: &mut App| app.token = Some(String::new()),
            |app: &mut App| app.edit_folder(),
        ] {
            open(&mut app);
            press(&mut app, "ab");
            app.on_key(KeyCode::Backspace.into());
            app.on_key(ctrl_u);
            let input = app.token.take().or(app.users.take()).or(app.folder.take());
            assert_eq!(input.as_deref(), Some(""));
        }
    }

    #[test]
    fn switching_account_drops_private_repos_of_the_old_one() {
        let mut secret = repo("me/secret", 1, None);
        secret.private = true;
        let mut app = app(vec![secret, repo("ann/x", 2, None)]);
        press(&mut app, "t");
        app.set_login(None);
        assert_eq!(app.ticked(), ["ann/x"]);
        assert!(
            app.groups
                .iter()
                .all(|(name, _)| name != "Private" && name != "@me")
        );
    }

    #[test]
    fn login_boxes_open_from_both_places_and_hide_the_token() {
        let mut app = app(vec![]);
        assert!(matches!(
            app.on_key(KeyCode::Tab.into()),
            Action::ChooseLogin
        ));
        let methods = vec![Method::Git, Method::Token(String::new())];
        app.menu = Some((methods, ListState::default().with_selected(Some(0))));
        press(&mut app, "ssss\n");
        press(&mut app, "hunter2");
        let mut terminal = Terminal::new(TestBackend::new(90, 21)).unwrap();
        let screen = terminal
            .draw(|frame| app.draw(frame))
            .unwrap()
            .buffer
            .clone();
        let screen: String = screen.content.iter().map(|cell| cell.symbol()).collect();
        assert!(screen.contains("•••••••█") && !screen.contains("hunter2"));
        let action = app.on_key(KeyCode::Enter.into());
        assert!(matches!(action, Action::LogIn(Method::Token(token)) if token == "hunter2"));

        app.users = None;
        assert!(matches!(
            app.on_key(KeyCode::Char('l').into()),
            Action::ChooseLogin
        ));
    }
}
