use std::ffi::OsString;
use std::path::{Path, PathBuf};

const DEFAULT_WORKTREE_PREFIX: &str = "worktree";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeCommand {
    pub program: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExistingWorktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub is_bare: bool,
    pub is_detached: bool,
    pub is_prunable: bool,
}

pub(crate) fn generated_branch_slug(seed: u64) -> String {
    let adjectives = [
        "brave", "calm", "clear", "green", "lucky", "quiet", "rapid", "silver",
    ];
    let nouns = [
        "river", "cloud", "field", "forest", "harbor", "meadow", "stone", "valley",
    ];
    let adjective = adjectives[(seed as usize) % adjectives.len()];
    let noun = nouns[((seed / adjectives.len() as u64) as usize) % nouns.len()];
    let suffix = seed & 0xffff;
    format!("{DEFAULT_WORKTREE_PREFIX}/{adjective}-{noun}-{suffix:04x}")
}

pub(crate) fn branch_to_path_slug(branch: &str) -> String {
    let mut slug = String::new();
    let mut last_was_dash = false;

    for ch in branch.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_was_dash = false;
        } else if !last_was_dash {
            slug.push('-');
            last_was_dash = true;
        }
    }

    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        DEFAULT_WORKTREE_PREFIX.to_string()
    } else {
        trimmed
    }
}

pub(crate) fn expand_tilde_path(path: &str) -> PathBuf {
    expand_tilde_path_from_env(path, |key| std::env::var_os(key))
}

fn expand_tilde_path_from_env(
    path: &str,
    env: impl Fn(&str) -> Option<OsString> + Copy,
) -> PathBuf {
    if path == "~" {
        return home_dir_from_env(env).unwrap_or_else(|_| PathBuf::from(path));
    }

    if let Some(rest) = path.strip_prefix("~/") {
        return home_dir_from_env(env)
            .map(|home| join_tilde_rest(home, rest))
            .unwrap_or_else(|_| PathBuf::from(path));
    }

    PathBuf::from(path)
}

fn join_tilde_rest(home: PathBuf, rest: &str) -> PathBuf {
    home.join(rest)
}

fn home_dir_from_env(env: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf, ()> {
    env("HOME").map(PathBuf::from).ok_or(())
}

pub(crate) fn expand_tilde_absolute_path(path: &str) -> PathBuf {
    let path = expand_tilde_path(path);
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&path))
            .unwrap_or(path)
    }
}

pub(crate) fn canonical_or_original(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(crate) fn default_checkout_path(root: &Path, repo_name: &str, branch: &str) -> PathBuf {
    root.join(repo_name).join(branch_to_path_slug(branch))
}

pub(crate) fn build_worktree_remove_command(
    repo_root: &Path,
    path: &Path,
    force: bool,
) -> WorktreeCommand {
    let mut args = vec![
        "-C".to_string(),
        repo_root.display().to_string(),
        "worktree".to_string(),
        "remove".to_string(),
    ];
    if force {
        args.push("--force".to_string());
    }
    args.push(path.display().to_string());

    WorktreeCommand {
        program: "git".to_string(),
        args,
    }
}

pub(crate) fn is_dirty_worktree_remove_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("contains modified or untracked files")
        && lower.contains("use --force to delete it")
}

pub(crate) fn is_not_working_tree_remove_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("is not a working tree") || lower.contains("is not a worktree")
}

pub(crate) fn build_worktree_add_new_branch_command(
    repo_root: &Path,
    path: &Path,
    branch: &str,
    base: &str,
) -> WorktreeCommand {
    WorktreeCommand {
        program: "git".to_string(),
        args: vec![
            "-C".to_string(),
            repo_root.display().to_string(),
            "worktree".to_string(),
            "add".to_string(),
            "-b".to_string(),
            branch.to_string(),
            path.display().to_string(),
            base.to_string(),
        ],
    }
}

pub(crate) fn build_worktree_add_existing_branch_command(
    repo_root: &Path,
    path: &Path,
    branch: &str,
) -> WorktreeCommand {
    WorktreeCommand {
        program: "git".to_string(),
        args: vec![
            "-C".to_string(),
            repo_root.display().to_string(),
            "worktree".to_string(),
            "add".to_string(),
            path.display().to_string(),
            branch.to_string(),
        ],
    }
}

