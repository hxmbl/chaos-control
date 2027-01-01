//! The link between the app and `chaos-core`, the agent runtime.
//!
//! Core starts when an `agents.json` exists **or** at least one harness is
//! installed (auto-detection, `chaos_core::harness`). It runs in-process on
//! its own small tokio runtime; the GPUI side talks to it through the
//! cloneable [`Core`] handle and hears back through [`CoreEvent`]s (see
//! `ChatStore::attach_core`). Nothing here holds room policy: that all lives
//! in core (`docs/agents.md`).
//!
//! Where things live:
//! - data directory: `$CHAOS_CONTROL_DATA`, else the platform data dir
//!   (`~/Library/Application Support/Chaos Control` on macOS,
//!   `$XDG_DATA_HOME/chaos-control` or `~/.local/share/chaos-control` elsewhere);
//! - agents file: `$CHAOS_CONTROL_AGENTS`, else `<data>/agents.json`;
//! - database: `<data>/core.sqlite`.
//!
//! # Members are models
//!
//! A chat member is a model running through a harness (Codex, fx, Vibe,
//! Claude Code, ...). The roster is `agents.json`'s `members` list, loaded at
//! every start and written back whenever the user adds or removes a model in
//! Agent Status (`agents_file`). When the file has no `members` yet, the
//! first project to open gets an empty roster (or the roster core already
//! kept from before is carried over), and the result is written to the file.
//! Models are added by the user, not auto-seeded from detected harnesses.
//!
//! A member whose harness isn't installed is left out of the room (it is not
//! in Agent Status and nobody can wake it) but stays in `agents.json`: the
//! model picker lists it greyed as "not installed", and it comes back by
//! itself at the first start after its harness is installed.
//!
//! # `agents.json` (optional)
//!
//! ```json
//! {
//!   "human": { "handle": "hx", "name": "Hx" },
//!   "detect": true,
//!   "harnesses": {
//!     "codex": { "command": "/opt/codex-acp/bin/codex-acp" },
//!     "fx": { "env": { "FX_LOG": "warn" } }
//!   },
//!   "members": [
//!     { "harness": "codex", "model": "gpt-6.1-sol", "name": "GPT-6.1 Sol" },
//!     { "harness": "fx", "model": "anthropic/claude-opus-5.5" }
//!   ],
//!   "agents": [{
//!     "handle": "claude", "name": "Claude Code", "brand": "claude",
//!     "command": "npx", "args": ["-y", "@agentclientprotocol/claude-agent-acp@0.99.1"]
//!   }]
//! }
//! ```
//!
//! - `detect` (default `true`; `CHAOS_CONTROL_DETECT=0` also turns it off):
//!   look for installed harnesses.
//! - `harnesses`: per-preset overrides (`command`, `args`, `env`, `record`,
//!   `acp_v2`, `chat_tools`). A harness with a `command` here counts as
//!   installed even if detection did not find it.
//! - `members`: the roster, loaded at every start. The app keeps it current:
//!   adding or removing a model rewrites this list (other keys are kept).
//! - `agents`: the original shape (one ACP command per agent, `brand` only
//!   picks the icon). Still loads unchanged; such agents are not on the
//!   roster and can't be removed from the app.
//!
//! `record` appends every ACP frame as NDJSON `{dir, frame}` (the replay
//! fixture format). `chat_tools` is `"auto"` (HTTP when the agent offers it,
//! else the stdio bridge) or `"stdio"`. ACP agents still use their native
//! permission settings; native OpenCode v2 permission asks are shown to the
//! user for a provider-supported decision. Older `runs_in` / `approval` keys
//! are ignored.
//!
//! An `agents` entry may also set `ping_answer_reactions`: that agent's own
//! list of reactions that answer a ping, over the project's (Settings) and
//! the default (✅ 👍): emoji, `:shortcodes:`, or `"*"` for any emoji but 👀
//! (which never answers). A list with junk in it is skipped with a message
//! naming each bad entry, and the agent uses the project's list.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use chaos_core::{
    acp::{AcpAdapter, ChatToolsPreference, SpawnTransport},
    adapter::{AgentAdapter, BridgeCommand},
    engine::CoreEvent,
    harness::{self, AdapterOptions, DetectEnv, HarnessPreset},
    host::{AgentSpec, Core, HostConfig, MemberSpec, StartError, SystemClock},
    model_cache::{self, CachedModels},
    reaction::PingAnswers,
    roster::ModelMember,
    types::{Channel, ChannelId, MemberId, Project, ProjectId},
};
use model::Brand;
use serde::Deserialize;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::{
    agents_file, profile,
    project::{self, Confirm, FileState, Known, Plan, Target},
    recents,
};

