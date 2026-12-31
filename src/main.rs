mod clone;
mod github;
mod login;
mod repo;
mod ui;

use std::{
    env,
    error::Error,
    io::{IsTerminal, Write, stdin, stdout},
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::{ArgGroup, Parser};
use login::Method;
use ratatui::crossterm::style as ansi;

use crate::{
    clone::clone_in_shell,
    github::{cut_off, fetch_repos, fetch_users, parse_users},
    ui::App,
};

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

/// Clones and account loads that run at the same time.
const PARALLEL: usize = 4;

fn plural(count: usize) -> &'static str {
    if count == 1 { "repo" } else { "repos" }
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
    use super::*;

    #[test]
    fn folder_expands_home() {
        let home = env::home_dir().unwrap();
        assert_eq!(parse_dir(Path::new("~/x y")).unwrap(), home.join("x y"));
        assert_eq!(parse_dir(Path::new("/a/~")).unwrap(), Path::new("/a/~"));
        assert!(parse_dir(Path::new("")).is_err());
    }
}
