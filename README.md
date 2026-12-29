# neiker

Terminal picker for GitHub repos, anyone's public ones and your private ones: browse by group, tick the ones you want, clone them all.

Needs only `git`. Without a login it reads GitHub's public API and clones anonymously.

```sh
cargo install --git https://github.com/c0d3h01/neiker
neiker ~/code     # asks for a username, clones into ~/code/<owner>/<repo>; default is the current directory
```

Groups: all, pushed in the last 7 / 30 days, private, forks, archived, each owner/org, each language.

| Key | Action |
|---|---|
| `←` `→` / `A` `D` | go to the groups / repos panel |
| `↑` `↓` / `W` `S` | move up / down (`PgUp` `PgDn` jump by 10) |
| `Space` | tick repo |
| `t` | tick / untick everything listed |
| `u` | add more people: type one or more GitHub usernames or orgs, separated by spaces |
| `l` | log in or switch account (`Tab` in the first username box) |
| `o` | change the folder to clone into (always shown under the repo list) |
| `/` | search the open group (`Enter` or `↑` `↓` go to the results, `Esc` shows everything again) |
| `Enter` | clone ticked repos, after confirming the number, the folder and the method (`m` switches HTTPS / SSH) |
| `q` | quit |

Each person you add gets an `@name` group with their public repos. Ticks are kept when you switch groups or add people, so one `Enter` clones from everyone. Each clone shows a progress bar, with a total underneath; `Esc` stops them. Afterwards you are back in the picker. Repos already in the target directory are marked `cloned` and never touched.

## Logging in

Optional; it adds your private repos and raises GitHub's limit from 60 to 5000 requests an hour.

| Method | `--login` | Needs |
|---|---|---|
| GitHub CLI account (each one is listed) | `gh`, `gh:NAME` | [`gh`](https://cli.github.com), logged in |
| Login saved in git | `git` | a saved login for github.com |
| New login with the browser | | `gh` |
| Paste an access token | `token` (reads `GITHUB_TOKEN`) | a [token](https://github.com/settings/tokens) with the `repo` scope |

Repos are cloned over HTTPS with that login, or with your SSH key (`m` in the confirmation, or `--ssh`). neiker never saves a token; the browser login is kept by `gh`.

## Without the picker

```sh
neiker --list --user octocat --group "Last 7 days"       # print names, one per line
neiker --clone --user octocat --group Ruby --dir ~/code  # clone a whole group, asks first
neiker --clone --user octocat,torvalds --search pedal    # several people
neiker --clone --user octocat --repo Hello-World --yes   # one repo, no question
neiker --clone --login gh --group Private --ssh          # your private repos, with your SSH key
```

These options also work without `--clone`: the picker opens with them applied. `neiker --help` lists everything.

## Limits

Without a login: public repos only, 60 requests an hour per network (one request per 100 repos), and at most the 1000 most recently pushed repos per person. With one: 5000 repos per person. Private repos of an organisation come with your own list, not with `u`.

## Development

Needs Rust 1.88 or newer. With [rustup](https://rustup.rs), `rust-toolchain.toml` picks the stable toolchain with clippy and rustfmt by itself.

Run `make` to list the targets. `make check` runs formatting, lints and tests; `make build` makes the optimised binary; `make run DIR=~/code` starts the picker.
