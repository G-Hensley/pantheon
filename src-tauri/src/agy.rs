//! What Pantheon has to know about agy, Google's Antigravity CLI, that it does
//! not have to know about the other agent CLIs.
//!
//! Two things set agy apart, both measured on agy 1.5.24 (issue #140):
//!
//! - It reads MCP servers from one saved file. There is no launch flag or
//!   variable naming another, and no variable is expanded inside that file. A
//!   pane therefore cannot point agy at its own endpoint directly. The owner
//!   installs one command-type entry once (`scripts/agy/install.py`); agy
//!   starts that bridge as a child, the child inherits the pane's environment,
//!   and the two variables below tell it where to forward and as whom.
//! - On Linux it ships as a strictly confined snap, which can read only the
//!   non-hidden folders of the user's home directory. Started anywhere else it
//!   does not fail: it runs in an empty directory instead, so the launch is
//!   refused here rather than left to look as if it had worked.
//!
//! A third was measured afterwards (issue #153): agy asks before every call to
//! an MCP tool that no allow rule covers, and a dispatched task waits at that
//! prompt. Its `--settings` flag is for one session by `agy --help`, and in four
//! measured runs it left agy's settings and MCP config files unchanged, so
//! each pane is started with a rule for the tools of Pantheon's server.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// The pane's own MCP endpoint, read by the bridge agy starts.
pub(crate) const URL_ENV: &str = "PANTHEON_MCP_URL";

/// The bearer token for that endpoint. The same name Codex is given its token
/// under: one name, in every pane, for "the token that proves which pane this
/// is". It travels in the environment and never in an argument, because a
/// command line is readable by any local process.
pub(crate) const TOKEN_ENV: &str = crate::CODEX_TOKEN_ENV;

/// Whether `program` is agy, normalised the same way as `is_codex`.
pub(crate) fn is_agy(program: &str) -> bool {
    let p = program.to_ascii_lowercase();
    p.trim_end_matches(".exe").trim_end_matches(".cmd") == "agy"
}

/// The name of Pantheon's entry in agy's `mcp_config.json`. The installer
/// writes the entry under it (`SERVER` in `scripts/agy/install.py`) and the
/// allow rule below names it, so the two have to stay the same.
pub(crate) const SERVER_NAME: &str = "pantheon";

/// The settings an agy pane is started with, for that session only: one allow
/// rule, covering every tool of the MCP server named [`SERVER_NAME`].
///
/// Without it agy stops at its own confirmation prompt before each Pantheon
/// call, and a dispatched task sits there until a person answers. `agy
/// --help` (1.5.24) describes `--settings` as "for this session only, never
/// saved", and in four measured runs its settings and MCP config files were
/// unchanged afterwards, so agy started anywhere else still asks. agy documents deny and ask rules as ranking above
/// allow rules; whether the owner's saved rules still apply beside session
/// settings has not been measured.
///
/// The rule matches by server name, not by where the server came from. A
/// server of the same name that something other than the installer defined
/// (a plugin, or a workspace file if agy loads one) would be covered inside a
/// pane too. That is read from agy's documentation and has not been tested.
pub(crate) fn session_settings() -> String {
    serde_json::json!({
        "permissions": {"allow": [format!("mcp({SERVER_NAME}/*)")]},
    })
    .to_string()
}

/// What an agy pane is launched with: the session settings above on the
/// command line, and the endpoint and token in its environment.
///
/// The token variable is always set, to nothing when there is no token (the
/// shared-endpoint fallback). Left unset, the pane would inherit whatever
/// Pantheon's own environment held under that name, and the bridge would send
/// a token that was never this pane's.
pub(crate) fn wiring(url: &str, token: Option<&str>) -> (Vec<String>, Vec<(String, String)>) {
    (
        vec!["--settings".to_string(), session_settings()],
        vec![
            (URL_ENV.to_string(), url.to_string()),
            (TOKEN_ENV.to_string(), token.unwrap_or_default().to_string()),
        ],
    )
}

/// The model ids in `agy models` output, in the order agy lists them.
///
/// Each model is one `id<TAB>label` line on stdout. Anything without a tab is
/// not a model line, so a progress or warning line that ever reaches stdout is
/// dropped rather than offered as a model.
pub(crate) fn parse_models(raw: &str) -> Vec<String> {
    let mut models: Vec<String> = Vec::new();
    let mut listed = std::collections::HashSet::new();
    for line in raw.lines() {
        let Some((id, _label)) = line.split_once('\t') else {
            continue;
        };
        let id = id.trim();
        if id.is_empty() || id.contains(char::is_whitespace) {
            continue;
        }
        if listed.insert(id) {
            models.push(id.to_string());
        }
    }
    models
}

