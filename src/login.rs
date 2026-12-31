//! Ways to act as a GitHub user: logins already on this computer, a new one, or a pasted token.
//! Tokens stay in memory. They are never saved, printed or put on a command line.

use std::{
    env,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    str::FromStr,
};

use serde::Deserialize;

pub struct Login {
    pub name: String,
    pub token: String,
}

#[derive(Clone)]
pub enum Method {
    /// Public repos only.
    Anonymous,
    /// An account of the GitHub CLI, or its active one.
    Gh(Option<String>),
    /// Whatever git itself uses for https://github.com.
    Git,
    /// A new login through the GitHub CLI.
    Browser,
    Token(String),
}

impl Method {
    pub fn label(&self) -> String {
        match self {
            Method::Anonymous => "No login, public repos only".into(),
            Method::Gh(Some(name)) => format!("GitHub CLI account: {name}"),
            Method::Gh(None) => "GitHub CLI account".into(),
            Method::Git => "Login saved in git".into(),
            Method::Browser => "New login with the browser".into(),
            Method::Token(_) => "Paste an access token".into(),
        }
    }

    fn token(&self) -> Result<String, String> {
        let token = match self {
            Method::Gh(name) => {
                let mut gh = Command::new("gh");
                gh.args(["auth", "token", "--hostname", "github.com"]);
                if let Some(name) = name {
                    gh.args(["--user", name]);
                }
                output(&mut gh).ok_or("The GitHub CLI has no such login; try `gh auth login`")?
            }
            Method::Git => git_token().ok_or("git has no saved login for github.com")?,
            Method::Token(token) => token.trim().into(),
            Method::Anonymous | Method::Browser => String::new(),
        };
        if token.is_empty() || !token.chars().all(|c| c.is_ascii_graphic()) {
            return Err("That is not an access token".into());
        }
        Ok(token)
    }
}

/// Values of `--login`.
impl FromStr for Method {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "gh" => Ok(Method::Gh(None)),
            "git" => Ok(Method::Git),
            "token" => env::var("GITHUB_TOKEN")
                .map(Method::Token)
                .map_err(|_| "set the GITHUB_TOKEN environment variable first".into()),
            _ => match text.strip_prefix("gh:") {
                Some(name) if !name.is_empty() => Ok(Method::Gh(Some(name.into()))),
                _ => Err("use gh, gh:NAME, git or token".into()),
            },
        }
    }
}

/// What a command prints, or None when it is missing, fails or prints nothing.
fn output(command: &mut Command) -> Option<String> {
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (output.status.success() && !text.is_empty()).then_some(text)
}

fn git_token() -> Option<String> {
    let mut child = Command::new("git")
        .args(["credential", "fill"])
        // Only what is saved: never a prompt, which would garble the picker.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "true")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child
        .stdin
        .take()?
        .write_all(b"protocol=https\nhost=github.com\n\n")
        .ok()?;
    let output = child.wait_with_output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let password = text
        .lines()
        .find_map(|line| line.strip_prefix("password="))?;
    (!password.is_empty()).then(|| password.into())
}

/// The login methods this computer offers.
pub fn methods() -> Vec<Method> {
    let mut methods = Vec::new();
    let accounts = output(Command::new("gh").args([
        "auth",
        "status",
        "--json",
        "hosts",
        "--jq",
        r#".hosts["github.com"][]?.login"#,
    ]));
    if let Some(accounts) = accounts {
        methods.extend(accounts.lines().map(|name| Method::Gh(Some(name.into()))));
    } else if Method::Gh(None).token().is_ok() {
        // Older versions cannot list accounts.
        methods.push(Method::Gh(None));
    }
    methods.push(Method::Git);
    if output(Command::new("gh").arg("--version")).is_some() {
        methods.push(Method::Browser);
    }
    methods.extend([Method::Token(String::new()), Method::Anonymous]);
    methods
}