#[derive(Debug, Default, Deserialize, Clone)]
pub struct AgentsConfig {
    #[serde(default)]
    pub human: HumanConfig,
    #[serde(default = "yes")]
    pub detect: bool,
    #[serde(default)]
    pub harnesses: HashMap<String, HarnessOverride>,
    #[serde(default)]
    pub members: Option<Vec<MemberConfig>>,
    #[serde(default)]
    pub agents: Vec<AgentConfig>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct HumanConfig {
    pub handle: String,
    pub name: String,
}

impl Default for HumanConfig {
    fn default() -> Self {
        HumanConfig {
            handle: "hx".into(),
            name: "Hx".into(),
        }
    }
}

/// Overrides for one preset harness.
#[derive(Debug, Default, Deserialize, Clone)]
pub struct HarnessOverride {
    pub command: Option<PathBuf>,
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    pub record: Option<PathBuf>,
    #[serde(default = "yes")]
    pub acp_v2: bool,
    #[serde(default)]
    pub chat_tools: ChatTools,
    /// Use the native OpenCode v2 server adapter instead of ACP for this harness
    /// (STRM-612). Defaults to enabled for opencode unless explicitly disabled.
    #[serde(default)]
    pub native_opencode_v2: Option<bool>,
    /// Native OpenCode v2: connect to this server URL instead of starting one.
    pub server_url: Option<String>,
    /// Native OpenCode v2: HTTP basic auth password (user `opencode`).
    pub server_password: Option<String>,
}

/// One member of the roster.
#[derive(Clone, Debug, Deserialize)]
pub struct MemberConfig {
    pub harness: String,
    /// The harness's model id; absent runs its default model.
    pub model: Option<String>,
    /// Display name; defaults to the model id (or "<harness> default").
    pub name: Option<String>,
    pub cwd: Option<PathBuf>,
}

/// The original shape: one ACP command per agent.
#[derive(Debug, Clone, Deserialize)]
pub struct AgentConfig {
    pub handle: String,
    pub name: Option<String>,
    pub brand: Option<String>,
    pub command: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    pub cwd: Option<PathBuf>,
    pub record: Option<PathBuf>,
    #[serde(default = "yes")]
    pub acp_v2: bool,
    #[serde(default)]
    pub chat_tools: ChatTools,
    /// This agent's own reactions that answer a ping (see the module docs).
    #[serde(default)]
    pub ping_answer_reactions: Option<Vec<String>>,
}

impl AgentConfig {
    /// The agent's own ping-answer list, validated like the project's.
    pub fn ping_answers(&self) -> Result<Option<PingAnswers>, String> {
        self.ping_answer_reactions
            .as_deref()
            .map(PingAnswers::parse)
            .transpose()
            .map_err(|e| format!("@{}: {e}", self.handle))
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Default, Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum ChatTools {
    #[default]
    Auto,
    Stdio,
}

impl ChatTools {
    fn preference(self) -> ChatToolsPreference {
        match self {
            ChatTools::Auto => ChatToolsPreference::Auto,
            ChatTools::Stdio => ChatToolsPreference::StdioBridge,
        }
    }
}

/// An installed (or configured) harness this run can start.
#[derive(Clone, Debug)]
pub struct Harness {
    pub preset: &'static HarnessPreset,
    /// Protocol/driver for this harness instance (may differ from the preset
    /// when explicitly overridden, e.g. native OpenCode v2).
    pub transport: harness::Transport,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub opts: AdapterOptions,
}

impl Harness {
    /// The adapter for one member running `model` on this harness.
    pub fn adapter(&self, model: Option<&str>) -> Arc<dyn AgentAdapter> {
        let opts = self.preset.with_launch_env(self.opts.clone());
        harness::adapter_for(
            self.preset.id,
            self.transport,
            self.command.clone(),
            self.args.clone(),
            model.map(Arc::from),
            opts,
        )
    }

    pub fn brand(&self) -> Brand {
        parse_brand(Some(self.preset.icon))
    }

    /// The harness's version as the model cache keys it (read from its
    /// launch command, never by running it; see `model_cache::version_of`).
    pub fn version(&self) -> String {
        model_cache::version_of(&self.command, &self.args)
    }
}

/// A roster member whose harness isn't installed on this machine.
#[derive(Clone, Debug)]
pub struct DormantMember {
    /// The harness id as written in `agents.json` ("devin").
    pub harness: Arc<str>,
    /// Its display name ("Devin CLI"), or the id for a harness this build
    /// doesn't know.
    pub harness_name: Arc<str>,
    pub brand: Brand,
    pub model: Option<Arc<str>>,
    pub name: Arc<str>,
}

impl DormantMember {
    fn new(m: &MemberConfig, name: &str) -> Self {
        let preset = harness::preset(&m.harness);
        DormantMember {
            harness: Arc::from(m.harness.as_str()),
            harness_name: Arc::from(preset.map_or(m.harness.as_str(), |p| p.name)),
            brand: parse_brand(preset.map(|p| p.icon)),
            model: m.model.as_deref().map(Arc::from),
            name: Arc::from(name),
        }
    }
}

/// Every harness this run can use: detected ones (unless detection is off)
/// plus any with an explicit `command` override, in preset order.
pub fn harnesses(config: &AgentsConfig, env: &DetectEnv) -> Vec<Harness> {
    let detect = config.detect && std::env::var("CHAOS_CONTROL_DETECT").as_deref() != Ok("0");
    harness::PRESETS
        .iter()
        .filter_map(|preset| {
            let o = config.harnesses.get(preset.id);
            let found = detect.then(|| harness::detect_one(preset, env)).flatten();
            let (command, args) = match (o.and_then(|o| o.command.clone()), found) {
                (Some(command), _) => {
                    let args = o.and_then(|o| o.args.clone()).unwrap_or_else(|| {
                        preset.launch.args.iter().map(|a| a.to_string()).collect()
                    });
                    (command, args)
                }
                (None, Some(d)) => (d.command, o.and_then(|o| o.args.clone()).unwrap_or(d.args)),
                (None, None) => return None,
            };
            let native_opencode_v2 = o
                .and_then(|o| o.native_opencode_v2)
                .unwrap_or(preset.id == "opencode");
            let transport = if native_opencode_v2 {
                harness::Transport::OpenCodeV2
            } else {
                preset.transport
            };
            // When using native OpenCode v2, override args to "serve" instead of
            // the preset's ACP args ("acp"). If the override explicitly sets args,
            // those are respected (user can pass "serve" or custom flags).
            let args = if native_opencode_v2 && !o.as_ref().is_some_and(|o| o.args.is_some()) {
                vec!["serve".to_string()]
            } else {
                args
            };
            let opts = AdapterOptions {
                env: o
                    .map(|o| o.env.clone().into_iter().collect())
                    .unwrap_or_default(),
                record: o.and_then(|o| o.record.clone()),
                acp_v2: o.is_none_or(|o| o.acp_v2),
                chat_tools: o.map_or(ChatToolsPreference::Auto, |o| o.chat_tools.preference()),
                server_url: o.and_then(|o| o.server_url.clone()),
                server_password: o.and_then(|o| o.server_password.clone()),
            };
            Some(Harness {
                preset,
                transport,
                command,
                args,
                opts,
            })
        })
        .collect()
}

/// An agent core knows about, as the app shows it.
#[derive(Clone, Debug)]
pub struct LinkedAgent {
    pub member: MemberId,
    /// What people type after `@`.
    pub handle: Arc<str>,
    pub name: Arc<str>,
    /// The harness mark (or the agents.json `brand`).
    pub brand: Brand,
    /// The harness's name, for the tooltip ("via Codex").
    pub harness: Option<Arc<str>>,
    /// The harness preset id and the model id, for a model member.
    pub harness_id: Option<Arc<str>>,
    pub model: Option<Arc<str>>,
    /// On the project's roster (a model member), so the user can remove it.
    pub removable: bool,
}

/// Display label for a model member: `harness/model` (STRM-718).
///
/// `harness_id` is the preset id (e.g. `opencode`) and `model` is the stored
/// model id (`opencode/iceman-free` or
/// `opencode/openrouter/tencent/hy4-flash`). Only the model's own id is used,
/// so the label stays short enough for the sidebar; the provider tier lives in
/// the harness tooltip. `name` is the fallback when there is no model id.
pub fn display_model_label(harness_id: Option<&str>, model: Option<&str>, name: &str) -> Arc<str> {
    let Some(harness_id) = harness_id else {
        return Arc::from(name);
    };
    let raw = model
        .and_then(|id| id.rsplit('/').next())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| name.rsplit('/').next().unwrap_or(name));
    let segment = raw.trim().to_lowercase().replace(' ', "-");
    if segment.is_empty() {
        return Arc::from(harness_id);
    }
    Arc::from(format!("{harness_id}/{segment}"))
}

/// Short, stable words for telling apart agents of the same harness and model.
const SHORT_ID_WORDS: [&str; 48] = [
    "otter", "heron", "marten", "falcon", "badger", "lynx", "finch", "moth", "whale", "raven",
    "beaver", "mink", "wren", "seal", "crane", "hare", "ibis", "stoat", "dove", "pike", "quail",
    "rook", "shrike", "vole", "newt", "gecko", "tern", "swift", "skink", "koala", "okapi", "tapir",
    "bison", "moose", "egret", "kite", "lark", "puffin", "gull", "eel", "trout", "perch", "carp",
    "bream", "orca", "dingo", "lemur", "civet",
];

/// Display labels for a project's agents, with a short suffix on the ones that
/// would otherwise read identically (STRM-753). The suffix is derived from the
/// member's unique handle, so it is stable across restarts; the word list is
/// walked on collision so two agents never end up with the same identifier.
pub fn unique_display_labels(agents: &[LinkedAgent]) -> Vec<Arc<str>> {
    let bases: Vec<Arc<str>> = agents
        .iter()
        .map(|a| display_model_label(a.harness_id.as_deref(), a.model.as_deref(), &a.name))
        .collect();

    let mut counts: HashMap<&str, usize> = HashMap::new();
    for base in &bases {
        *counts.entry(base.as_ref()).or_default() += 1;
    }

    let mut used: HashMap<&str, HashSet<String>> = HashMap::new();
    bases
        .iter()
        .zip(agents)
        .map(|(base, agent)| {
            if counts.get(base.as_ref()).copied().unwrap_or_default() < 2 {
                return base.clone();
            }
            let seen = used.entry(base.as_ref()).or_default();
            let start = (fnv1a(agent.handle.as_ref()) as usize) % SHORT_ID_WORDS.len();
            let word = (0..SHORT_ID_WORDS.len())
                .map(|step| SHORT_ID_WORDS[(start + step) % SHORT_ID_WORDS.len()])
                .find(|word| seen.insert((*word).to_string()))
                .unwrap_or("agent");
            Arc::from(format!("{base}/{word}"))
        })
        .collect()
}

/// FNV-1a: small, deterministic hash; uniqueness comes from the walk above.
fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

impl LinkedAgent {
    fn from_member(m: &ModelMember) -> Self {
        let preset = harness::preset(&m.harness);
        LinkedAgent {
            member: m.member.id,
            handle: m.member.handle.clone(),
            name: m.model_name.clone(),
            brand: parse_brand(preset.map(|p| p.icon)),
            harness: preset.map(|p| Arc::from(p.name)),
            harness_id: Some(m.harness.clone()),
            model: m.model.clone(),
            removable: true,
        }
    }
}

/// The project this run shows, as core has it.
#[derive(Clone, Debug)]
pub struct OpenProject {
    pub project: Project,
    /// Its #main, behind the app's #main.
    pub main: Channel,
    /// All its channels, in `::N` order.
    pub channels: Vec<Channel>,
    /// Every project core knows, for the picker.
    pub all: Vec<Project>,
}

/// A running core plus what the app needs to talk to it.
pub struct CoreLink {
    pub core: Core,
    /// The folder the open project is anchored to: the restored project's
    /// root, or the data dir when no project was restored (STRM-949). Never
    /// the launch directory.
    pub folder: PathBuf,
    /// The open project, if any. `None` means core is running with no project opened.
    pub open: Option<OpenProject>,
    /// Known projects for the picker when no project is open.
    pub known_projects: Vec<Project>,
    /// An identity question for the user (see `project::decide`), if the
    /// folder's file disagreed with what core remembers.
    pub confirm: Option<Confirm>,
    /// The human at this keyboard in the open project, if any.
    pub human: Option<MemberId>,
    /// The local human's handle, so their own `@handle` is highlighted in
    /// messages (STRM-685 follow-up). Suggestions stay agent-only.
    pub human_handle: Option<Arc<str>>,
    /// The local human's display name: their profile name when set, else the
    /// name from agents.json. Used wherever their messages are named.
    pub human_name: Arc<str>,
    /// The name from agents.json, kept so clearing the profile name has
    /// something to fall back to.
    pub human_name_fallback: Arc<str>,
    pub agents: Vec<LinkedAgent>,
    /// The harnesses this run can start, for the model picker.
    pub harnesses: Vec<Harness>,
    /// Roster members whose harness isn't installed: left out of the room,
    /// listed greyed in the model picker.
    pub dormant: Vec<DormantMember>,
    /// The file the roster is loaded from and written back to.
    pub agents_path: Arc<Path>,
    /// Where each harness's model list is cached (`model_cache`).
    pub model_cache_dir: PathBuf,
    /// The cached model list of each harness that has one, read at start.
    pub cached_models: HashMap<&'static str, CachedModels>,
    pub events: Option<UnboundedReceiver<CoreEvent>>,
    /// Keeps core's tasks alive for as long as the app holds the link.
    _runtime: Arc<tokio::runtime::Runtime>,
}

impl CoreLink {
    /// Core's channel behind the app's #main, if a project is open.
    pub fn main(&self) -> Option<ChannelId> {
        self.open.as_ref().map(|o| o.main.id)
    }