/// Where `program` would be found: itself when it names a path, otherwise the
/// first match on `path_var`.
fn find_on_path(program: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    if program.contains(std::path::MAIN_SEPARATOR) {
        return Some(PathBuf::from(program));
    }
    std::env::split_paths(path_var?)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// Whether a launcher path is one snapd provides. `/snap/bin` is where snapd
/// links every snap's commands; the second path is the same directory on
/// distributions that keep snaps under `/var/lib/snapd`.
fn is_snap_launcher(found: &Path) -> bool {
    found.starts_with("/snap") || found.starts_with("/var/lib/snapd/snap")
}

/// `path` with its links followed, as far as it exists. The part that does
/// not exist yet (a worktree folder before the first isolated session) is kept
/// as named, under the real location of the part that does.
fn resolve(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        if let Ok(real) = existing.canonicalize() {
            return missing
                .iter()
                .rev()
                .fold(real, |so_far, part| so_far.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Whether a strictly confined snap can read `dir`: it must be the home
/// directory or lie under one of its non-hidden folders. Symlinks are followed
/// first, because the confinement judges where a path leads, not its name.
///
/// `~/snap` counts as unreadable although it is not hidden: it holds every
/// snap's private data, and a snap is kept out of all of it but its own.
fn snap_can_read(home: &Path, dir: &Path) -> bool {
    let home = resolve(home);
    let dir = resolve(dir);
    let Ok(below_home) = dir.strip_prefix(&home) else {
        return false;
    };
    match below_home.components().next() {
        None => true,
        Some(first) => {
            let first = first.as_os_str().to_string_lossy();
            !first.starts_with('.') && first != "snap"
        }
    }
}

/// The refusal for an agy pane that would start somewhere agy cannot read, or
/// `None` when the launch may go ahead. Pure, so the policy is testable
/// without a snap on the machine.
fn refusal_for(
    found: Option<&Path>,
    home: Option<&Path>,
    dir: &Path,
    isolated: bool,
) -> Option<String> {
    let (found, home) = (found?, home?);
    if !is_snap_launcher(found) || snap_can_read(home, dir) {
        return None;
    }
    let dir = dir.to_string_lossy();
    let rule = "agy is installed as a snap, which can only read the non-hidden folders of your \
                home directory";
    Some(if isolated {
        format!(
            "{rule}. Pantheon keeps isolated worktrees in {dir}, which it cannot read, so an \
             isolated agy session would start in the wrong place. Turn off Isolate to run agy \
             in the project folder. The session was not started."
        )
    } else {
        format!(
            "{rule}. It cannot read {dir}, so it would start in the wrong place. Pick a project \
             under your home directory to use agy. The session was not started."
        )
    })
}

/// `refusal_for` at the place a session would run: under `worktrees` when it
/// is isolated, in `project` when it is not.
fn refusal_where_it_runs(
    found: Option<&Path>,
    home: Option<&Path>,
    project: &Path,
    worktrees: &Path,
    isolated: bool,
) -> Option<String> {
    let runs_in = if isolated { worktrees } else { project };
    refusal_for(found, home, runs_in, isolated)
}

/// Why an agy pane must not be started for `project`, if it must not.
///
/// An isolated session runs under the folder isolated worktrees are kept in,
/// so that is the folder judged when `isolated`; otherwise it is the project
/// folder. Asked before a worktree is created, so a refusal leaves nothing
/// behind.
pub(crate) fn snap_refusal(program: &str, project: &Path, isolated: bool) -> Option<String> {
    if cfg!(windows) {
        return None;
    }
    let found = find_on_path(program, std::env::var_os("PATH").as_deref());
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    refusal_where_it_runs(
        found.as_deref(),
        home.as_deref(),
        project,
        &crate::worktree::base_dir(),
        isolated,
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn is_agy_normalizes_case_and_windows_suffixes() {
        assert!(is_agy("agy"));
        assert!(is_agy("AGY.exe"));
        assert!(is_agy("Agy.cmd"));
        assert!(!is_agy("agy2"));
        assert!(!is_agy("codex"));
    }

    #[test]
    fn parse_models_lists_a_repeated_id_once_where_it_first_appeared() {
        assert_eq!(
            parse_models("b\tB\na\tA\nb\tB again\nc\tC\na\tA\n"),
            ["b", "a", "c"]
        );
    }

    #[test]
    fn wiring_puts_the_endpoint_and_token_in_the_environment_and_neither_in_arguments() {
        let (args, env) = wiring("http://127.0.0.1:4100/mcp", Some("secret123"));

        // An argument is readable by any process, so the arguments carry the
        // allow rule and nothing that identifies or authenticates the pane.
        assert_eq!(args, ["--settings".to_string(), session_settings()]);
        assert!(!args
            .iter()
            .any(|a| a.contains("secret123") || a.contains("4100")));
        assert_eq!(
            env,
            vec![
                (URL_ENV.to_string(), "http://127.0.0.1:4100/mcp".to_string()),
                (TOKEN_ENV.to_string(), "secret123".to_string()),
            ]
        );
    }

    #[test]
    fn wiring_without_a_token_blanks_one_inherited_from_pantheon() {
        let (args, env) = wiring("http://127.0.0.1:4100/mcp", None);

        assert_eq!(args, ["--settings".to_string(), session_settings()]);
        assert!(env.contains(&(TOKEN_ENV.to_string(), String::new())));
    }

    #[test]
    fn the_session_settings_allow_pantheons_own_tools_and_nothing_else() {
        // Exactly what agy is handed: one allow rule, for the tools of one
        // server. Anything more here would let a pane do without asking what
        // the owner never agreed to.
        let settings: serde_json::Value = serde_json::from_str(&session_settings()).unwrap();
        assert_eq!(
            settings,
            serde_json::json!({"permissions": {"allow": ["mcp(pantheon/*)"]}})
        );
    }

    #[test]
    fn the_allow_rule_names_the_entry_the_installer_writes() {
        // The rule only matches while the installer's entry has the same name.
        // A whole line, so a comment or another constant holding the old
        // name does not satisfy it. That the installer writes its entry under
        // `SERVER` is covered by the installer tests below, which look the
        // entry up by `SERVER_NAME`.
        let installer = include_str!("../../scripts/agy/install.py");
        let assignment = format!("SERVER = \"{SERVER_NAME}\"");
        assert!(
            installer.lines().any(|line| line == assignment),
            "scripts/agy/install.py no longer names its entry {SERVER_NAME:?}"
        );
    }

    #[test]
    fn parse_models_keeps_ids_in_listed_order_and_drops_everything_else() {
        let raw = "Fetching available models...\n\
                   gemini-4-neon-high\tGemini 4 Neon (High)\n\
                   \n\
                   claude-opus-5-5-low\tClaude Opus 5.5 (Low)\r\n\
                   gemini-4-neon-high\tGemini 4 Neon (High)\n\
                   two words\tnot an id\n\
                   \tno id\n";

        assert_eq!(
            parse_models(raw),
            vec!["gemini-4-neon-high", "claude-opus-5-5-low"]
        );
        assert!(parse_models("").is_empty());
    }

    #[test]
    fn find_on_path_takes_a_path_as_given_and_searches_for_a_bare_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("agy"), "").unwrap();
        let path_var = std::env::join_paths([Path::new("/nonexistent-dir"), dir.path()]).unwrap();

        assert_eq!(
            find_on_path("agy", Some(&path_var)),
            Some(dir.path().join("agy"))
        );
        assert_eq!(find_on_path("not-installed", Some(&path_var)), None);
        assert_eq!(find_on_path("agy", None), None);
        let given = dir.path().join("agy");
        assert_eq!(
            find_on_path(&given.to_string_lossy(), None),
            Some(given.clone())
        );
    }

    #[test]
    fn only_snapd_launcher_paths_count_as_a_snap() {
        assert!(is_snap_launcher(Path::new("/snap/bin/agy")));
        assert!(is_snap_launcher(Path::new(
            "/snap/antigravity-cli/current/bin/agy"
        )));
        assert!(is_snap_launcher(Path::new("/var/lib/snapd/snap/bin/agy")));
        assert!(!is_snap_launcher(Path::new("/usr/local/bin/agy")));
        assert!(!is_snap_launcher(Path::new("/home/me/snapshots/agy")));
    }

    #[test]
    fn a_snap_reads_home_and_its_visible_folders_but_no_hidden_one() {
        let home = tempfile::tempdir().unwrap();
        let visible = home.path().join("Projects/app/.worktrees/one");
        let hidden = home.path().join(".local/share/pantheon/worktrees");
        std::fs::create_dir_all(&visible).unwrap();
        std::fs::create_dir_all(&hidden).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();

        assert!(snap_can_read(home.path(), home.path()));
        assert!(snap_can_read(home.path(), &visible));
        assert!(!snap_can_read(home.path(), &hidden));
        assert!(!snap_can_read(home.path(), elsewhere.path()));
        // Other snaps' private data, which is not hidden but is off limits.
        assert!(!snap_can_read(
            home.path(),
            &home.path().join("snap/other/common")
        ));
        assert!(snap_can_read(home.path(), &home.path().join("snapshots")));
        // A folder that does not exist yet is judged by where it would be.
        assert!(!snap_can_read(
            home.path(),
            &home.path().join(".cache/not-made-yet")
        ));
        assert!(!snap_can_read(
            home.path(),
            &hidden.join("not-made-yet/nor-this")
        ));
        assert!(snap_can_read(
            home.path(),
            &home.path().join("not-made-yet")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_visible_link_into_a_hidden_folder_is_still_unreadable_to_a_snap() {
        let home = tempfile::tempdir().unwrap();
        let hidden = home.path().join(".data/repo");
        std::fs::create_dir_all(&hidden).unwrap();
        let link = home.path().join("repo");
        std::os::unix::fs::symlink(&hidden, &link).unwrap();

        assert!(!snap_can_read(home.path(), &link));
        assert!(!snap_can_read(home.path(), &link.join("not-made-yet")));

        // And the other way round: a home directory that is itself reached
        // through a link still contains its own folders.
        let elsewhere = tempfile::tempdir().unwrap();
        let home_link = elsewhere.path().join("home-link");
        std::os::unix::fs::symlink(home.path(), &home_link).unwrap();
        std::fs::create_dir_all(home.path().join("Projects")).unwrap();
        assert!(snap_can_read(&home_link, &home.path().join("Projects")));
        assert!(snap_can_read(home.path(), &home_link.join("Projects/new")));
    }

    #[test]
    fn a_snap_agy_is_refused_where_it_cannot_read_and_says_what_to_do() {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("Projects/app");
        let worktrees = home.path().join(".local/share/pantheon/worktrees");
        std::fs::create_dir_all(&project).unwrap();
        let snap = Path::new("/snap/bin/agy");

        assert_eq!(
            refusal_for(Some(snap), Some(home.path()), &project, false),
            None
        );

        let isolated = refusal_for(Some(snap), Some(home.path()), &worktrees, true)
            .expect("an isolated snap agy is refused");
        assert!(isolated.contains("Turn off Isolate"), "{isolated}");
        assert!(
            isolated.contains(&*worktrees.to_string_lossy()),
            "{isolated}"
        );
        assert!(isolated.contains("was not started"), "{isolated}");

        let outside = tempfile::tempdir().unwrap();
        let shared = refusal_for(Some(snap), Some(home.path()), outside.path(), false)
            .expect("a project outside home is refused");
        assert!(shared.contains("under your home directory"), "{shared}");
        assert!(!shared.contains("Isolate"), "{shared}");
    }

    #[test]
    fn isolation_decides_which_folder_a_snap_agy_is_judged_in() {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("Projects/app");
        let worktrees = home.path().join(".local/share/pantheon/worktrees");
        std::fs::create_dir_all(&project).unwrap();
        let snap = Some(Path::new("/snap/bin/agy"));
        let home_dir = Some(home.path());

        // A readable project, and worktrees kept where the snap cannot read:
        // fine in the project, refused once the session would be isolated.
        assert_eq!(
            refusal_where_it_runs(snap, home_dir, &project, &worktrees, false),
            None
        );
        let isolated = refusal_where_it_runs(snap, home_dir, &project, &worktrees, true)
            .expect("the worktree folder is what an isolated session is judged by");
        assert!(isolated.contains("Turn off Isolate"), "{isolated}");
        assert!(
            isolated.contains(&*worktrees.to_string_lossy()),
            "{isolated}"
        );

        // The other way round: the project is what cannot be read, and it is
        // the project that is named, whatever the worktree folder is.
        let hidden_project = home.path().join(".config/app");
        let readable_worktrees = home.path().join("worktrees");
        let refused =
            refusal_where_it_runs(snap, home_dir, &hidden_project, &readable_worktrees, false)
                .expect("a hidden project is refused");
        assert!(
            refused.contains(&*hidden_project.to_string_lossy()),
            "{refused}"
        );
        assert_eq!(
            refusal_where_it_runs(snap, home_dir, &hidden_project, &readable_worktrees, true),
            None
        );
    }

    #[test]
    fn an_agy_that_is_not_a_snap_or_cannot_be_judged_is_never_refused() {
        let home = tempfile::tempdir().unwrap();
        let hidden = home.path().join(".local/share/pantheon/worktrees");
        let native = Path::new("/usr/local/bin/agy");

        assert_eq!(
            refusal_for(Some(native), Some(home.path()), &hidden, true),
            None
        );
        // Not on PATH: the spawn itself reports that, more usefully.
        assert_eq!(refusal_for(None, Some(home.path()), &hidden, true), None);
        // No home directory to judge against.
        assert_eq!(
            refusal_for(Some(Path::new("/snap/bin/agy")), None, &hidden, true),
            None
        );
    }

    // ---- The bridge and installer scripts -------------------------------
    //
    // Both are Python, because Python is what agy's snap has. They are run
    // here, from `cargo test`, so the checks that gate the Rust gate them too.
    // Unix only: agy has been measured on Linux and nowhere else.

    #[cfg(unix)]
    pub(crate) use scripts::BridgeProcess;

    #[cfg(unix)]
    mod scripts {
        use super::super::{SERVER_NAME, TOKEN_ENV, URL_ENV};
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::path::{Path, PathBuf};
        use std::process::{Child, ChildStdin, Command, Stdio};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{mpsc, Arc, Mutex};
        use std::time::Duration;

        fn script(name: &str) -> PathBuf {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../scripts/agy")
                .join(name)
        }

        /// The bridge, running the way agy runs it: a child process spoken
        /// to in JSON-RPC lines.
        pub(crate) struct BridgeProcess {
            child: Child,
            stdin: Option<ChildStdin>,
            lines: mpsc::Receiver<String>,
        }

        impl BridgeProcess {
            /// Start it with exactly these variables. Whatever the test run
            /// itself inherited under the two names is removed first.
            pub(crate) fn start(env: &[(&str, &str)]) -> Self {
                let mut command = Command::new("python3");
                command
                    .arg(script("pantheon_mcp_bridge.py"))
                    .env_remove(URL_ENV)
                    .env_remove(TOKEN_ENV)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                for (name, value) in env {
                    command.env(name, value);
                }
                let mut child = command
                    .spawn()
                    .expect("python3 is needed to test the agy bridge");
                let stdin = child.stdin.take();
                let stdout = child.stdout.take().expect("piped stdout");
                let (tx, lines) = mpsc::channel();
                std::thread::spawn(move || {
                    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                });
                BridgeProcess {
                    child,
                    stdin,
                    lines,
                }
            }

            pub(crate) fn send(&mut self, line: &str) {
                let stdin = self.stdin.as_mut().expect("stdin still open");
                writeln!(stdin, "{line}").expect("write to the bridge");
                stdin.flush().expect("flush to the bridge");
            }

            /// The next message the bridge writes, which must be one line of
            /// JSON: that is the whole of the stdio transport's framing.
            pub(crate) fn recv(&self) -> serde_json::Value {
                let line = self
                    .lines
                    .recv_timeout(Duration::from_secs(30))
                    .expect("the bridge wrote nothing");
                serde_json::from_str(&line).unwrap_or_else(|e| {
                    panic!("the bridge wrote a line that is not JSON ({e}): {line}")
                })
            }

            /// Close stdin, as agy does on exit, and return every line the
            /// bridge wrote that no `recv` consumed.
            pub(crate) fn finish(mut self) -> Vec<String> {
                drop(self.stdin.take());
                let status = self.child.wait().expect("the bridge exits");
                assert!(status.success(), "the bridge exited with {status}");
                let mut rest = Vec::new();
                while let Ok(line) = self.lines.recv_timeout(Duration::from_secs(5)) {
                    rest.push(line);
                }
                rest
            }
        }

        impl Drop for BridgeProcess {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        /// One HTTP request as the stand-in endpoint received it.
        #[derive(Clone)]
        struct Seen {
            method: String,
            headers: Vec<(String, String)>,
            body: String,
        }

        impl Seen {
            fn header(&self, name: &str) -> Option<&str> {
                self.headers
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.as_str())
            }

            fn rpc_method(&self) -> String {
                serde_json::from_str::<serde_json::Value>(&self.body)
                    .ok()
                    .and_then(|v| v["method"].as_str().map(str::to_string))
                    .unwrap_or_default()
            }
        }

        fn read_request(stream: &mut std::net::TcpStream) -> Option<Seen> {
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .ok()?;
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let head_end = loop {
                if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at;
                }
                let n = stream.read(&mut chunk).ok()?;
                if n == 0 {
                    return None;
                }
                raw.extend_from_slice(&chunk[..n]);
            };
            let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
            let mut lines = head.lines();
            let method = lines.next()?.split(' ').next()?.to_string();
            let headers: Vec<(String, String)> = lines
                .filter_map(|l| l.split_once(':'))
                .map(|(n, v)| (n.trim().to_string(), v.trim().to_string()))
                .collect();
            let length: usize = headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.parse().ok())
                .unwrap_or(0);
            let mut body = raw[head_end + 4..].to_vec();
            while body.len() < length {
                let n = stream.read(&mut chunk).ok()?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
            }
            Some(Seen {
                method,
                headers,
                body: String::from_utf8_lossy(&body).into_owned(),
            })
        }

        fn http(status: &str, headers: &[(&str, &str)], body: &str) -> String {
            let mut out = format!("HTTP/1.1 {status}\r\n");
            for (name, value) in headers {
                out.push_str(&format!("{name}: {value}\r\n"));
            }
            out.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ));
            out
        }

        /// A stand-in for a pane's endpoint: records each request and answers
        /// it with whatever `respond` returns, a whole raw HTTP response.
        fn stand_in(
            respond: impl Fn(&Seen) -> String + Send + 'static,
        ) -> (String, Arc<Mutex<Vec<Seen>>>) {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let url = format!(
                "http://127.0.0.1:{}/mcp",
                listener.local_addr().unwrap().port()
            );
            let seen = Arc::new(Mutex::new(Vec::new()));
            let record = seen.clone();
            std::thread::spawn(move || {
                for mut stream in listener.incoming().map_while(Result::ok) {
                    let Some(request) = read_request(&mut stream) else {
                        continue;
                    };
                    let response = respond(&request);
                    record.lock().unwrap().push(request);
                    let _ = stream.write_all(response.as_bytes());
                }
            });
            (url, seen)
        }

        const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"agy","version":"0"}}}"#;
        const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        const LIST_TOOLS: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;

        /// Answers the way a pane's endpoint does: `initialize` as plain JSON
        /// carrying a session id, a notification with 202, anything else as an
        /// event stream that opens with an empty priming event and a
        /// notification before the answer itself.
        fn like_pantheon(request: &Seen) -> String {
            match request.rpc_method().as_str() {
                "initialize" => http(
                    "200 OK",
                    &[
                        ("Content-Type", "application/json"),
                        ("Mcp-Session-Id", "mcp-session-7"),
                    ],
                    r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"pantheon","version":"1"}}}"#,
                ),
                "notifications/initialized" => http("202 Accepted", &[], ""),
                "tools/list" => http(
                    "200 OK",
                    &[("Content-Type", "text/event-stream")],
                    concat!(
                        "id: 0\r\ndata: \r\n\r\n",
                        ": keep-alive\r\n\r\n",
                        "event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{\"level\":\"info\",\"data\":\"working\"}}\r\n\r\n",
                        "event: message\r\nid: 1\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\r\ndata: \"result\":{\"tools\":[{\"name\":\"list_sessions\"}]}}\r\n\r\n",
                        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{\"data\":\"after the answer\"}}\r\n\r\n",
                    ),
                ),
                _ => http("200 OK", &[], ""),
            }
        }

        #[test]
        fn the_bridge_is_an_empty_server_outside_a_pantheon_pane() {
            // agy started anywhere but a Pantheon pane still starts the bridge,
            // because the entry is global. It must look like a server with
            // nothing in it, and it must not go looking for one.
            let mut bridge = BridgeProcess::start(&[]);

            bridge.send(INITIALIZE);
            let hello = bridge.recv();
            assert_eq!(hello["id"], 1);
            assert_eq!(hello["result"]["protocolVersion"], "2025-11-25");
            assert_eq!(hello["result"]["serverInfo"]["name"], "pantheon-inactive");
            assert_eq!(hello["result"]["capabilities"], serde_json::json!({}));

            // A notification is never answered, so the next line is the ping's.
            bridge.send(INITIALIZED);
            bridge.send(r#"{"jsonrpc":"2.0","id":"p","method":"ping"}"#);
            assert_eq!(
                bridge.recv(),
                serde_json::json!({"jsonrpc":"2.0","id":"p","result":{}})
            );

            bridge.send(LIST_TOOLS);
            let none = bridge.recv();
            assert_eq!(none["id"], 2);
            assert_eq!(none["error"]["code"], -32601);

            bridge.send("this is not json");
            assert!(bridge.finish().is_empty());
        }

        #[test]
        fn the_bridge_carries_a_session_to_the_endpoint_with_the_bearer_token() {
            let (url, seen) = stand_in(like_pantheon);
            // A proxy variable must not reroute a loopback call: the proxy
            // would be handed the token. Nothing listens on this one, so the
            // test fails if it is used.
            let mut bridge = BridgeProcess::start(&[
                (URL_ENV, &url),
                (TOKEN_ENV, "pane-token"),
                ("http_proxy", "http://127.0.0.1:9"),
                ("HTTP_PROXY", "http://127.0.0.1:9"),
                ("all_proxy", "http://127.0.0.1:9"),
            ]);

            bridge.send(INITIALIZE);
            let hello = bridge.recv();
            assert_eq!(hello["result"]["serverInfo"]["name"], "pantheon");

            bridge.send(INITIALIZED);
            bridge.send(LIST_TOOLS);
            // The event stream's notification arrives first, then the answer,
            // which was split across two `data:` lines and is rejoined.
            let progress = bridge.recv();
            assert_eq!(progress["method"], "notifications/message");
            assert_eq!(progress["params"]["data"], "working");
            let tools = bridge.recv();
            assert_eq!(tools["id"], 2);
            assert_eq!(tools["result"]["tools"][0]["name"], "list_sessions");
            // Reading stops at the answer: what the endpoint sent after it on
            // the same stream is not this request's to deliver.
            assert!(bridge.finish().is_empty());

            let seen = seen.lock().unwrap().clone();
            let (first, second, third) = (&seen[0], &seen[1], &seen[2]);
            assert_eq!(first.method, "POST");
            assert_eq!(
                first.body, INITIALIZE,
                "the message is forwarded as written"
            );
            assert_eq!(first.header("Authorization"), Some("Bearer pane-token"));
            assert_eq!(first.header("Content-Type"), Some("application/json"));
            assert_eq!(
                first.header("Accept"),
                Some("application/json, text/event-stream")
            );
            assert_eq!(first.header("Mcp-Session-Id"), None);
            assert_eq!(first.header("MCP-Protocol-Version"), None);
            for later in [second, third] {
                assert_eq!(later.header("Authorization"), Some("Bearer pane-token"));
                assert_eq!(later.header("Mcp-Session-Id"), Some("mcp-session-7"));
                // The version the endpoint settled on, not the one agy asked for.
                assert_eq!(later.header("MCP-Protocol-Version"), Some("2025-06-18"));
            }
            assert_eq!(second.body, INITIALIZED);
            assert_eq!(third.body, LIST_TOOLS);
            // On the way out it ends the MCP session it opened.
            let last = seen.last().unwrap();
            assert_eq!(last.method, "DELETE");
            assert_eq!(last.header("Mcp-Session-Id"), Some("mcp-session-7"));
        }

        #[test]
        fn the_bridge_sends_no_authorization_header_when_it_has_no_token() {
            // The shared-endpoint fallback: Pantheon sets the variable to
            // nothing, and "Bearer " with nothing after it is not sent.
            let (url, seen) = stand_in(like_pantheon);
            let mut bridge = BridgeProcess::start(&[(URL_ENV, &url), (TOKEN_ENV, "")]);

            bridge.send(INITIALIZE);
            assert_eq!(bridge.recv()["id"], 1);

            assert_eq!(seen.lock().unwrap()[0].header("Authorization"), None);
        }

        #[test]
        fn the_bridge_tells_agy_when_the_endpoint_refuses_or_is_gone() {
            let (url, _seen) = stand_in(|_| http("401 Unauthorized", &[], ""));
            let mut refused = BridgeProcess::start(&[(URL_ENV, &url), (TOKEN_ENV, "stale-token")]);
            refused.send(INITIALIZE);
            let answer = refused.recv();
            assert_eq!(answer["id"], 1);
            assert_eq!(answer["error"]["code"], -32000);
            let message = answer["error"]["message"].as_str().unwrap();
            assert!(message.contains("HTTP 401"), "{message}");
            assert!(!answer.to_string().contains("stale-token"), "{answer}");
            // A notification that fails has no id to answer under.
            refused.send(INITIALIZED);
            assert!(refused.finish().is_empty());

            // A port nothing listens on: the pane's endpoint has gone away.
            let closed = TcpListener::bind("127.0.0.1:0").unwrap();
            let gone = format!(
                "http://127.0.0.1:{}/mcp",
                closed.local_addr().unwrap().port()
            );
            drop(closed);
            let mut unreachable = BridgeProcess::start(&[(URL_ENV, &gone), (TOKEN_ENV, "t")]);
            unreachable.send(LIST_TOOLS);
            let answer = unreachable.recv();
            assert_eq!(answer["id"], 2);
            assert!(
                answer["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("could not reach Pantheon"),
                "{answer}"
            );
        }

        #[test]
        fn the_bridge_starts_a_new_session_when_pantheon_has_forgotten_the_old_one() {
            // Pantheon drops a session nobody has used for five minutes, and
            // answers 404 for it from then on. agy cannot be asked to
            // initialize again, so the bridge does it with agy's own line,
            // keeps the second answer to itself, and repeats the call.
            let sessions = Arc::new(AtomicUsize::new(0));
            let counter = sessions.clone();
            let (url, seen) = stand_in(move |request| match request.rpc_method().as_str() {
                "initialize" => {
                    let session = format!("session-{}", counter.fetch_add(1, Ordering::SeqCst) + 1);
                    http(
                        "200 OK",
                        &[
                            ("Content-Type", "application/json"),
                            ("Mcp-Session-Id", &session),
                        ],
                        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"pantheon","version":"1"}}}"#,
                    )
                }
                "notifications/initialized" => http("202 Accepted", &[], ""),
                // The first session is the forgotten one.
                _ if request.header("Mcp-Session-Id") == Some("session-1") => {
                    http("404 Not Found", &[], "Session not found")
                }
                _ => http(
                    "200 OK",
                    &[("Content-Type", "application/json")],
                    r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#,
                ),
            });
            let mut bridge = BridgeProcess::start(&[(URL_ENV, &url), (TOKEN_ENV, "pane-token")]);

            bridge.send(INITIALIZE);
            assert_eq!(bridge.recv()["id"], 1);
            bridge.send(INITIALIZED);
            bridge.send(LIST_TOOLS);
            let tools = bridge.recv();
            assert_eq!(tools["id"], 2, "{tools}");
            assert_eq!(tools["result"]["tools"], serde_json::json!([]), "{tools}");
            // agy sees one answer to its one initialize, and nothing else.
            assert!(bridge.finish().is_empty());

            let seen = seen.lock().unwrap();
            let posts: Vec<(String, Option<&str>)> = seen
                .iter()
                .filter(|r| r.method == "POST")
                .map(|r| (r.rpc_method(), r.header("Mcp-Session-Id")))
                .collect();
            assert_eq!(
                posts,
                [
                    ("initialize".to_string(), None),
                    ("notifications/initialized".to_string(), Some("session-1")),
                    ("tools/list".to_string(), Some("session-1")),
                    ("initialize".to_string(), None),
                    ("notifications/initialized".to_string(), Some("session-2")),
                    ("tools/list".to_string(), Some("session-2")),
                ]
            );
            // The second initialize is agy's own, word for word, and every
            // call still proves which pane it is.
            assert_eq!(seen[3].body, INITIALIZE);
            assert!(seen
                .iter()
                .all(|r| r.header("Authorization") == Some("Bearer pane-token")));
        }

        #[test]
        fn the_bridge_gives_up_after_one_new_session_and_says_so() {
            // An endpoint that forgets every session at once must not be
            // asked for ever: one new session, one repeat, then the error.
            let (url, seen) = stand_in(|request| match request.rpc_method().as_str() {
                "initialize" => http(
                    "200 OK",
                    &[
                        ("Content-Type", "application/json"),
                        ("Mcp-Session-Id", "gone"),
                    ],
                    r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"pantheon","version":"1"}}}"#,
                ),
                "notifications/initialized" => http("202 Accepted", &[], ""),
                _ => http("404 Not Found", &[], ""),
            });
            let mut bridge = BridgeProcess::start(&[(URL_ENV, &url), (TOKEN_ENV, "t")]);

            bridge.send(INITIALIZE);
            assert_eq!(bridge.recv()["id"], 1);
            bridge.send(LIST_TOOLS);
            let answer = bridge.recv();
            assert_eq!(answer["id"], 2);
            let message = answer["error"]["message"].as_str().unwrap();
            assert!(message.contains("HTTP 404"), "{message}");
            assert!(bridge.finish().is_empty());

            let lists = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.rpc_method() == "tools/list")
                .count();
            assert_eq!(lists, 2);
        }

        #[test]
        fn the_bridge_answers_a_request_pantheon_left_unanswered() {
            // A pane closed mid-call ends the stream with no answer on it.
            // agy would wait on that request for good, so it is told.
            for (kind, body) in [
                ("text/event-stream", ": keep-alive\r\n\r\n"),
                ("text/event-stream", "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{\"data\":\"working\"}}\r\n\r\n"),
                ("application/json", ""),
                ("application/json", "<html>not json</html>"),
            ] {
                let (url, _seen) = stand_in(move |request| match request.rpc_method().as_str() {
                    "tools/list" => http("200 OK", &[("Content-Type", kind)], body),
                    _ => like_pantheon(request),
                });
                let mut bridge = BridgeProcess::start(&[(URL_ENV, &url), (TOKEN_ENV, "t")]);
                bridge.send(INITIALIZE);
                assert_eq!(bridge.recv()["id"], 1);
                bridge.send(INITIALIZED);
                bridge.send(LIST_TOOLS);

                let mut answer = bridge.recv();
                if answer.get("method").is_some() {
                    // The notification that was on the stream still arrives.
                    answer = bridge.recv();
                }
                assert_eq!(answer["id"], 2, "{kind} {body:?}: {answer}");
                assert_eq!(answer["error"]["code"], -32000, "{answer}");
                assert!(
                    answer["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("without answering"),
                    "{answer}"
                );
                assert!(bridge.finish().is_empty(), "{kind} {body:?}");
            }
        }

        #[test]
        fn the_bridge_turns_discovery_away_itself_so_the_client_initializes() {
            // agy's client tries `server/discover` before `initialize`. A
            // pane's endpoint refuses that with a bare HTTP 400, which tells a
            // client nothing; "method not found" is what sends it on to
            // `initialize`. The endpoint is never asked.
            const DISCOVER: &str = r#"{"jsonrpc":"2.0","id":0,"method":"server/discover"}"#;
            let (url, seen) = stand_in(like_pantheon);
            for env in [vec![(URL_ENV, url.as_str()), (TOKEN_ENV, "t")], vec![]] {
                let mut bridge = BridgeProcess::start(&env);
                bridge.send(DISCOVER);
                assert_eq!(
                    bridge.recv(),
                    serde_json::json!({"jsonrpc":"2.0","id":0,"error":{"code":-32601,"message":"Method not found"}})
                );
                assert!(bridge.finish().is_empty());
            }
            assert!(seen.lock().unwrap().is_empty());
        }

        #[test]
        fn the_bridge_does_not_follow_a_redirect_with_the_token() {
            let (elsewhere, elsewhere_seen) = stand_in(like_pantheon);
            let (url, _seen) =
                stand_in(move |_| http("307 Temporary Redirect", &[("Location", &elsewhere)], ""));
            let mut bridge = BridgeProcess::start(&[(URL_ENV, &url), (TOKEN_ENV, "pane-token")]);

            bridge.send(INITIALIZE);
            let answer = bridge.recv();
            assert!(
                answer["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("HTTP 307"),
                "{answer}"
            );
            assert!(bridge.finish().is_empty());
            assert!(elsewhere_seen.lock().unwrap().is_empty());
        }

        #[test]
        fn the_bridge_only_ever_talks_to_loopback_over_plain_http() {
            // The variable is the only thing naming where the token goes. An
            // address Pantheon would never have written is not contacted.
            for url in [
                "http://example.invalid/mcp",
                "https://127.0.0.1:4100/mcp",
                "http://127.0.0.1.example.invalid/mcp",
                "file:///etc/hostname",
                "not a url",
            ] {
                let mut bridge = BridgeProcess::start(&[(URL_ENV, url), (TOKEN_ENV, "t")]);
                bridge.send(INITIALIZE);
                assert_eq!(
                    bridge.recv()["result"]["serverInfo"]["name"],
                    "pantheon-inactive",
                    "{url}"
                );
            }
        }

        // ---- The installer -----------------------------------------------

        const CONFIG: &str = ".gemini/config/mcp_config.json";

        /// Run the installer against `home`. `HOME` is pointed at it too, so
        /// no path in the script can reach the real home directory.
        fn installer(home: &Path, args: &[&str]) -> (bool, String) {
            let output = Command::new("python3")
                .arg(script("install.py"))
                .args(args)
                .env("HOME", home)
                .output()
                .expect("python3 is needed to test the agy installer");
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            (output.status.success(), said)
        }

        fn install_into(home: &Path) -> (bool, String) {
            installer(home, &["--home", &home.to_string_lossy()])
        }

        fn config(home: &Path) -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(home.join(CONFIG)).unwrap()).unwrap()
        }

        fn installed_bridge(home: &Path) -> PathBuf {
            home.join("pantheon/pantheon_mcp_bridge.py")
        }

        #[test]
        fn the_installer_adds_one_entry_that_names_the_bridge_and_nothing_secret() {
            // agy's file as it ships: present and empty.
            let home = tempfile::tempdir().unwrap();
            let home = home.path().canonicalize().unwrap();
            std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
            std::fs::write(home.join(CONFIG), "").unwrap();

            let (ok, said) = install_into(&home);
            assert!(ok, "{said}");

            let bridge = installed_bridge(&home);
            assert_eq!(
                std::fs::read(&bridge).unwrap(),
                std::fs::read(script("pantheon_mcp_bridge.py")).unwrap()
            );
            assert_eq!(
                config(&home),
                serde_json::json!({"mcpServers": {"pantheon": {
                    "command": "python3",
                    "args": [bridge.to_string_lossy()],
                }}})
            );
            // Nothing worth keeping was there, so no backup is left behind.
            assert!(!home.join(format!("{CONFIG}.before-pantheon")).exists());
        }

        #[test]
        fn the_installer_creates_the_file_when_agy_has_none() {
            let home = tempfile::tempdir().unwrap();
            let home = home.path().canonicalize().unwrap();

            let (ok, said) = install_into(&home);
            assert!(ok, "{said}");

            assert_eq!(
                config(&home)["mcpServers"][SERVER_NAME]["command"],
                "python3"
            );
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(home.join(CONFIG))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        #[test]
        fn the_installer_keeps_everything_else_and_changes_nothing_the_second_time() {
            let home = tempfile::tempdir().unwrap();
            let home = home.path().canonicalize().unwrap();
            std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
            let before = r#"{"theme":"dark","mcpServers":{"github":{"command":"gh-mcp","args":["--stdio"]},"pantheon":{"command":"old"}}}"#;
            std::fs::write(home.join(CONFIG), before).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(home.join(CONFIG), std::fs::Permissions::from_mode(0o640))
                .unwrap();

            let (ok, said) = install_into(&home);
            assert!(ok, "{said}");

            let after = config(&home);
            assert_eq!(after["theme"], "dark");
            assert_eq!(
                after["mcpServers"]["github"],
                serde_json::json!({"command": "gh-mcp", "args": ["--stdio"]})
            );
            assert_eq!(
                after["mcpServers"][SERVER_NAME]["args"][0],
                installed_bridge(&home).to_string_lossy().as_ref()
            );
            // What was there is kept beside it, and the file's mode survives.
            assert_eq!(
                std::fs::read_to_string(home.join(format!("{CONFIG}.before-pantheon"))).unwrap(),
                before
            );
            let mode = std::fs::metadata(home.join(CONFIG))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o640);

            let first = std::fs::read(home.join(CONFIG)).unwrap();
            let (ok, said) = install_into(&home);
            assert!(ok, "{said}");
            assert!(said.contains("already"), "{said}");
            assert_eq!(std::fs::read(home.join(CONFIG)).unwrap(), first);
            assert_eq!(
                std::fs::read_to_string(home.join(format!("{CONFIG}.before-pantheon"))).unwrap(),
                before,
                "the first backup is the one worth having"
            );
        }

        #[test]
        fn the_installer_edits_a_linked_file_where_it_really_is_and_keeps_the_link() {
            // Someone who keeps agy's file in a dotfiles folder and links to
            // it must not end up with a separate copy in place of the link.
            let home = tempfile::tempdir().unwrap();
            let home = home.path().canonicalize().unwrap();
            let kept = tempfile::tempdir().unwrap();
            let real = kept.path().canonicalize().unwrap().join("agy-mcp.json");
            std::fs::write(&real, r#"{"mcpServers":{"github":{"command":"gh-mcp"}}}"#).unwrap();
            std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
            std::os::unix::fs::symlink(&real, home.join(CONFIG)).unwrap();

            let (ok, said) = install_into(&home);
            assert!(ok, "{said}");

            let link = std::fs::symlink_metadata(home.join(CONFIG)).unwrap();
            assert!(link.file_type().is_symlink(), "the link was replaced");
            let after: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
            assert_eq!(after["mcpServers"]["github"]["command"], "gh-mcp");
            assert_eq!(
                after["mcpServers"][SERVER_NAME]["args"][0],
                installed_bridge(&home).to_string_lossy().as_ref()
            );

            let (ok, said) = installer(&home, &["--home", &home.to_string_lossy(), "--uninstall"]);
            assert!(ok, "{said}");
            let link = std::fs::symlink_metadata(home.join(CONFIG)).unwrap();
            assert!(link.file_type().is_symlink(), "the link was replaced");
            let after: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
            assert!(after["mcpServers"].get(SERVER_NAME).is_none(), "{after}");
        }

        #[test]
        fn the_installer_refuses_a_file_it_cannot_understand_and_touches_nothing() {
            for broken in ["{\"mcpServers\": ", "[1, 2]", "{\"mcpServers\": []}"] {
                let home = tempfile::tempdir().unwrap();
                let home = home.path().canonicalize().unwrap();
                std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
                std::fs::write(home.join(CONFIG), broken).unwrap();

                let (ok, said) = install_into(&home);

                assert!(!ok, "{broken}: {said}");
                assert!(said.contains("Nothing was changed"), "{said}");
                assert_eq!(std::fs::read_to_string(home.join(CONFIG)).unwrap(), broken);
                assert!(!installed_bridge(&home).exists(), "{broken}");
            }
        }

        #[test]
        fn uninstalling_removes_what_was_installed_and_only_that() {
            let home = tempfile::tempdir().unwrap();
            let home = home.path().canonicalize().unwrap();
            std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
            std::fs::write(
                home.join(CONFIG),
                r#"{"mcpServers":{"github":{"command":"gh-mcp"}}}"#,
            )
            .unwrap();
            assert!(install_into(&home).0);

            let (ok, said) = installer(&home, &["--home", &home.to_string_lossy(), "--uninstall"]);
            assert!(ok, "{said}");

            assert_eq!(
                config(&home),
                serde_json::json!({"mcpServers": {"github": {"command": "gh-mcp"}}})
            );
            assert!(!installed_bridge(&home).exists());
            assert!(!home.join("pantheon").exists());

            // A `pantheon` entry someone else wrote is not ours to remove.
            let theirs = r#"{"mcpServers":{"pantheon":{"command":"something-else"}}}"#;
            std::fs::write(home.join(CONFIG), theirs).unwrap();
            let (ok, said) = installer(&home, &["--home", &home.to_string_lossy(), "--uninstall"]);
            assert!(ok, "{said}");
            assert_eq!(std::fs::read_to_string(home.join(CONFIG)).unwrap(), theirs);
        }

        #[test]
        fn the_installer_finds_the_snap_home_and_asks_when_there_is_none() {
            let home = tempfile::tempdir().unwrap();
            let home = home.path().canonicalize().unwrap();

            let (ok, said) = installer(&home, &[]);
            assert!(!ok, "{said}");
            assert!(said.contains("--home"), "{said}");
            assert!(!home.join(".gemini").exists(), "it must not guess a home");

            let snap = home.join("snap/antigravity-cli/common");
            std::fs::create_dir_all(&snap).unwrap();
            let (ok, said) = installer(&home, &[]);
            assert!(ok, "{said}");
            assert_eq!(
                config(&snap)["mcpServers"][SERVER_NAME]["args"][0],
                installed_bridge(&snap).to_string_lossy().as_ref()
            );
        }
    }
}
