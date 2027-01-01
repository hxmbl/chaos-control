//! `chaos-control init`: the first-run check and launch path (STRM-1006).
//!
//! One command in a repo gets a newcomer from a downloaded build to an agent
//! replying in `#main`:
//!
//! - `chaos-control init` checks the folder (a git repo, a coding-agent
//!   harness installed, the `agents.json` roster, `.chaos/` Git-exclude
//!   rules), prints what it found and the next steps, then opens Chaos
//!   Control on that folder as the project.
//! - `chaos-control init --check` prints the same report and exits without
//!   launching: `0` when ready, `1` when a prerequisite is missing.
//!
//! It is read-only: it never writes `.chaos/`, `agents.json` or Git ignore
//! rules. The app creates the project on open and the user applies the
//! recommended ignore rules themselves (same contract as the app's own
//! project check).

use std::path::{Path, PathBuf};

use chaos_core::harness::DetectEnv;

use crate::agents::{self, AgentsConfig};
use crate::project;

pub const USAGE: &str = "\
Usage: chaos-control init [--check] [folder]

Checks that this folder is ready to open as a Chaos Control project, then
opens the app on it. Defaults to the current directory.

Options:
  --check     print the report and exit without launching (exit 1 if not ready)
  -h, --help  show this help

The check covers: a git repository, at least one installed coding-agent
harness, the agents.json roster, and the recommended .chaos/ Git-exclude
rules. It never edits your Git config, ignore files or agents.json.";

/// Parsed command-line options for `chaos-control init`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub folder: PathBuf,
    /// `--check`: report only, do not launch the app.
    pub check: bool,
}

/// What `init`'s arguments asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    Run(Options),
    Help,
}

/// Parses the arguments after the `init` subcommand. `cwd` resolves a relative
/// folder path (and is the default folder).
pub fn parse_args(args: &[String], cwd: &Path) -> Result<Parsed, String> {
    let mut check = false;
    let mut folder: Option<&str> = None;
    for arg in args {
        match arg.as_str() {
            "--check" => check = true,
            "-h" | "--help" => return Ok(Parsed::Help),
            other if other.starts_with('-') => {
                return Err(format!("unknown option: {other}"));
            }
            other => {
                if folder.replace(other).is_some() {
                    return Err("init takes at most one folder path".into());
                }
            }
        }
    }
    let folder = match folder {
        None | Some(".") => cwd.to_path_buf(),
        Some(path) => cwd.join(path),
    };
    Ok(Parsed::Run(Options { folder, check }))
}

/// Environment facts gathered before the folder checks are rendered.
pub struct Inputs {
    pub agents_file: PathBuf,
    /// `None`: no agents file yet; `Err`: unreadable or invalid JSON.
    pub config: Result<Option<AgentsConfig>, String>,
    /// Harness display name and launch command for each available harness.
    pub harnesses: Vec<(String, PathBuf)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub level: Level,
    pub text: String,
    pub detail: Vec<String>,
}

impl Check {
    fn ok(text: impl Into<String>) -> Self {
        Check {
            level: Level::Ok,
            text: text.into(),
            detail: Vec::new(),
        }
    }

    fn warn(text: impl Into<String>, detail: Vec<String>) -> Self {
        Check {
            level: Level::Warn,
            text: text.into(),
            detail,
        }
    }

    fn fail(text: impl Into<String>, detail: Vec<String>) -> Self {
        Check {
            level: Level::Fail,
            text: text.into(),
            detail,
        }
    }
}

/// The result of `chaos-control init`'s checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub folder: PathBuf,
    pub name: String,
    pub checks: Vec<Check>,
    pub next_steps: Vec<String>,
}

impl Report {
    /// Ready to open: no check failed. Warnings (missing roster, Git-exclude
    /// advice, not a git repo) do not block opening the app.
    pub fn ready(&self) -> bool {
        !self.checks.iter().any(|c| c.level == Level::Fail)
    }
}