    pub fn harness(&self, id: &str) -> Option<&Harness> {
        self.harnesses.iter().find(|h| h.preset.id == id)
    }

    /// Updates this link with the result of opening a folder mid-session
    /// (STRM-950 New Chat directory confirm). Keeps the core, runtime,
    /// harnesses, agents_path, model cache and events receiver as they are;
    /// replaces the project-scoped fields.
    pub(crate) fn apply_opened_folder(&mut self, folder: PathBuf, opened: OpenedFolder) {
        self.folder = folder;
        self.known_projects = opened.open.all.clone();
        self.open = Some(opened.open);
        self.confirm = opened.confirm;
        self.human = opened.human;
        self.human_handle = Some(opened.human_handle);
        self.human_name = opened.human_name;
        self.human_name_fallback = opened.human_name_fallback;
        self.agents = opened.agents;
        self.dormant = opened.dormant;
    }
}

/// The result of opening a folder mid-session (STRM-950), bundled so the
/// caller doesn't pass ten separate values around.
pub(crate) struct OpenedFolder {
    pub open: OpenProject,
    pub confirm: Option<Confirm>,
    pub human: Option<MemberId>,
    pub agents: Vec<LinkedAgent>,
    pub dormant: Vec<DormantMember>,
    pub human_handle: Arc<str>,
    pub human_name: Arc<str>,
    pub human_name_fallback: Arc<str>,
}

pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CHAOS_CONTROL_DATA") {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    if cfg!(target_os = "macos") {
        return home.join("Library/Application Support/Chaos Control");
    }
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"))
        .join("chaos-control")
}