pub(crate) fn local_branch_exists(repo_root: &Path, branch: &str) -> Result<bool, String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["show-ref", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .output()
        .map_err(|err| err.to_string())?;

    if output.status.success() {
        return Ok(true);
    }
    if output.status.code() == Some(1) {
        return Ok(false);
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !stderr.is_empty() {
        Err(stderr)
    } else if !stdout.is_empty() {
        Err(stdout)
    } else {
        Err(format!("git show-ref failed with status {}", output.status))
    }
}

pub(crate) fn run_worktree_add_command(
    repo_root: &Path,
    path: &Path,
    branch: &str,
    base: &str,
) -> Result<(), String> {
    let command = if local_branch_exists(repo_root, branch)? {
        build_worktree_add_existing_branch_command(repo_root, path, branch)
    } else {
        build_worktree_add_new_branch_command(repo_root, path, branch, base)
    };
    run_worktree_command(&command)
}

pub(crate) fn run_worktree_command(command: &WorktreeCommand) -> Result<(), String> {
    let output = std::process::Command::new(&command.program)
        .args(&command.args)
        .output()
        .map_err(|err| err.to_string())?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let message = if stderr.is_empty() { stdout } else { stderr };
    Err(if message.is_empty() {
        format!("{} failed with status {}", command.program, output.status)
    } else {
        message
    })
}

/// Run `git worktree remove`, recovering from a `force` removal that git refuses
/// with "is not a working tree" when only a leftover checkout directory remains
/// (the admin entry was already pruned). The directory is removed only when it
/// is no longer registered AND its `.git` gitdir still points inside this repo's
/// worktrees admin dir — an unrelated replacement directory is left untouched.
/// (upstream 46a2b25)
pub(crate) fn run_worktree_remove_command_with_recovery(
    command: &WorktreeCommand,
    repo_root: &Path,
    path: &Path,
    force: bool,
) -> Result<(), String> {
    match run_worktree_command(command) {
        Ok(()) => Ok(()),
        Err(err) if force && is_not_working_tree_remove_error(&err) => {
            if worktree_list_contains_path(repo_root, path)? {
                return Err(err);
            }
            if path.exists() {
                if !leftover_worktree_checkout_matches_repo(repo_root, path) {
                    return Err(err);
                }
                std::fs::remove_dir_all(path).map_err(|remove_err| {
                    format!(
                        "{err}; failed to remove leftover checkout {}: {remove_err}",
                        path.display()
                    )
                })?;
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn leftover_worktree_checkout_matches_repo(repo_root: &Path, path: &Path) -> bool {
    let git_file = path.join(".git");
    let Ok(content) = std::fs::read_to_string(&git_file) else {
        return false;
    };
    let Some(gitdir) = content.trim().strip_prefix("gitdir:") else {
        return false;
    };
    let gitdir = PathBuf::from(gitdir.trim());
    let gitdir = if gitdir.is_absolute() {
        gitdir
    } else {
        path.join(gitdir)
    };
    let Some(worktrees_dir) = git_common_worktrees_dir(repo_root) else {
        return false;
    };
    canonical_or_original(&gitdir).starts_with(canonical_or_original(&worktrees_dir))
}

fn git_common_worktrees_dir(repo_root: &Path) -> Option<PathBuf> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let common_dir = stdout.trim();
    if common_dir.is_empty() {
        None
    } else {
        let common_dir = PathBuf::from(common_dir);
        let common_dir = if common_dir.is_absolute() {
            common_dir
        } else {
            repo_root.join(common_dir)
        };
        Some(common_dir.join("worktrees"))
    }
}

pub(crate) fn parse_worktree_list_porcelain(output: &str) -> Vec<ExistingWorktree> {
    let mut entries = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut branch = None;
    let mut is_bare = false;
    let mut is_detached = false;
    let mut is_prunable = false;

    let finish = |entries: &mut Vec<ExistingWorktree>,
                  path: &mut Option<PathBuf>,
                  branch: &mut Option<String>,
                  is_bare: &mut bool,
                  is_detached: &mut bool,
                  is_prunable: &mut bool| {
        if let Some(path) = path.take() {
            entries.push(ExistingWorktree {
                path,
                branch: branch.take(),
                is_bare: *is_bare,
                is_detached: *is_detached,
                is_prunable: *is_prunable,
            });
        }
        *is_bare = false;
        *is_detached = false;
        *is_prunable = false;
    };

    for line in output.lines() {
        if line.trim().is_empty() {
            finish(
                &mut entries,
                &mut path,
                &mut branch,
                &mut is_bare,
                &mut is_detached,
                &mut is_prunable,
            );
            continue;
        }
        if let Some(value) = line.strip_prefix("worktree ") {
            path = Some(PathBuf::from(value));
        } else if let Some(value) = line.strip_prefix("branch ") {
            branch = Some(
                value
                    .strip_prefix("refs/heads/")
                    .unwrap_or(value)
                    .to_string(),
            );
        } else if line == "detached" {
            is_detached = true;
        } else if line == "bare" {
            is_bare = true;
        } else if line.starts_with("prunable") {
            is_prunable = true;
        }
    }

    finish(
        &mut entries,
        &mut path,
        &mut branch,
        &mut is_bare,
        &mut is_detached,
        &mut is_prunable,
    );
    entries
}

pub(crate) fn list_existing_worktrees(repo_root: &Path) -> Result<Vec<ExistingWorktree>, String> {
    #[cfg(test)]
    test_list_gate::wait(repo_root);
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .map_err(|err| err.to_string())?;

    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Ok(parse_worktree_list_porcelain(&stdout));
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if stderr.is_empty() {
        format!("git worktree list failed with status {}", output.status)
    } else {
        stderr
    })
}

#[cfg(test)]
pub(crate) mod test_list_gate {
    use super::*;
    use std::sync::{mpsc, Mutex};

    struct Gate {
        path: PathBuf,
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
        panic: bool,
    }

    static GATES: Mutex<Vec<Gate>> = Mutex::new(Vec::new());

    pub(crate) fn block(path: &Path) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        GATES.lock().unwrap().push(Gate {
            path: canonical_or_original(path),
            entered: entered_tx,
            release: release_rx,
            panic: false,
        });
        (entered, release)
    }

    pub(crate) fn panic_next(path: &Path) {
        let (_entered, release) = block(path);
        let path = canonical_or_original(path);
        GATES
            .lock()
            .unwrap()
            .iter_mut()
            .find(|gate| gate.path == path)
            .unwrap()
            .panic = true;
        let _ = release.send(());
    }

    fn take(path: &Path) -> Option<Gate> {
        let path = canonical_or_original(path);
        let mut gates = GATES.lock().unwrap();
        let idx = gates.iter().position(|gate| gate.path == path)?;
        Some(gates.remove(idx))
    }

    pub(super) fn wait(path: &Path) {
        if let Some(gate) = take(path) {
            let _ = gate.entered.send(());
            let _ = gate
                .release
                .recv_timeout(std::time::Duration::from_secs(10));
            assert!(!gate.panic, "injected worktree discovery panic");
        }
    }
}

pub(crate) fn worktree_list_contains_path(repo_root: &Path, path: &Path) -> Result<bool, String> {
    let expected = canonical_or_original(path);
    Ok(list_existing_worktrees(repo_root)?
        .into_iter()
        .any(|entry| canonical_or_original(&entry.path) == expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_path(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("zynk-{name}-{}-{nanos}", std::process::id()))
    }

    /// Fixture git commands must never inherit the caller's git environment. With `GIT_DIR`
    /// exported, `git init` initialises the directory that variable names, leaves
    /// `<fixture>/.git` absent and still exits 0; every later `git -C <fixture> ...` then
    /// silently reads and writes the OUTER repository. Neutralising the global/system config
    /// keeps the host's own git settings out of the fixture as well.
    fn fixture_git_command() -> std::process::Command {
        let mut command = std::process::Command::new("git");
        crate::workspace::scrub_git_env(&mut command);
        command
    }

    fn run_git(repo: &Path, args: &[&str]) {
        let mut command = std::process::Command::new("git");
        scrub_git_env(&mut command);
        let status = command.arg("-C").arg(repo).args(args).status().unwrap();
        assert!(
            status.success(),
            "git command failed: git -C {} {}",
            repo.display(),
            args.join(" ")
        );
    }

    /// Strip every inherited git environment variable that could point a fixture's git command at
    /// ANOTHER repository, and pin the config files it may read.
    ///
    /// The arbiter's reproduction: with `GIT_DIR` inherited, `git init` inside a child directory exits
    /// 0 while leaving `child/.git` ABSENT — git initialises the directory `GIT_DIR` names — and the
    /// `git -C child config …` that follows exits 0 too, writing into the OUTER repository, because
    /// `git config` walks up to the nearest parent repository. Every status code is success, so nothing
    /// in the fixture notices, and a real checkout is left authoring commits as
    /// `Zynk Test <zynk@example.invalid>`. A sanitised caller environment hides this, so a fixture
    /// cannot rely on having one.
    fn scrub_git_env(command: &mut std::process::Command) -> &mut std::process::Command {
        crate::workspace::scrub_git_env(command)
    }

    /// Seed the fixture repository's commit identity, with the write unable to leave the fixture.
    ///
    /// Containment is asserted BEFORE the write — a `git init` that did not take aborts the test rather
    /// than escaping — and the write then names the config file explicitly, which cannot walk up at all.
    fn set_repo_identity(repo: &Path) {
        let dot_git = repo.join(".git");
        assert!(
            dot_git.exists(),
            "fixture repository was not initialised, so a config write would escape into a parent repository: {}",
            repo.display()
        );
        let config_path = if dot_git.is_dir() {
            dot_git.join("config")
        } else {
            // A linked worktree or a submodule: `.git` is a FILE naming the real gitdir.
            let mut command = std::process::Command::new("git");
            scrub_git_env(&mut command);
            let output = command
                .arg("-C")
                .arg(repo)
                .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "could not resolve the git dir of {}",
                repo.display()
            );
            PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()).join("config")
        };
        let config_path = config_path.to_string_lossy().into_owned();
        for (key, value) in [
            ("user.email", "zynk@example.invalid"),
            ("user.name", "Zynk Test"),
        ] {
            run_git(repo, &["config", "--file", &config_path, key, value]);
        }
    }

    fn create_committed_repo(name: &str) -> PathBuf {
        let repo = unique_temp_path(name);
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "--quiet"]);
        set_repo_identity(&repo);
        std::fs::write(repo.join("README.md"), "test\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "--quiet", "-m", "initial"]);
        repo
    }

    #[test]
    fn generated_branch_slug_is_worktree_namespaced_and_stable() {
        assert_eq!(generated_branch_slug(0), "worktree/brave-river-0000");
        assert_eq!(generated_branch_slug(9), "worktree/calm-cloud-0009");
    }

    #[test]
    fn parses_git_worktree_list_porcelain() {
        let output = "\
worktree /repo/main
HEAD abc
branch refs/heads/main

worktree /repo/issue
HEAD def
branch refs/heads/worktree/issue

worktree /repo/detached
HEAD fed
detached
prunable stale

";

        assert_eq!(
            parse_worktree_list_porcelain(output),
            vec![
                ExistingWorktree {
                    path: PathBuf::from("/repo/main"),
                    branch: Some("main".into()),
                    is_bare: false,
                    is_detached: false,
                    is_prunable: false,
                },
                ExistingWorktree {
                    path: PathBuf::from("/repo/issue"),
                    branch: Some("worktree/issue".into()),
                    is_bare: false,
                    is_detached: false,
                    is_prunable: false,
                },
                ExistingWorktree {
                    path: PathBuf::from("/repo/detached"),
                    branch: None,
                    is_bare: false,
                    is_detached: true,
                    is_prunable: true,
                },
            ]
        );
    }

    #[test]
    fn branch_to_path_slug_makes_branch_safe_folder_name() {
        assert_eq!(
            branch_to_path_slug("worktree/brave-river"),
            "worktree-brave-river"
        );
        assert_eq!(
            branch_to_path_slug("issue/137 Worktree Spaces"),
            "issue-137-worktree-spaces"
        );
        assert_eq!(branch_to_path_slug("///"), "worktree");
    }

    #[test]
    fn expand_tilde_path_uses_home_when_available() {
        assert_eq!(
            expand_tilde_path_from_env("~/.zynk/worktrees", |key| match key {
                "HOME" => Some("/home/me".into()),
                _ => None,
            }),
            PathBuf::from("/home/me/.zynk/worktrees")
        );
        assert_eq!(
            expand_tilde_path_from_env("/tmp/worktrees", |_| None),
            PathBuf::from("/tmp/worktrees")
        );
    }

    #[test]
    fn non_windows_tilde_expansion_keeps_windows_separator_literal() {
        assert_eq!(
            expand_tilde_path_from_env(r"~\.zynk\worktrees", |key| match key {
                "HOME" => Some("/home/me".into()),
                _ => None,
            }),
            PathBuf::from(r"~\.zynk\worktrees")
        );
    }

    #[test]
    fn default_checkout_path_appends_repo_and_branch_slug() {
        assert_eq!(
            default_checkout_path(
                Path::new("/home/me/.zynk/worktrees"),
                "zynk",
                "worktree/brave-river",
            ),
            PathBuf::from("/home/me/.zynk/worktrees/zynk/worktree-brave-river")
        );
    }

    #[test]
    fn worktree_remove_command_preserves_branch_by_not_deleting_it() {
        let command = build_worktree_remove_command(
            Path::new("/repo/zynk"),
            Path::new("/w/zynk/issue-137"),
            false,
        );
        assert_eq!(command.program, "git");
        assert_eq!(
            command.args,
            vec![
                "-C",
                "/repo/zynk",
                "worktree",
                "remove",
                "/w/zynk/issue-137"
            ]
        );
    }

    #[test]
    fn forced_worktree_remove_command_uses_git_force_flag() {
        let command = build_worktree_remove_command(
            Path::new("/repo/zynk"),
            Path::new("/w/zynk/issue-137"),
            true,
        );
        assert_eq!(
            command.args,
            vec![
                "-C",
                "/repo/zynk",
                "worktree",
                "remove",
                "--force",
                "/w/zynk/issue-137"
            ]
        );
    }

    #[test]
    fn dirty_remove_error_detection_matches_git_force_hint() {
        assert!(is_dirty_worktree_remove_error(
            "fatal: '/w/zynk' contains modified or untracked files, use --force to delete it"
        ));
        assert!(!is_dirty_worktree_remove_error(
            "fatal: '/w/zynk' is a missing but already registered worktree"
        ));
        assert!(!is_dirty_worktree_remove_error(
            "fatal: '/w/zynk' contains a locked worktree, use --force only if you know why"
        ));
    }

    #[test]
    fn worktree_add_command_creates_new_branch_from_base() {
        let command = build_worktree_add_new_branch_command(
            Path::new("/repo/zynk"),
            Path::new("/w/zynk/worktree-brave-river"),
            "worktree/brave-river",
            "HEAD",
        );
        assert_eq!(command.program, "git");
        assert_eq!(
            command.args,
            vec![
                "-C",
                "/repo/zynk",
                "worktree",
                "add",
                "-b",
                "worktree/brave-river",
                "/w/zynk/worktree-brave-river",
                "HEAD"
            ]
        );
    }

    #[test]
    fn worktree_add_command_checks_out_existing_branch() {
        let command = build_worktree_add_existing_branch_command(
            Path::new("/repo/zynk"),
            Path::new("/w/zynk/worktree-brave-river"),
            "worktree/brave-river",
        );
        assert_eq!(command.program, "git");
        assert_eq!(
            command.args,
            vec![
                "-C",
                "/repo/zynk",
                "worktree",
                "add",
                "/w/zynk/worktree-brave-river",
                "worktree/brave-river"
            ]
        );
    }

    #[test]
    fn run_worktree_add_and_remove_create_and_delete_checkout() {
        let repo = create_committed_repo("worktree-run-repo");
        let checkout = unique_temp_path("worktree-run-checkout");
        let branch = "worktree/test-create-remove";

        let add = build_worktree_add_new_branch_command(&repo, &checkout, branch, "HEAD");
        run_worktree_command(&add).unwrap();

        assert!(checkout.join("README.md").exists());
        let branch_name = fixture_git_command()
            .arg("-C")
            .arg(&checkout)
            .args(["branch", "--show-current"])
            .output()
            .unwrap();
        assert!(branch_name.status.success());
        assert_eq!(
            String::from_utf8(branch_name.stdout).unwrap().trim(),
            branch
        );

        let remove = build_worktree_remove_command(&repo, &checkout, false);
        run_worktree_command(&remove).unwrap();
        assert!(!checkout.exists());

        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn forced_worktree_remove_recovers_leftover_unregistered_checkout() {
        let repo = create_committed_repo("worktree-recovery-repo");
        let checkout = unique_temp_path("worktree-recovery-checkout");
        let branch = "worktree/recovery";

        let add = build_worktree_add_new_branch_command(&repo, &checkout, branch, "HEAD");
        run_worktree_command(&add).unwrap();
        let remove = build_worktree_remove_command(&repo, &checkout, true);
        run_worktree_command(&remove).unwrap();
        std::fs::create_dir_all(&checkout).unwrap();
        let stale_admin_dir = git_common_worktrees_dir(&repo).unwrap().join("stale");
        std::fs::write(
            checkout.join(".git"),
            format!("gitdir: {}\n", stale_admin_dir.display()),
        )
        .unwrap();
        std::fs::write(checkout.join("leftover"), "leftover\n").unwrap();

        run_worktree_remove_command_with_recovery(&remove, &repo, &checkout, true).unwrap();

        assert!(!checkout.exists());
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn forced_worktree_remove_recovery_keeps_unrelated_replacement_directory() {
        let repo = create_committed_repo("worktree-recovery-unrelated-repo");
        let checkout = unique_temp_path("worktree-recovery-unrelated-checkout");
        let branch = "worktree/recovery-unrelated";

        let add = build_worktree_add_new_branch_command(&repo, &checkout, branch, "HEAD");
        run_worktree_command(&add).unwrap();
        let remove = build_worktree_remove_command(&repo, &checkout, true);
        run_worktree_command(&remove).unwrap();
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join("unrelated"), "do not delete\n").unwrap();

        let err = run_worktree_remove_command_with_recovery(&remove, &repo, &checkout, true)
            .expect_err("unrelated replacement directory should not be removed");

        assert!(is_not_working_tree_remove_error(&err));
        assert!(checkout.join("unrelated").exists());
        let _ = std::fs::remove_dir_all(checkout);
        let _ = std::fs::remove_dir_all(repo);
    }

    /// Set `GIT_DIR` for the duration of a test and restore the previous value on drop.
    /// This is the arbiter's trigger: with `GIT_DIR` exported, `git init` initialises the
    /// directory it names and leaves `<fixture>/.git` absent while still exiting 0.
    struct InheritedGitDir(Option<std::ffi::OsString>);

    impl InheritedGitDir {
        fn set(value: &Path) -> Self {
            let previous = std::env::var_os("GIT_DIR");
            std::env::set_var("GIT_DIR", value);
            Self(previous)
        }
    }

    impl Drop for InheritedGitDir {
        fn drop(&mut self) {
            match self.0.take() {
                Some(previous) => std::env::set_var("GIT_DIR", previous),
                None => std::env::remove_var("GIT_DIR"),
            }
        }
    }

    /// A throwaway outer repository with an un-initialised child directory inside it —
    /// the exact shape in which a fixture identity write escapes into a real checkout.
    fn outer_repo_with_bare_child(name: &str) -> (PathBuf, PathBuf) {
        let outer = unique_temp_path(name);
        std::fs::create_dir_all(&outer).unwrap();
        run_git(&outer, &["init", "--quiet"]);
        let child = outer.join("fixture");
        std::fs::create_dir_all(&child).unwrap();
        (outer, child)
    }

    fn outer_config(outer: &Path) -> String {
        std::fs::read_to_string(outer.join(".git/config")).unwrap()
    }

    #[test]
    fn fixture_identity_write_cannot_escape_into_a_parent_repository() {
        let (outer, child) = outer_repo_with_bare_child("worktree-containment-refuse");
        let _git_dir = InheritedGitDir::set(&outer.join(".git"));

        let seeded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            set_repo_identity(&child);
        }));

        let config = outer_config(&outer);
        drop(_git_dir);
        let _ = std::fs::remove_dir_all(&outer);

        assert!(
            seeded.is_err(),
            "seeding an un-initialised fixture must abort the test, not write git config"
        );
        assert!(
            !config.contains("zynk@example.invalid"),
            "fixture identity escaped into the parent repository's config:\n{config}"
        );
    }

    #[test]
    fn fixture_repo_creation_ignores_an_inherited_git_dir() {
        let (outer, child) = outer_repo_with_bare_child("worktree-containment-scrub");
        let _git_dir = InheritedGitDir::set(&outer.join(".git"));

        run_git(&child, &["init", "--quiet"]);
        let child_is_a_repo = child.join(".git").exists();

        let config = outer_config(&outer);
        drop(_git_dir);
        let _ = std::fs::remove_dir_all(&outer);

        assert!(
            child_is_a_repo,
            "an inherited GIT_DIR silently redirected the fixture's `git init`"
        );
        assert!(
            !config.contains("zynk@example.invalid"),
            "fixture writes escaped into the parent repository's config:\n{config}"
        );
    }
}