/// Runs the real checks for `folder`: reads `$CHAOS_CONTROL_AGENTS` (or
/// `<data>/agents.json`), detects harnesses and inspects the folder.
pub fn run(folder: &Path) -> Report {
    let agents_file = agents::agents_file();
    let config = read_config(&agents_file);
    let env = DetectEnv::from_process();
    let harnesses = agents::harnesses(&detect_config(&config), &env)
        .into_iter()
        .map(|h| (h.preset.name.to_string(), h.command.clone()))
        .collect();
    evaluate(
        folder,
        Inputs {
            agents_file,
            config,
            harnesses,
        },
    )
}

/// The harness-detection config `init` uses: the loaded file when it is
/// valid, else the same defaults the app uses with no file (`detect: true`).
fn detect_config(config: &Result<Option<AgentsConfig>, String>) -> AgentsConfig {
    match config {
        Ok(Some(loaded)) => loaded.clone(),
        _ => AgentsConfig {
            detect: true,
            ..AgentsConfig::default()
        },
    }
}

fn read_config(path: &Path) -> Result<Option<AgentsConfig>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| format!("{} is not valid JSON: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read {}: {e}", path.display())),
    }
}

fn is_git_repo(folder: &Path) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(["rev-parse", "--is-inside-work-tree"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(std::process::Stdio::null())
        .output()
        .map(|out| out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true")
        .unwrap_or(false)
}

/// The roster names from the loaded config: `members` first, then the legacy
/// `agents` entries.
fn roster_names(config: &AgentsConfig) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(members) = &config.members {
        for member in members {
            names.push(format!(
                "{} via {}",
                agents::entry_name(member),
                member.harness
            ));
        }
    }
    for agent in &config.agents {
        let name = agent.name.as_deref().unwrap_or(agent.handle.as_str());
        names.push(format!("{name} (@{})", agent.handle));
    }
    names
}

/// Evaluates the folder and environment facts into a [`Report`]. Reads the
/// folder's Git state (read-only); never writes anything.
pub fn evaluate(folder: &Path, inputs: Inputs) -> Report {
    let mut checks = Vec::new();
    let name = project::folder_name(folder);
    let exists = folder.is_dir();

    if exists {
        checks.push(Check::ok(format!("Project folder: {}", folder.display())));
    } else if folder.exists() {
        checks.push(Check::fail(
            format!("Not a folder: {}", folder.display()),
            Vec::new(),
        ));
    } else {
        checks.push(Check::fail(
            format!("Folder does not exist: {}", folder.display()),
            Vec::new(),
        ));
    }

    if exists {
        if is_git_repo(folder) {
            checks.push(Check::ok("git repository"));
            let local_exposed = !project::local_state_is_excluded(folder);
            let knowledge_hidden = project::knowledge_notes_are_excluded(folder);
            if local_exposed || knowledge_hidden {
                let mut detail = Vec::new();
                if local_exposed {
                    detail.push(
                        "Local .chaos/ state (.chaos/project.toml, .chaos/worktrees) is not \
                         git-excluded."
                            .into(),
                    );
                }
                if knowledge_hidden {
                    detail.push(
                        ".chaos/knowledge/ notes are git-ignored but are meant to be shared \
                         with the repo (a blanket .chaos/ rule cannot be negated)."
                            .into(),
                    );
                }
                detail.push(
                    "Add these lines to .git/info/exclude (local) or .gitignore (shared):".into(),
                );
                detail.extend(
                    project::RECOMMENDED_EXCLUDE_RULES
                        .lines()
                        .map(|line| format!("  {line}")),
                );
                detail.push("Chaos Control never edits your Git config or ignore files.".into());
                checks.push(Check::warn(
                    "Git ignore rules for .chaos/ need attention",
                    detail,
                ));
            } else {
                checks.push(Check::ok(
                    "Local .chaos/ state is git-excluded and .chaos/knowledge/ stays shareable",
                ));
            }
        } else {
            checks.push(Check::warn(
                "Not a git repository - Chaos Control works in any folder, but a repo is the \
                 usual setup (and git is needed for worktrees)",
                Vec::new(),
            ));
        }
    }

    if inputs.harnesses.is_empty() {
        checks.push(Check::fail(
            "No coding-agent harness found",
            vec![
                "Install at least one coding agent and sign in with your own account: \
                 Claude Code, Codex, OpenCode, Mistral Vibe, Copilot CLI, Cursor, Gemini CLI, \
                 Devin, Kiro CLI, Antigravity, Grok Build or fx."
                    .into(),
                "Harness commands and detection are listed in docs/agent-adapters.md.".into(),
                "Then run `chaos-control init` again.".into(),
            ],
        ));
    } else {
        let names: Vec<&str> = inputs
            .harnesses
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        let count = names.len();
        let text = if count == 1 {
            format!("1 harness installed: {}", names[0])
        } else {
            format!("{count} harnesses installed: {}", names.join(", "))
        };
        checks.push(Check {
            level: Level::Ok,
            text,
            detail: inputs
                .harnesses
                .iter()
                .map(|(name, command)| format!("{name}: {}", command.display()))
                .collect(),
        });
    }

    let mut roster = Vec::new();
    let mut config_problem = false;
    match &inputs.config {
        Err(error) => {
            config_problem = true;
            checks.push(Check::fail(
                format!("agents.json is unusable: {error}"),
                vec![format!(
                    "Fix or remove {} and run `chaos-control init` again.",
                    inputs.agents_file.display()
                )],
            ));
        }
        Ok(Some(config)) => roster = roster_names(config),
        Ok(None) => {}
    }
    if !config_problem {
        if roster.is_empty() {
            let detail = if inputs.config.as_ref().is_ok_and(|c| c.is_some()) {
                vec![format!(
                    "Add one in the app: Agent Status > Add a model (or list it under \"members\" \
                     in {}).",
                    inputs.agents_file.display()
                )]
            } else {
                vec![format!(
                    "No {} yet: the app writes it when you add a model in Agent Status > Add a \
                     model.",
                    inputs.agents_file.display()
                )]
            };
            checks.push(Check::warn("Roster: no models yet", detail));
        } else {
            checks.push(Check::ok(format!(
                "Roster: {} model{} configured ({})",
                roster.len(),
                if roster.len() == 1 { "" } else { "s" },
                roster.join(", ")
            )));
        }
    }

    let mut next_steps = Vec::new();
    if !exists {
        next_steps.push(
            "Create the folder, or pass the repo path: `chaos-control init /path/to/repo`.".into(),
        );
    }
    if config_problem {
        next_steps.push(format!(
            "Fix or remove {} and run `chaos-control init` again.",
            inputs.agents_file.display()
        ));
    }
    if exists && inputs.harnesses.is_empty() {
        next_steps.push(
            "Install and sign in to a coding agent, then run `chaos-control init` again.".into(),
        );
    }
    if exists && !config_problem && !inputs.harnesses.is_empty() {
        if roster.is_empty() {
            next_steps.push(
                "Add a model in the app: Agent Status > Add a model (or edit \"members\" in \
                 agents.json)."
                    .into(),
            );
        }
        next_steps.push(
            "Say hello in #main and @mention the agent, e.g. `@agent hello` - the first \
             mention wakes it."
                .into(),
        );
        next_steps.push(
            "Your agents use your own installs and sign-ins; make sure the one you add is \
             signed in."
                .into(),
        );
    }

    Report {
        folder: folder.to_path_buf(),
        name,
        checks,
        next_steps,
    }
}

/// Renders a report as plain text (no colour or terminal escapes).
pub fn render(report: &Report) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Chaos Control init: {} ({})\n\n",
        report.folder.display(),
        report.name
    ));
    for check in &report.checks {
        let tag = match check.level {
            Level::Ok => "ok  ",
            Level::Warn => "warn",
            Level::Fail => "fail",
        };
        out.push_str(&format!("  [{tag}] {}\n", check.text));
        for line in &check.detail {
            out.push_str(&format!("         {line}\n"));
        }
    }
    out.push('\n');
    if report.next_steps.is_empty() {
        out.push_str(
            "Next steps: none - fix the failures above and run `chaos-control init` again.\n",
        );
    } else {
        out.push_str("Next steps:\n");
        for (i, step) in report.next_steps.iter().enumerate() {
            out.push_str(&format!("  {}. {step}\n", i + 1));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cc-init-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A temp git repo isolated from developer-wide ignores, like the
    /// project.rs tests.
    fn git_repo(name: &str, exclude_rules: &str) -> PathBuf {
        let repo = temp(name);
        let init = std::process::Command::new("git")
            .current_dir(&repo)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .args(["init", "--quiet", "--template="])
            .output()
            .unwrap();
        assert!(init.status.success(), "git init");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let cfg = std::process::Command::new("git")
            .current_dir(&repo)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .args(["config", "core.excludesFile", ""])
            .output()
            .unwrap();
        assert!(cfg.status.success(), "git config core.excludesFile");
        std::fs::write(repo.join(".git/info/exclude"), exclude_rules).unwrap();
        repo
    }

    fn config(json: &str) -> AgentsConfig {
        serde_json::from_str(json).unwrap()
    }

    fn ok_inputs(repo: &Path, json: Option<&str>) -> Inputs {
        Inputs {
            agents_file: repo.join("agents.json"),
            config: Ok(json.map(config)),
            harnesses: vec![("Codex".into(), PathBuf::from("/opt/codex-acp"))],
        }
    }

    #[test]
    fn parse_args_defaults_to_cwd_and_accepts_check_and_path() {
        let cwd = Path::new("/work");
        assert_eq!(
            parse_args(&[], cwd).unwrap(),
            Parsed::Run(Options {
                folder: PathBuf::from("/work"),
                check: false,
            })
        );
        assert_eq!(
            parse_args(&["--check".into(), "repo".into()], cwd).unwrap(),
            Parsed::Run(Options {
                folder: PathBuf::from("/work/repo"),
                check: true,
            })
        );
        assert_eq!(
            parse_args(&[".".into()], cwd).unwrap(),
            Parsed::Run(Options {
                folder: PathBuf::from("/work"),
                check: false,
            })
        );
        assert_eq!(
            parse_args(&["/abs/repo".into()], cwd).unwrap(),
            Parsed::Run(Options {
                folder: PathBuf::from("/abs/repo"),
                check: false,
            })
        );
        assert_eq!(parse_args(&["--help".into()], cwd).unwrap(), Parsed::Help);
        assert!(parse_args(&["--nope".into()], cwd).is_err());
        assert!(parse_args(&["a".into(), "b".into()], cwd).is_err());
    }

    #[test]
    fn missing_folder_is_not_ready() {
        let root = temp("missing-parent");
        let folder = root.join("does-not-exist");
        let report = evaluate(&folder, ok_inputs(&root, None));
        assert!(!report.ready());
        let out = render(&report);
        assert!(out.contains("[fail] Folder does not exist"), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_harness_is_not_ready_and_tells_how_to_install() {
        let repo = git_repo(
            "no-harness",
            &format!("{}\n", project::RECOMMENDED_EXCLUDE_RULES),
        );
        let report = evaluate(
            &repo,
            Inputs {
                agents_file: repo.join("agents.json"),
                config: Ok(None),
                harnesses: Vec::new(),
            },
        );
        assert!(!report.ready());
        let out = render(&report);
        assert!(
            out.contains("[fail] No coding-agent harness found"),
            "{out}"
        );
        assert!(
            out.contains("Install and sign in to a coding agent"),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn ready_with_harness_and_empty_roster_prints_next_steps() {
        let repo = git_repo(
            "ready",
            &format!("{}\n", project::RECOMMENDED_EXCLUDE_RULES),
        );
        let report = evaluate(&repo, ok_inputs(&repo, None));
        assert!(report.ready());
        let out = render(&report);
        assert!(out.contains("[ok  ] git repository"), "{out}");
        assert!(out.contains("Local .chaos/ state is git-excluded"), "{out}");
        assert!(out.contains("[ok  ] 1 harness installed: Codex"), "{out}");
        assert!(out.contains("Codex: /opt/codex-acp"), "{out}");
        assert!(out.contains("[warn] Roster: no models yet"), "{out}");
        assert!(out.contains("Add a model"), "{out}");
        assert!(out.contains("@mention the agent"), "{out}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn roster_lists_members_and_legacy_agents() {
        let repo = git_repo(
            "roster",
            &format!("{}\n", project::RECOMMENDED_EXCLUDE_RULES),
        );
        let report = evaluate(
            &repo,
            ok_inputs(
                &repo,
                Some(
                    r##"{
                      "detect": true,
                      "members": [
                        { "harness": "codex", "model": "gpt-6.1-sol", "name": "GPT-6.1 Sol" },
                        { "harness": "fx" }
                      ],
                      "agents": [
                        { "handle": "claude", "name": "Claude Code", "command": "/bin/claude" }
                      ]
                    }"##,
                ),
            ),
        );
        assert!(report.ready());
        let out = render(&report);
        assert!(out.contains("[ok  ] Roster: 3 models configured"), "{out}");
        assert!(out.contains("GPT-6.1 Sol via codex"), "{out}");
        assert!(out.contains("fx default via fx"), "{out}");
        assert!(out.contains("Claude Code (@claude)"), "{out}");
        assert!(!out.contains("Roster: no models yet"), "{out}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn invalid_agents_json_is_not_ready() {
        let repo = git_repo(
            "bad-config",
            &format!("{}\n", project::RECOMMENDED_EXCLUDE_RULES),
        );
        let report = evaluate(
            &repo,
            Inputs {
                agents_file: repo.join("agents.json"),
                config: Err("agents.json is not valid JSON: expected value".into()),
                harnesses: vec![("Codex".into(), PathBuf::from("/opt/codex-acp"))],
            },
        );
        assert!(!report.ready());
        let out = render(&report);
        assert!(out.contains("[fail] agents.json is unusable"), "{out}");
        assert!(out.contains("expected value"), "{out}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn git_exclude_advice_lists_rules_and_never_writes_git_files() {
        let repo = git_repo("exclude-advice", "");
        let report = evaluate(&repo, ok_inputs(&repo, None));
        assert!(report.ready());
        let out = render(&report);
        assert!(
            out.contains("[warn] Git ignore rules for .chaos/ need attention"),
            "{out}"
        );
        assert!(out.contains(".chaos/project.toml"), "{out}");
        assert!(
            out.contains(&format!(
                "  {}",
                project::RECOMMENDED_EXCLUDE_RULES.lines().next().unwrap()
            )),
            "{out}"
        );
        // Read-only: the repo's exclude file is untouched.
        assert_eq!(
            std::fs::read_to_string(repo.join(".git/info/exclude")).unwrap(),
            ""
        );
        // A blanket .chaos/ rule hides knowledge notes; both problems are named.
        std::fs::write(repo.join(".git/info/exclude"), ".chaos/\n").unwrap();
        let report = evaluate(&repo, ok_inputs(&repo, None));
        let out = render(&report);
        assert!(
            out.contains(".chaos/knowledge/ notes are git-ignored"),
            "{out}"
        );
        // Applying the recommended rules clears the warning.
        std::fs::write(
            repo.join(".git/info/exclude"),
            format!("{}\n", project::RECOMMENDED_EXCLUDE_RULES),
        )
        .unwrap();
        let report = evaluate(&repo, ok_inputs(&repo, None));
        let out = render(&report);
        assert!(!out.contains("need attention"), "{out}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn non_git_folder_is_a_warning_not_a_failure() {
        let folder = temp("non-git");
        let report = evaluate(&folder, ok_inputs(&folder, None));
        assert!(report.ready(), "a plain folder still opens");
        let out = render(&report);
        assert!(out.contains("[warn] Not a git repository"), "{out}");
        let _ = std::fs::remove_dir_all(&folder);
    }
}
