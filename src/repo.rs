//! A repo as the picker shows it, and the groups it sorts repos into.

use std::collections::BTreeMap;

pub struct Repo {
    pub full_name: String,
    pub private: bool,
    pub fork: bool,
    pub archived: bool,
    pub language: Option<String>,
    pub age_days: i64,
    pub cloned: bool,
    pub selected: bool,
}

pub fn build_groups(repos: &[Repo]) -> Vec<(String, Vec<usize>)> {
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

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn repo(full_name: &str, age_days: i64, language: Option<&str>) -> Repo {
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
}