pub fn agents_file() -> PathBuf {
    std::env::var_os("CHAOS_CONTROL_AGENTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir().join("agents.json"))
}

pub fn parse_brand(name: Option<&str>) -> Brand {
    match name.map(str::to_ascii_lowercase).as_deref() {
        Some("claude") => Brand::Claude,
        Some("openai") | Some("codex") => Brand::OpenAi,
        Some("devin") => Brand::Devin,
        Some("copilot") | Some("github") => Brand::Copilot,
        Some("mistral") | Some("vibe") => Brand::Mistral,
        Some("zed") => Brand::Zed,
        Some("pi") => Brand::Pi,
        Some("vercel") | Some("fx") => Brand::Vercel,
        Some("gemini") => Brand::Gemini,
        Some("cursor") => Brand::Cursor,
        Some("kiro") => Brand::Kiro,
        Some("antigravity") => Brand::Antigravity,
        Some("grok") | Some("grok-build") | Some("xai") => Brand::Grok,
        // A neutral mark for anything else.
        _ => Brand::Opencode,
    }
}

/// Starts core if an agents file exists or a harness is installed. Prints
/// why it did not start otherwise (nothing to run is silent: the app then
/// runs on sample data alone). The one failure returned is data from a newer
/// build: the app shows that instead of sample data.
///
/// `folder` is `Some` only when the user already confirmed a project folder
/// on the command line (`chaos-control init`): it opens straight away. A
/// standalone launch passes `None` and the folder picker asks (STRM-947/949).
///
/// Reconciles the recents `unavailable` flags with on-disk reality at
/// launch (STRM-949, #191 review): a folder whose recorded path is missing
/// gets flagged so it is not auto-restored, and a flag left over from a
/// temporarily absent folder is cleared once the folder is back on disk —
/// a missing folder must not lock a project out permanently.
pub(crate) fn refresh_unavailable_flags(rec: &mut recents::RecentsFile, data_dir: &Path) {
    let states: Vec<(String, bool)> = rec
        .projects
        .iter()
        .filter_map(|entry| {
            let p = entry.path.as_deref()?;
            let missing = !std::path::Path::new(p).exists();
            (missing != entry.unavailable).then(|| (entry.id.clone(), missing))
        })
        .collect();
    for (id, missing) in &states {
        if *missing {
            rec.mark_unavailable(id);
        } else {
            rec.mark_available(id);
        }
    }
    if !states.is_empty() {
        let _ = recents::save(data_dir, rec);
    }
}

pub fn start(folder: Option<PathBuf>) -> Result<Option<CoreLink>, StartError> {
    let start_time = std::time::Instant::now();
    let data = data_dir();
    let mut rec = recents::load(&data);
    refresh_unavailable_flags(&mut rec, &data);
    let path = agents_file();
    crate::debug::log(
        crate::debug::Level::Info,
        "config",
        format!("looking for agents file at {}", path.display()),
    );
    let config = match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<AgentsConfig>(&text) {
            Ok(c) => {
                crate::debug::log(crate::debug::Level::Success, "config", "loaded agents.json");
                Some(c)
            }
            Err(e) => {
                crate::debug::log(
                    crate::debug::Level::Error,
                    "config",
                    format!("{} is not valid: {e}", path.display()),
                );
                return Ok(None);
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::debug::log(
                crate::debug::Level::Info,
                "config",
                "no agents.json found (using defaults/detection)",
            );
            None
        }
        Err(e) => {
            crate::debug::log(
                crate::debug::Level::Error,
                "config",
                format!("could not read {}: {e}", path.display()),
            );
            return Ok(None);
        }
    };
    let had_file = config.is_some();
    let config = config.unwrap_or_else(|| AgentsConfig {
        detect: true,
        ..AgentsConfig::default()
    });
    let found = harnesses(&config, &DetectEnv::from_process());
    if !found.is_empty() {
        let names: Vec<_> = found.iter().map(|h| h.preset.id).collect();
        crate::debug::log(
            crate::debug::Level::Info,
            "harness",
            format!("detected/selected: {}", names.join(", ")),
        );
    } else {
        crate::debug::log(
            crate::debug::Level::Warn,
            "harness",
            "none detected/selected",
        );
    }
    if !had_file && found.is_empty() {
        crate::debug::log(
            crate::debug::Level::Info,
            "runtime",
            "no agents.json and no harnesses; agent runtime not started",
        );
        return Ok(None);
    }
    // STRM-949: the launch directory is never used. STRM-947: a standalone
    // launch never auto-restores either — the directory picker opens at
    // startup (prefilled with the last used folder) and the user confirms
    // the folder before any project, and its agents, start. Core starts
    // with no project open either way. Exception (STRM-1006): `chaos-control
    // init` already confirmed the folder on the command line — `folder` is
    // that folder, and it opens directly.
    if folder.is_some() {
        crate::debug::log(
            crate::debug::Level::Info,
            "runtime",
            "starting with the folder given by `chaos-control init`",
        );
    } else {
        crate::debug::log(
            crate::debug::Level::Info,
            "runtime",
            "starting with no project open; the launch picker asks for a folder",
        );
    }
    match start_with_in(config, found, path, data, folder) {
        Ok(link) => {
            let elapsed = start_time.elapsed();
            crate::debug::log(
                crate::debug::Level::Success,
                "runtime",
                format!("agent runtime started in {:.0}ms", elapsed.as_millis()),
            );
            Ok(Some(link))
        }
        Err(e @ StartError::NewerData(_)) => Err(e),
        Err(e) => {
            let elapsed = start_time.elapsed();
            crate::debug::log(
                crate::debug::Level::Error,
                "startup",
                format!(
                    "agent runtime did not start: {e} ({:.0}ms elapsed)",
                    elapsed.as_millis()
                ),
            );
            Ok(None)
        }
    }
}

/// A roster entry's display name: its own, else the model id, else
/// "<harness> default".
pub(crate) fn entry_name(m: &MemberConfig) -> String {
    m.name.clone().unwrap_or_else(|| match &m.model {
        Some(id) => id.clone(),
        None => format!(
            "{} default",
            harness::preset(&m.harness).map_or(m.harness.as_str(), |p| p.name)
        ),
    })
}

/// The spec that adds (or re-registers) a roster entry this run, when its
/// harness is installed. `None` when it isn't: such members stay out of the
/// room (see the module docs).
pub fn spec_for(harnesses: &[Harness], m: &MemberConfig) -> Option<MemberSpec> {
    let h = harnesses.iter().find(|h| h.preset.id == m.harness)?;
    Some(MemberSpec {
        harness: m.harness.clone(),
        model: m.model.clone(),
        model_name: entry_name(m),
        adapter: h.adapter(m.model.as_deref()),
        cwd: m.cwd.clone(),
    })
}

/// Whether a roster member this run didn't link should leave the room. A
/// harness id this build doesn't recognize (not a preset, not "custom") stays,
/// since it may belong to a newer build and removing it would release its
/// claims.
fn leaves_roster(
    harness_id: &str,
    model: Option<&str>,
    linked: &[(Arc<str>, Option<Arc<str>>)],
) -> bool {
    let known = harness_id == "custom" || harness::preset(harness_id).is_some();
    let is_linked = linked
        .iter()
        .any(|(h, m)| &**h == harness_id && m.as_deref() == model);
    known && !is_linked
}

/// The same harness and model listed twice is one member: the first wins.
fn dedupe(list: Vec<MemberConfig>) -> Vec<MemberConfig> {
    let mut out: Vec<MemberConfig> = Vec::new();
    for m in list {
        if !out
            .iter()
            .any(|o| o.harness == m.harness && o.model == m.model)
        {
            out.push(m);
        }
    }
    out
}

/// Splits the roster into the members this run can start and the ones whose
/// harness isn't installed.
fn split_installed(
    harnesses: &[Harness],
    roster: &[MemberConfig],
) -> (Vec<MemberSpec>, Vec<DormantMember>) {
    let mut specs = Vec::new();
    let mut dormant = Vec::new();
    for m in roster {
        match spec_for(harnesses, m) {
            Some(spec) => specs.push(spec),
            None => dormant.push(DormantMember::new(m, &entry_name(m))),
        }
    }
    (specs, dormant)
}

pub(crate) async fn open_folder(
    core: &Core,
    folder: &Path,
    harnesses: &[Harness],
    agents_path: &Path,
    human_config: &HumanConfig,
    file_members: &Option<Vec<MemberConfig>>,
    plain_agents: Vec<AgentConfig>,
) -> Result<
    (
        Option<OpenProject>,
        Option<Confirm>,
        Option<MemberId>,
        Vec<LinkedAgent>,
        Vec<DormantMember>,
    ),
    String,
> {
    let plan = plan_for(core, folder).await?;
    let mut project = apply_plan(core, folder, &plan.open, plan.write_file).await?;
    // Opening a folder revives an archived project (STRM-951): it leaves the
    // Archived section and shows in the project lists again.
    if project.archived_at.is_some() {
        core.unarchive_project(project.id.clone()).await?;
        project.archived_at = None;
    }
    let main = core.channel(&project.id, "main").await?.id;
    let human = core
        .human(&human_config.handle, &human_config.name, main)
        .await?
        .id;
    let mut agents = Vec::new();
    // The original shape: plain ACP agents, not on the roster.
    for a in plain_agents {
        let ping_answers = a.ping_answers().unwrap_or_else(|e| {
            crate::debug::log(
                crate::debug::Level::Warn,
                "config",
                format!("ignoring ping_answer_reactions for {e}"),
            );
            None
        });
        let name = a.name.clone().unwrap_or_else(|| a.handle.clone());
        let transport = SpawnTransport {
            command: a.command,
            args: a.args,
            env: a.env.into_iter().collect(),
            record: a.record,
        };
        let adapter = AcpAdapter::new(Arc::new(transport))
            .prefer_v2(a.acp_v2)
            .chat_tools(a.chat_tools.preference());
        let member = core
            .add_agent(
                AgentSpec {
                    handle: a.handle.clone(),
                    name: name.clone(),
                    adapter: Arc::new(adapter),
                    cwd: a.cwd,
                    ping_answers,
                },
                main,
            )
            .await?;
        agents.push(LinkedAgent {
            member: member.id,
            handle: member.handle.clone(),
            name: Arc::from(name),
            brand: parse_brand(a.brand.as_deref()),
            harness: None,
            harness_id: None,
            model: None,
            removable: false,
        });
    }
    // Model members: agents.json's `members`, else (first start) an
    // empty roster, or the one core kept from before, written to the
    // file so it is the source from now on. Members are added by the
    // user; detected harnesses are not auto-seeded.
    let roster: Vec<MemberConfig> = match file_members.clone() {
        Some(list) => dedupe(list),
        None => {
            let existing = core.roster(&project.id).await?;
            let list: Vec<MemberConfig> = if existing.is_empty() {
                // No members configured and none retained: first-seed as empty.
                core.seed_roster_once(&project.id).await?;
                Vec::new()
            } else {
                // Carry over a retained roster (including older projects that
                // predate the seed marker) so startup never silently drops it.
                existing
                    .into_iter()
                    .map(|m| MemberConfig {
                        harness: m.harness.to_string(),
                        model: m.model.as_deref().map(str::to_string),
                        name: Some(m.model_name.to_string()),
                        cwd: None,
                    })
                    .collect()
            };
            let entries: Vec<agents_file::Entry> = list
                .iter()
                .map(|m| agents_file::Entry::new(&m.harness, m.model.as_deref(), &entry_name(m)))
                .collect();
            if let Err(e) = agents_file::set_members(agents_path, &entries) {
                crate::debug::log(
                    crate::debug::Level::Error,
                    "config",
                    format!(
                        "could not write the members to {}: {e}",
                        agents_path.display()
                    ),
                );
            }
            dedupe(list)
        }
    };
    let (specs, dormant) = split_installed(harnesses, &roster);
    let mut linked: Vec<(Arc<str>, Option<Arc<str>>)> = Vec::new();
    for spec in specs {
        match core.add_model_member(spec, main).await {
            Ok(m) => {
                linked.push((m.harness.clone(), m.model.clone()));
                if !agents.iter().any(|a: &LinkedAgent| a.member == m.member.id) {
                    agents.push(LinkedAgent::from_member(&m));
                }
            }
            Err(e) => crate::debug::log(
                crate::debug::Level::Error,
                "roster",
                format!("could not add a member: {e}"),
            ),
        }
    }
    // Whatever else core still has on this project's roster (removed in
    // another project, a harness no longer installed) leaves the room.
    // A harness this build doesn't recognize stays (see `leaves_roster`).
    // Its messages stay.
    for m in core.roster(&project.id).await? {
        if leaves_roster(&m.harness, m.model.as_deref(), &linked)
            && let Err(e) = core.remove_member(&project.id, m.member.id).await
        {
            crate::debug::log(
                crate::debug::Level::Error,
                "roster",
                format!("could not take {} off the roster: {e}", m.model_name),
            );
        }
    }
    let members = std::iter::once(human)
        .chain(agents.iter().map(|agent| agent.member))
        .collect::<Vec<_>>();
    join_project_channels(core, &project.id, &members).await?;
    let open = describe(core, project).await?;
    Ok((Some(open), plan.confirm, Some(human), agents, dormant))
}

pub(crate) fn start_with_in(
    config: AgentsConfig,
    harnesses: Vec<Harness>,
    agents_path: PathBuf,
    data: PathBuf,
    folder: Option<PathBuf>,
) -> Result<CoreLink, StartError> {
    let start_time = std::time::Instant::now();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("chaos-core")
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let runtime_elapsed = start_time.elapsed();
    crate::debug::log(
        crate::debug::Level::Debug,
        "startup",
        format!(
            "tokio runtime created in {:.0}ms",
            runtime_elapsed.as_millis()
        ),
    );
    let bridge = std::env::current_exe().ok().map(|command| BridgeCommand {
        command,
        args: vec!["mcp-bridge".into()],
    });
    let host = HostConfig {
        db: Some(data.clone()),
        bridge,
        // STRM-949: never the launch directory. The restored project's folder
        // when there is one, else the data dir as a neutral default; the
        // implicit agent cwd is the channel's project root, resolved at
        // session open (see core host session_cwd).
        default_cwd: folder.clone().unwrap_or_else(|| data.clone()),
        ..HostConfig::default()
    };
    let model_cache_dir = model_cache::dir(&data);
    let cache_start = std::time::Instant::now();
    let cached_models: HashMap<&'static str, CachedModels> = harnesses
        .iter()
        .filter_map(|h| {
            Some((
                h.preset.id,
                model_cache::load(&model_cache_dir, h.preset.id)?,
            ))
        })
        .collect();
    let cache_elapsed = cache_start.elapsed();
    crate::debug::log(
        crate::debug::Level::Debug,
        "startup",
        format!(
            "model cache loaded in {:.0}ms ({} harnesses)",
            cache_elapsed.as_millis(),
            cached_models.len()
        ),
    );
    let AgentsConfig {
        human: human_config,
        members: file_members,
        agents: plain_agents,
        ..
    } = config;
    // The profile is the human's identity (STRM-644); agents.json is the
    // fallback for people who never set a name.
    let configured_name: Arc<str> = Arc::from(human_config.name.as_str());
    let profile_name = profile::load(&data).name.trim().to_string();
    let human_name: Arc<str> = if profile_name.is_empty() {
        configured_name.clone()
    } else {
        Arc::from(profile_name.as_str())
    };
    let human_config = HumanConfig {
        handle: human_config.handle,
        name: human_name.to_string(),
    };
    // Started on its own so a refusal keeps its type (see `start`).
    let core_start = std::time::Instant::now();
    let (core, events) = runtime.block_on(Core::start(host, Arc::new(SystemClock)))?;
    let core_elapsed = core_start.elapsed();
    crate::debug::log(
        crate::debug::Level::Debug,
        "startup",
        format!("Core::start completed in {:.0}ms", core_elapsed.as_millis()),
    );
    let open_start = std::time::Instant::now();
    let (core, events, open, known_projects, confirm, human, agents, dormant) =
        runtime.block_on(async {
            // STRM-949: with no folder to restore there is no project to
            // open; core runs with `open: None` and the catalog is shown.
            let opened = match &folder {
                Some(folder) => {
                    open_folder(
                        &core,
                        folder,
                        &harnesses,
                        &agents_path,
                        &human_config,
                        &file_members,
                        plain_agents,
                    )
                    .await
                }
                None => {
                    let roster: Vec<MemberConfig> =
                        file_members.clone().map(dedupe).unwrap_or_default();
                    let (_specs, dormant) = split_installed(&harnesses, &roster);
                    Ok((None, None, None, Vec::new(), dormant))
                }
            };
            let open_elapsed = open_start.elapsed();
            // Every adapter startup is going to build is registered now, so
            // release dispatches recovery held while the roster was empty
            // (STRM-810). Doing it on both paths also releases the hold when
            // opening the launch folder failed.
            let _ = core.roster_ready().await;
            match opened {
                Ok((open, confirm, human, agents, dormant)) => {
                    if open.is_some() {
                        crate::debug::log(
                            crate::debug::Level::Debug,
                            "startup",
                            format!(
                                "project open (open_folder) completed in {:.0}ms",
                                open_elapsed.as_millis()
                            ),
                        );
                    }
                    // Archived projects (STRM-951) stay out of the picker.
                    let known = core
                        .projects()
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|p| p.archived_at.is_none())
                        .collect();
                    Ok::<_, String>((core, events, open, known, confirm, human, agents, dormant))
                }
                Err(e) => {
                    crate::debug::log(
                        crate::debug::Level::Error,
                        "startup",
                        format!("could not open launch folder: {e}"),
                    );
                    // Archived projects (STRM-951) stay out of the picker.
                    let known = core
                        .projects()
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|p| p.archived_at.is_none())
                        .collect();
                    let roster: Vec<MemberConfig> = file_members.map(dedupe).unwrap_or_default();
                    let (_specs, dormant) = split_installed(&harnesses, &roster);
                    Ok((core, events, None, known, None, None, Vec::new(), dormant))
                }
            }
        })?;
    Ok(CoreLink {
        core,
        folder: folder.unwrap_or_else(|| data.clone()),
        open,
        known_projects,
        confirm,
        human,
        human_handle: Some(Arc::from(human_config.handle.as_str())),
        human_name,
        human_name_fallback: configured_name,
        agents,
        harnesses,
        dormant,
        agents_path: Arc::from(agents_path),
        model_cache_dir,
        cached_models,
        events: Some(events),
        _runtime: Arc::new(runtime),
    })
}

