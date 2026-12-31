//! Runs git clones a few at a time, with progress bars and a way to stop them.

use std::{
    io::{BufReader, IsTerminal, Read, stdout},
    path::Path,
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::Duration,
};

use ratatui::{
    Frame, Terminal, TerminalOptions, Viewport,
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::Line,
    widgets::{Gauge, Widget},
};

use crate::{PARALLEL, login::Access};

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

pub struct Progress<'a> {
    /// What each worker is cloning: name, percent and phase.
    active: Vec<Option<(&'a str, u16, &'static str)>>,
    pub total: usize,
    pub cloned: usize,
    /// Names that failed, with the reason.
    pub failures: Vec<String>,
}

impl Progress<'_> {
    pub fn height(&self) -> u16 {
        self.active.len() as u16 + 1
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect) {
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

    pub fn summary(&self, dir: &Path) -> String {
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
pub fn clone_all<'a>(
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
pub fn clone_in_shell<'a>(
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

#[cfg(test)]
mod tests {
    use std::env;

    use ratatui::backend::TestBackend;

    use super::*;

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
}