/// Lets the GitHub CLI log in. Needs the normal terminal, not the picker's screen.
pub fn browser() -> Result<(), String> {
    let status = Command::new("gh")
        .args(["auth", "login", "--web", "--hostname", "github.com"])
        .args(["--git-protocol", "https", "--skip-ssh-key"])
        .status()
        .map_err(|e| format!("cannot run `gh` ({e})"))?;
    status
        .success()
        .then_some(())
        .ok_or("The browser login was not finished".into())
}

/// Gets the token and asks GitHub whose it is.
pub fn connect(method: &Method) -> Result<Option<Login>, String> {
    #[derive(Deserialize)]
    struct User {
        login: String,
    }
    if matches!(method, Method::Anonymous) {
        return Ok(None);
    }
    let token = method.token()?;
    let user: User = crate::github::api("user", Some(&token))?
        .body_mut()
        .read_json()
        .map_err(|e| format!("unexpected answer ({e})"))?;
    Ok(Some(Login {
        name: user.login,
        token,
    }))
}

/// Who clones: nobody, the owner of a token, or the owner of this computer's SSH key.
#[derive(Clone, Default)]
pub struct Access {
    pub token: Option<String>,
    pub ssh: bool,
}

impl Access {
    pub fn clone_command(&self, name: &str, dir: &Path) -> Command {
        let url = if self.ssh {
            format!("git@github.com:{name}.git")
        } else {
            format!("https://github.com/{name}.git")
        };
        let mut git = Command::new("git");
        // No user setting may switch between HTTPS and SSH behind our back. git applies the
        // longest matching rule, so this one always wins.
        git.args(["-c", &format!("url.{url}.insteadOf={url}")]);
        // Only the chosen login, never another saved one.
        git.args(["-c", "credential.helper="])
            .env("GIT_ASKPASS", "true");
        if self.ssh {
            git.env("GIT_SSH_COMMAND", ssh_command());
        } else if let Some(token) = &self.token {
            // Read from the environment, because other users can see command lines.
            let helper =
                r#"!f() { echo username=x-access-token; echo "password=$NEIKER_TOKEN"; }; f"#;
            git.args([
                "-c",
                &format!("credential.https://github.com.helper={helper}"),
            ]);
            git.env("NEIKER_TOKEN", token);
        }
        git.args(["clone", "--progress", "--", &url])
            .arg(dir.join(name));
        git
    }
}

/// The user's own SSH setup, but failing instead of asking questions behind the picker.
fn ssh_command() -> String {
    let own = env::var("GIT_SSH_COMMAND").ok();
    let own = own.or_else(|| output(Command::new("git").args(["config", "core.sshCommand"])));
    own.unwrap_or_else(|| "ssh".into()) + " -oBatchMode=yes"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(access: &Access) -> String {
        let command = access.clone_command("me/a", Path::new("/x"));
        command
            .get_args()
            .map(|arg| arg.to_string_lossy() + "\n")
            .collect()
    }

    #[test]
    fn token_reaches_git_only_through_the_environment() {
        let access = Access {
            token: Some("secret".into()),
            ssh: false,
        };
        assert!(!args(&access).contains("secret"));
        let command = access.clone_command("me/a", Path::new("/x"));
        assert!(
            command
                .get_envs()
                .any(|(_, value)| value == Some("secret".as_ref()))
        );
        assert!(!args(&Access::default()).contains("NEIKER_TOKEN"));
    }

    #[test]
    fn ssh_uses_the_key_and_not_the_token() {
        let access = Access {
            token: Some("secret".into()),
            ssh: true,
        };
        assert!(args(&access).contains("\ngit@github.com:me/a.git\n"));
        let command = access.clone_command("me/a", Path::new("/x"));
        assert!(command.get_envs().all(|(name, _)| name != "NEIKER_TOKEN"));
    }

    #[test]
    fn login_option_values() {
        assert!(matches!("gh".parse(), Ok(Method::Gh(None))));
        assert!(matches!("gh:ann".parse(), Ok(Method::Gh(Some(name))) if name == "ann"));
        assert!(matches!("git".parse(), Ok(Method::Git)));
        assert!("gh:".parse::<Method>().is_err());
        assert!("ghp_abc".parse::<Method>().is_err());
    }
}
