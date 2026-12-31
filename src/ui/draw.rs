//! Drawing the picker and its boxes.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::Line,
    widgets::{Block, BorderType, Clear, List, Padding, Paragraph, Wrap},
};

use super::{App, FINISHED, LOADING};
use crate::{login::Method, plural, repo::Repo};

/// Bar on the entry the keys act on.
const ACTIVE: Style = Style::new()
    .fg(Color::Black)
    .bg(Color::Cyan)
    .add_modifier(Modifier::BOLD);
/// Lighter bar on the open group while the keys act on the repos panel.
const OPEN_GROUP: Style = Style::new().fg(Color::Black).bg(Color::Indexed(152));
const KEY_BAR: Style = Style::new().fg(Color::White).bg(Color::Indexed(236));

impl App {
    pub(super) fn draw(&mut self, frame: &mut Frame) {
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
pub(super) fn popup_frame(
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
