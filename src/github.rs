//! GitHub's API: repo lists, page by page, for one or several accounts.

use std::{
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Deserialize;

use crate::{PARALLEL, login::Login, repo::Repo};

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

/// Splits typed usernames, rejecting anything that could alter the API path.
pub fn parse_users(input: &str) -> Result<Vec<String>, String> {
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

/// A warning when an account has more repos than are loaded.
pub fn cut_off(user: &str, repos: &[Repo], logged_in: bool) -> Option<String> {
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
pub fn fetch_users(users: &[String], login: Option<&Login>) -> Vec<Result<Vec<Repo>, String>> {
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
pub fn api(path: &str, token: Option<&str>) -> Result<ureq::http::Response<ureq::Body>, String> {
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
pub fn fetch_repos(endpoint: &str, token: Option<&str>) -> Result<Vec<Repo>, String> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn own_name_asks_for_private_repos() {
        assert_eq!(endpoint("Me", Some("me")), "user/repos?affiliation=owner&");
        assert_eq!(endpoint("ann", Some("me")), "users/ann/repos?");
        assert_eq!(endpoint("me", None), "users/me/repos?");
    }
}