/// Adds the model member `model` on `harness` to the project behind `main`.
pub async fn add_member(
    core: Core,
    harness: Harness,
    model: Option<Arc<str>>,
    name: Arc<str>,
    main: ChannelId,
) -> Result<LinkedAgent, String> {
    let m = core
        .add_model_member(
            MemberSpec {
                harness: harness.preset.id.to_string(),
                model: model.as_deref().map(str::to_string),
                model_name: name.to_string(),
                adapter: harness.adapter(model.as_deref()),
                cwd: None,
            },
            main,
        )
        .await?;
    Ok(LinkedAgent::from_member(&m))
}

fn known(p: &Project) -> Known {
    Known {
        id: p.id.to_string(),
        name: p.name.to_string(),
        root: p.root_path.as_deref().map(str::to_string),
    }
}

fn parse_id(id: &str) -> Result<ProjectId, String> {
    ProjectId::parse(id).ok_or_else(|| format!("{id:?} is not a project id"))
}

/// Reads the folder's `.chaos/project.toml`, asks core what it knows about
/// the folder and the file's UUID, and decides (see `project::decide`).
async fn plan_for(core: &Core, folder: &Path) -> Result<Plan, String> {
    let file = project::read(folder, |s| ProjectId::parse(s).map(|p| p.to_string()));
    if let FileState::Unusable(why) = &file {
        crate::debug::log(
            crate::debug::Level::Warn,
            "project",
            format!(
                "ignoring {} ({why}); it is left as it is",
                project::file_path(folder).display()
            ),
        );
    }
    let root = project::root_key(folder);
    let by_root = core.project_by_root(&root).await?.map(|p| known(&p));
    let mut by_file_id = None;
    let mut other_root_still_claims_it = false;
    if let FileState::Present(f) = &file {
        by_file_id = core.project(parse_id(&f.id)?).await?.map(|p| known(&p));
        if let Some(other) = by_file_id.as_ref().and_then(|k| k.root.clone())
            && other != root
        {
            other_root_still_claims_it = matches!(
                project::read(Path::new(&other), |s| ProjectId::parse(s).map(|p| p.to_string())),
                FileState::Present(o) if o.id == f.id
            );
        }
    }
    // Pre-project history is only offered to a folder with no file.
    let unclaimed_import = match &file {
        FileState::Missing => core.unclaimed_import().await?.map(|p| known(&p)),
        _ => None,
    };
    let by_root_is_empty = match (&by_root, &unclaimed_import) {
        (Some(k), Some(_)) => !core.project_has_messages(parse_id(&k.id)?).await?,
        _ => false,
    };
    let fresh = uuid::Uuid::new_v4().to_string();
    let name = project::folder_name(folder);
    let plan = project::decide(&project::Inputs {
        file: &file,
        by_root: by_root.as_ref(),
        by_file_id: by_file_id.as_ref(),
        other_root_still_claims_it,
        folder_name: &name,
        fresh_id: &fresh,
        unclaimed_import: unclaimed_import.as_ref(),
        by_root_is_empty,
    });
    Ok(plan)
}

