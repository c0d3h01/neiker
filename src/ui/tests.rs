use std::env;

use ratatui::{
    Terminal,
    backend::TestBackend,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    style::Color,
    widgets::ListState,
};

use super::*;
use crate::{github::parse_users, login::Method, repo::tests::repo};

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