/// Records `target` in core as this folder's project, writes the file when
/// asked and keeps `.chaos/` out of git. Grants nobody anything.
async fn apply_plan(
    core: &Core,
    folder: &Path,
    target: &Target,
    write_file: bool,
) -> Result<Project, String> {
    let root = project::root_key(folder);
    let project = core
        .ensure_project(parse_id(&target.id)?, &target.name, Some(&root))
        .await?;
    if write_file && let Err(e) = project::write(folder, target) {
        crate::debug::log(
            crate::debug::Level::Error,
            "project",
            format!(
                "could not write {}: {e}",
                project::file_path(folder).display()
            ),
        );
    }
    // Read-only: never edit the user's Git setup. If local
    // state is not git-excluded, or knowledge notes are (they are
    // meant to be shared with the repo), show the exact rules to add.
    if folder.join(project::DIR).is_dir() {
        let local_exposed = !project::local_state_is_excluded(folder);
        let knowledge_hidden = folder.join(project::DIR).join("knowledge").is_dir()
            && project::knowledge_notes_are_excluded(folder);
        if local_exposed || knowledge_hidden {
            let mut problems = Vec::new();
            if local_exposed {
                problems.push("local .chaos/ state is not excluded by git");
            }
            if knowledge_hidden {
                problems.push(
                    ".chaos/knowledge/ notes are git-ignored but are meant to be shared \
                     with the repo (a blanket .chaos/ rule cannot be negated)",
                );
            }
            crate::debug::log(
                crate::debug::Level::Warn,
                "project",
                format!(
                    "{} in {}; add these rules yourself to .git/info/exclude (local) \
                     or .gitignore (repo policy):\n{}",
                    problems.join("; "),
                    folder.display(),
                    project::RECOMMENDED_EXCLUDE_RULES
                ),
            );
        }
    }
    Ok(project)
}

/// The project's #main, its channels and the picker list.
async fn describe(core: &Core, project: Project) -> Result<OpenProject, String> {
    let main = core.channel(&project.id, "main").await?;
    let channels = core.channels(&project.id).await?;
    // Archived projects (STRM-951) stay out of the picker list.
    let all = core
        .projects()
        .await?
        .into_iter()
        .filter(|p| p.archived_at.is_none())
        .collect();
    Ok(OpenProject {
        project,
        main,
        channels,
        all,
    })
}

/// Gives every active project member channel membership throughout the project.
async fn join_project_channels(
    core: &Core,
    project: &ProjectId,
    members: &[MemberId],
) -> Result<(), String> {
    let channels = core.channels(project).await?;
    for member in members {
        core.join_project(project, *member).await?;
        for channel in &channels {
            core.join(*member, channel.id).await?;
        }
    }
    Ok(())
}

/// Opens `target` as this folder's project in a running core (the user's
/// answer to an identity question): records it, grants the human and the
/// agents the project and its channels, then describes it.
pub async fn switch_project(
    core: Core,
    folder: PathBuf,
    target: Target,
    write_file: bool,
    members: Vec<MemberId>,
) -> Result<OpenProject, String> {
    let project = apply_plan(&core, &folder, &target, write_file).await?;
    core.channel(&project.id, "main").await?;
    join_project_channels(&core, &project.id, &members).await?;
    describe(&core, project).await
}

/// Opens a project that is already known to core (STRM-737): the chat list can
/// switch to any project without treating the launch folder as that project's
/// root. It grants the human and the agents membership of the project and its
/// channels, so the chat is usable, but writes no `project.toml`: relaunching the
/// folder still opens the folder's own project.
pub async fn view_project(
    core: Core,
    id: ProjectId,
    members: Vec<MemberId>,
) -> Result<OpenProject, String> {
    let project = core
        .project(id)
        .await?
        .ok_or_else(|| "That project is no longer known".to_string())?;
    core.channel(&project.id, "main").await?;
    join_project_channels(&core, &project.id, &members).await?;
    describe(&core, project).await
}

/// Adopts the unclaimed pre-project history (`target`) as this folder's
/// project: core gives it the folder and `target`'s name (refusing if it has
/// a folder or was claimed meanwhile), then it opens like any switch and the
/// file is written with its UUID.
pub async fn adopt_import(
    core: Core,
    folder: PathBuf,
    target: Target,
    members: Vec<MemberId>,
) -> Result<OpenProject, String> {
    let root = project::root_key(&folder);
    core.adopt_import(parse_id(&target.id)?, &target.name, &root)
        .await?;
    switch_project(core, folder, target, true, members).await
}

/// Deletes `id` if it is an empty placeholder left without a folder by a
/// switch (see `Core::forget_empty_project`). Anything with a message stays.
pub async fn forget_placeholder(core: &Core, id: &str) {
    let Ok(id) = parse_id(id) else {
        return;
    };
    if let Err(e) = core.forget_empty_project(id).await {
        crate::debug::log(
            crate::debug::Level::Error,
            "project",
            format!("could not remove an empty project: {e}"),
        );
    }
}

/// Rewrites the folder's file to name `target` (keeping what is open).
pub fn keep(folder: &Path, target: &Target) {
    if let Err(e) = project::write(folder, target) {
        crate::debug::log(
            crate::debug::Level::Error,
            "project",
            format!(
                "could not write {}: {e}",
                project::file_path(folder).display()
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linked_pairs(entries: &[(&str, Option<&str>)]) -> Vec<(Arc<str>, Option<Arc<str>>)> {
        entries
            .iter()
            .map(|(h, m)| (Arc::from(*h), m.map(Arc::from)))
            .collect()
    }

    #[test]
    fn unknown_harness_stays_on_the_roster() {
        assert!(!leaves_roster(
            "from-a-newer-build",
            None,
            &linked_pairs(&[])
        ));
        assert!(!leaves_roster(
            "from-a-newer-build",
            Some("some-model"),
            &linked_pairs(&[("kiro", None)])
        ));
    }

    #[test]
    fn known_but_unlinked_harness_leaves_the_roster() {
        assert!(leaves_roster("kiro", None, &linked_pairs(&[])));
        assert!(leaves_roster(
            "codex",
            None,
            &linked_pairs(&[("kiro", None)])
        ));
        // Same harness, different model, is a different member.
        assert!(leaves_roster(
            "codex",
            Some("old-model"),
            &linked_pairs(&[("codex", Some("new-model"))])
        ));
    }

    #[test]
    fn custom_harness_leaves_the_roster_when_unlinked() {
        assert!(leaves_roster("custom", None, &linked_pairs(&[])));
    }

    #[test]
    fn linked_members_stay_on_the_roster() {
        let l = linked_pairs(&[("kiro", None), ("custom", None), ("codex", Some("m"))]);
        assert!(!leaves_roster("kiro", None, &l));
        assert!(!leaves_roster("custom", None, &l));
        assert!(!leaves_roster("codex", Some("m"), &l));
    }

    #[test]
    fn project_members_join_every_existing_channel() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (core, _events) = Core::start(HostConfig::default(), Arc::new(SystemClock))
                .await
                .unwrap();
            let project_id = ProjectId::parse("00000000-0000-0000-0000-000000000001").unwrap();
            core.ensure_project(project_id.clone(), "Test", None)
                .await
                .unwrap();
            let main = core.channel(&project_id, "main").await.unwrap();
            let other = core.channel(&project_id, "design").await.unwrap();
            let human = core.human("hx", "Hx", main.id).await.unwrap();

            join_project_channels(&core, &project_id, &[human.id])
                .await
                .unwrap();

            assert!(
                core.members(other.id)
                    .await
                    .unwrap()
                    .iter()
                    .any(|member| member.id == human.id)
            );
        });
    }

    #[test]
    fn display_model_label_is_harness_model() {
        let label = display_model_label(
            Some("opencode"),
            Some("opencode/openrouter/tencent/hy4-flash"),
            "Hy4 Flash",
        );
        assert_eq!(&*label, "opencode/hy4-flash");
    }

    #[test]
    fn display_model_label_uses_the_canonical_model_id() {
        let label =
            display_model_label(Some("opencode"), Some("opencode/big-pickle"), "Big Pickle");
        assert_eq!(&*label, "opencode/big-pickle");
    }

    #[test]
    fn display_model_label_shortens_legacy_stored_labels() {
        let stored = "OpenCode/OpenCode-Zen/Big-Pickle";
        let label = display_model_label(Some("opencode"), Some("opencode/big-pickle"), stored);
        assert_eq!(&*label, "opencode/big-pickle");
    }

    #[test]
    fn display_model_label_without_an_id_normalizes_the_name() {
        let label = display_model_label(Some("codex"), None, "GPT-6.1 Sol");
        assert_eq!(&*label, "codex/gpt-6.1-sol");
    }

    fn linked(member: i64, handle: &str, name: &str) -> LinkedAgent {
        LinkedAgent {
            member: MemberId(member),
            handle: Arc::from(handle),
            name: Arc::from(name),
            brand: Brand::Opencode,
            harness: Some(Arc::from("OpenCode")),
            harness_id: Some(Arc::from("opencode")),
            model: Some(Arc::from("opencode/big-pickle")),
            removable: true,
        }
    }

    #[test]
    fn same_type_agents_get_distinct_stable_short_ids() {
        let agents = vec![
            linked(1, "big-pickle", "Big Pickle"),
            linked(2, "big-pickle-opencode-2", "Big Pickle"),
            linked(3, "big-pickle-opencode-3", "Big Pickle"),
        ];
        let labels = unique_display_labels(&agents);
        assert_eq!(labels.len(), 3);
        for label in &labels {
            assert!(label.starts_with("opencode/big-pickle/"), "{label}");
        }
        let unique: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(unique.len(), 3, "{labels:?}");
        // Same roster, same labels: identifiers do not churn on restart.
        assert_eq!(labels, unique_display_labels(&agents));
        // An unrelated model keeps the plain label.
        let mut other = linked(4, "iceman-free", "Iceman Free");
        other.model = Some(Arc::from("opencode/iceman-free"));
        assert_eq!(&*unique_display_labels(&[other])[0], "opencode/iceman-free");
    }

    #[test]
    fn the_original_shape_still_loads() {
        let c: AgentsConfig = serde_json::from_str(
            r#"{"agents":[{"handle":"claude","command":"npx","args":["-y","x"]}]}"#,
        )
        .unwrap();
        assert_eq!(c.human.handle, "hx");
        assert!(c.detect, "detection is on unless turned off");
        assert!(c.members.is_none());
        assert!(c.agents[0].acp_v2);
        assert!(matches!(c.agents[0].chat_tools, ChatTools::Auto));
        assert_eq!(parse_brand(Some("Claude")), Brand::Claude);
        assert_eq!(parse_brand(Some("vercel")), Brand::Vercel);
        assert_eq!(parse_brand(None), Brand::Opencode);
        assert_eq!(c.agents[0].ping_answers(), Ok(None));
    }

    #[test]
    fn ping_answer_reactions_override() {
        let c: AgentsConfig = serde_json::from_str(
            r#"{"agents":[
                {"handle":"a","command":"x","ping_answer_reactions":["✅",":+1:"]},
                {"handle":"b","command":"x","ping_answer_reactions":["*"]},
                {"handle":"c","command":"x","ping_answer_reactions":["✅","lol","👀"]}
            ]}"#,
        )
        .unwrap();
        let a = c.agents[0].ping_answers().unwrap().unwrap();
        assert_eq!(a.to_list(), vec!["✅", "👍"]);
        assert_eq!(c.agents[1].ping_answers(), Ok(Some(PingAnswers::Any)));
        let err = c.agents[2].ping_answers().unwrap_err();
        assert!(
            err.starts_with("@c: invalid ping_answer_reactions"),
            "{err}"
        );
        assert!(err.contains("\"lol\"") && err.contains("\"👀\""), "{err}");
    }

    #[test]
    fn the_model_shape_parses() {
        let c: AgentsConfig = serde_json::from_str(
            r#"{"detect": false,
                "harnesses": {"codex": {"command": "/opt/codex", "env": {"A": "1"}}},
                "members": [{"harness": "codex", "model": "gpt-6.1-sol", "runs_in": "vm", "approval": "yolo"},
                            {"harness": "fx"}]}"#,
        )
        .unwrap();
        // Keys from the removed permission model still parse (ignored).
        assert!(!c.detect);
        let members = c.members.as_ref().unwrap();
        assert_eq!(members[0].model.as_deref(), Some("gpt-6.1-sol"));
        assert!(members[1].model.is_none());
        assert_eq!(c.harnesses["codex"].env["A"], "1");
    }

    #[test]
    fn harnesses_come_from_detection_and_command_overrides() {
        let files: std::collections::HashSet<PathBuf> =
            ["/bin/fx"].iter().map(PathBuf::from).collect();
        let exists = |p: &Path| files.contains(p);
        let env = DetectEnv {
            path: vec![PathBuf::from("/bin")],
            home: None,
            is_executable: &exists,
        };
        let config: AgentsConfig =
            serde_json::from_str(r#"{"harnesses": {"codex": {"command": "/opt/codex"}}}"#).unwrap();
        let found = harnesses(&config, &env);
        let ids: Vec<_> = found.iter().map(|h| h.preset.id).collect();
        // Codex is not on PATH but its command override counts.
        assert_eq!(ids, ["codex", "fx"]);
        assert_eq!(found[0].command, PathBuf::from("/opt/codex"));
        assert!(found[0].args.is_empty());
        assert_eq!(found[1].args, ["acp"]);

        let off: AgentsConfig = serde_json::from_str(r#"{"detect": false}"#).unwrap();
        assert!(harnesses(&off, &env).is_empty());
    }

    #[test]
    fn native_v2_defaults_on_for_opencode_only_and_can_be_disabled() {
        let files: std::collections::HashSet<PathBuf> = ["/bin/fx", "/bin/opencode"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let exists = |p: &Path| files.contains(p);
        let env = DetectEnv {
            path: vec![PathBuf::from("/bin")],
            home: None,
            is_executable: &exists,
        };

        // No `harnesses.opencode` block at all (fresh agents.json): V2 on,
        // launch args switched to "serve"; other harnesses stay on ACP.
        let fresh: AgentsConfig = serde_json::from_str(r#"{"detect": true}"#).unwrap();
        let found = harnesses(&fresh, &env);
        let opencode = found.iter().find(|h| h.preset.id == "opencode").unwrap();
        assert_eq!(opencode.transport, harness::Transport::OpenCodeV2);
        assert_eq!(opencode.args, ["serve"]);
        let fx = found.iter().find(|h| h.preset.id == "fx").unwrap();
        assert_eq!(fx.transport, harness::Transport::Acp);
        assert_eq!(fx.args, ["acp"]);

        // An explicit override block that omits the flag still defaults on.
        let partial: AgentsConfig =
            serde_json::from_str(r#"{"harnesses": {"opencode": {"command": "/bin/opencode"}}}"#)
                .unwrap();
        let found = harnesses(&partial, &env);
        let opencode = found.iter().find(|h| h.preset.id == "opencode").unwrap();
        assert_eq!(opencode.transport, harness::Transport::OpenCodeV2);
        assert_eq!(opencode.args, ["serve"]);

        // Explicit false opts back out to the preset's ACP transport/args.
        let disabled: AgentsConfig =
            serde_json::from_str(r#"{"harnesses": {"opencode": {"native_opencode_v2": false}}}"#)
                .unwrap();
        let found = harnesses(&disabled, &env);
        let opencode = found.iter().find(|h| h.preset.id == "opencode").unwrap();
        assert_eq!(opencode.transport, harness::Transport::Acp);
        assert_eq!(opencode.args, ["acp"]);
    }

    #[test]
    fn members_whose_harness_is_missing_stay_out_of_the_room() {
        let fx = Harness {
            preset: harness::preset("fx").unwrap(),
            transport: harness::Transport::Acp,
            command: PathBuf::from("/bin/fx"),
            args: vec!["acp".into()],
            opts: AdapterOptions::default(),
        };
        let c: AgentsConfig = serde_json::from_str(
            r#"{"members": [{"harness": "fx", "model": "a", "runs_in": "vm"},
                            {"harness": "devin", "name": "Devin default"},
                            {"harness": "fx", "model": "a"},
                            {"harness": "nope"}]}"#,
        )
        .unwrap();
        let roster = dedupe(c.members.unwrap());
        assert_eq!(roster.len(), 3, "the same harness and model is one member");
        let (specs, dormant) = split_installed(&[fx], &roster);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].model.as_deref(), Some("a"));
        assert_eq!(dormant.len(), 2);
        assert_eq!(&*dormant[0].harness, "devin");
        assert_eq!(&*dormant[0].harness_name, "Devin");
        assert_eq!(&*dormant[0].name, "Devin default");
        // A harness this build doesn't know is shown by its id.
        assert_eq!(&*dormant[1].harness_name, "nope");
        assert_eq!(&*dormant[1].name, "nope default");
    }

    #[test]
    fn data_dir_honours_the_env_override() {
        // Only reads the variable; nothing is created.
        if let Some(dir) = std::env::var_os("CHAOS_CONTROL_DATA") {
            assert_eq!(data_dir(), PathBuf::from(dir));
        } else {
            assert!(data_dir().ends_with("chaos-control") || data_dir().ends_with("Chaos Control"));
        }
    }

    fn temp_data(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("cc-agents-start-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn first_start_does_not_auto_seed_detected_harnesses() {
        let data = temp_data("no-seed");
        let launch = temp_data("no-seed-launch");
        let agents_path = data.join("agents.json");

        let fx = Harness {
            preset: harness::preset("fx").unwrap(),
            transport: harness::Transport::Acp,
            command: PathBuf::from("/bin/fx"),
            args: vec!["acp".into()],
            opts: AdapterOptions::default(),
        };
        let codex = Harness {
            preset: harness::preset("codex").unwrap(),
            transport: harness::Transport::Acp,
            command: PathBuf::from("/bin/codex-acp"),
            args: vec![],
            opts: AdapterOptions::default(),
        };

        let link = start_with_in(
            AgentsConfig::default(), // no members key
            vec![fx, codex],         // detected harnesses
            agents_path.clone(),
            data.clone(),
            Some(launch.clone()),
        )
        .expect("core should start");

        assert!(link.open.is_some(), "launch folder must open");
        assert!(
            link.agents.is_empty(),
            "detected harnesses must not be auto-added as members"
        );
        assert!(link.dormant.is_empty());

        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&agents_path).unwrap()).unwrap();
        assert_eq!(written["members"], serde_json::json!([]));

        // A second start with no members in config reads the stored (empty) roster,
        // not a fresh auto-seed.
        drop(link);
        let link2 = start_with_in(
            AgentsConfig::default(),
            vec![
                Harness {
                    preset: harness::preset("fx").unwrap(),
                    transport: harness::Transport::Acp,
                    command: PathBuf::from("/bin/fx"),
                    args: vec!["acp".into()],
                    opts: AdapterOptions::default(),
                },
                Harness {
                    preset: harness::preset("codex").unwrap(),
                    transport: harness::Transport::Acp,
                    command: PathBuf::from("/bin/codex-acp"),
                    args: vec![],
                    opts: AdapterOptions::default(),
                },
            ],
            agents_path,
            data.clone(),
            Some(launch.clone()),
        )
        .expect("core should start again");
        assert!(link2.agents.is_empty());
        drop(link2);

        let _ = std::fs::remove_dir_all(data);
        let _ = std::fs::remove_dir_all(launch);
    }

    #[test]
    fn startup_missing_last_active_does_not_block_launch_folder() {
        let data = temp_data("missing-launch");
        let launch = temp_data("launch-folder");
        let mut rec = crate::recents::RecentsFile::default();
        rec.upsert_opened(
            "p1",
            "Missing",
            Some("/path/that/does/not/exist/cc"),
            Some("main"),
        );
        crate::recents::save(&data, &rec).unwrap();

        refresh_unavailable_flags(&mut rec, &data);
        let saved = crate::recents::load(&data);
        assert!(saved.last_active().expect("kept").unavailable);

        let agents_path = data.join("agents.json");
        let link = start_with_in(
            AgentsConfig::default(),
            Vec::new(),
            agents_path.clone(),
            data.clone(),
            Some(launch.clone()),
        )
        .expect("core should start and open launch folder");
        assert!(link.open.is_some(), "launch folder must open");
        let opened_root = link
            .open
            .as_ref()
            .and_then(|o| o.project.root_path.as_deref())
            .expect("opened project root");
        assert_eq!(
            std::path::Path::new(opened_root),
            std::fs::canonicalize(&launch)
                .unwrap_or(launch.clone())
                .as_path()
        );
        assert!(
            !link.known_projects.is_empty(),
            "project list should be available"
        );
        drop(link);

        // Next launch does the same.
        let mut rec2 = crate::recents::load(&data);
        refresh_unavailable_flags(&mut rec2, &data);
        let link2 = start_with_in(
            AgentsConfig::default(),
            Vec::new(),
            agents_path,
            data.clone(),
            Some(launch.clone()),
        )
        .expect("core should start and open launch folder again");
        assert!(link2.open.is_some(), "next launch opens launch folder");
        let saved2 = crate::recents::load(&data);
        assert!(
            saved2
                .last_active()
                .is_some_and(|p| p.unavailable && p.id == "p1")
        );
        drop(link2);

        let _ = std::fs::remove_dir_all(data);
        let _ = std::fs::remove_dir_all(launch);
    }

    #[test]
    fn returned_folder_clears_stale_unavailable_flag() {
        // #191 review: a folder that was temporarily missing must not stay
        // locked out after it comes back — the flag is rechecked on disk
        // every launch and cleared when the folder returns.
        let data = temp_data("returned-folder-data");
        let folder = temp_data("returned-folder-dir");
        let mut rec = crate::recents::RecentsFile::default();
        rec.upsert_opened("p1", "Back", Some(folder.to_str().unwrap()), Some("main"));
        rec.mark_unavailable("p1");
        crate::recents::save(&data, &rec).unwrap();

        // Launch with the folder on disk again: the stale flag is cleared.
        let mut rec = crate::recents::load(&data);
        refresh_unavailable_flags(&mut rec, &data);
        let saved = crate::recents::load(&data);
        assert!(
            !saved.last_active().expect("kept").unavailable,
            "a folder that is back on disk must not stay unavailable"
        );

        let _ = std::fs::remove_dir_all(data);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn start_without_folder_opens_no_project() {
        // STRM-949: no folder (nothing restorable from recents) means core
        // starts with no project open, never a launch-directory fallback.
        let data = temp_data("no-folder");
        let agents_path = data.join("agents.json");

        let link = start_with_in(
            AgentsConfig::default(),
            Vec::new(),
            agents_path,
            data.clone(),
            None,
        )
        .expect("core should start");

        assert!(link.open.is_none(), "no folder must open no project");
        assert!(link.known_projects.is_empty());
        drop(link);

        let _ = std::fs::remove_dir_all(data);
    }
}
