// The `agent` subcommand is Unix-first; Windows builds contain stubs that
// deliberately leave imports/variables unused, so silence those warnings.
#![cfg_attr(
    not(unix),
    allow(dead_code, unused_imports, unused_variables, clippy::needless_return)
)]

use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use async_lock::Mutex;
use color_eyre::Result;
use color_eyre::eyre::{Context, eyre};
#[cfg(unix)]
use flume::Sender;
#[cfg(unix)]
use futures_lite::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, split};
use n00n_agent::headless;
use n00n_agent::tools::ToolRegistry;
use n00n_agent::{AgentConfig, McpHandle, PermissionsConfig, prompt::ResolvedSlots};
#[cfg(unix)]
use n00n_agent::{AgentEvent, AgentInput, AgentMode as RuntimeAgentMode, Envelope};
use n00n_config::providers::ProvidersConfig;
use n00n_config::{load_env_files, load_permissions};
use n00n_daemon::ControlError;
use n00n_daemon::backend::WorkerBackend;
use n00n_daemon::client as daemon_client;
use n00n_daemon::lock::DaemonRole;
use n00n_daemon::protocol::{BackendKind, ControlRequest, ControlResponse, MessageOpts};
use n00n_daemon::registry::ControlPlane;
use n00n_daemon::server as daemon_server;
use n00n_daemon::transport;
use n00n_daemon::{AgentRecord, AgentScriptView, is_terminal_worker_status};
use n00n_lua::PluginHost;
#[cfg(unix)]
use n00n_providers::ThinkingConfig;
use n00n_providers::{Model, OpenAiOptions, Timeouts};
use n00n_storage::StateDir;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[cfg(unix)]
use smol::net::unix::{UnixListener, UnixStream};

use crate::cli::AgentMode as CliAgentMode;
use crate::cli::SafetyFlags;
use crate::setup;

fn try_daemon(
    state_dir: &std::path::Path,
    req: &ControlRequest,
) -> Option<Result<ControlResponse>> {
    match transport::resolve_client(state_dir) {
        Ok(_) => match daemon_client::call_blocking(state_dir, req) {
            Ok(resp) => Some(Ok(resp)),
            Err(ControlError::Io(_)) => None,
            Err(e) => Some(Err(eyre!("daemon call failed: {e}"))),
        },
        Err(ControlError::Unavailable(_)) => None,
        Err(e) => Some(Err(eyre!("daemon endpoint: {e}"))),
    }
}

fn agent_state_dir(override_dir: Option<PathBuf>) -> Result<std::path::PathBuf> {
    match override_dir {
        Some(p) => Ok(p),
        None => Ok(StateDir::resolve()
            .wrap_err("state dir")?
            .path()
            .to_path_buf()),
    }
}

fn agent_storage(dir: &std::path::Path) -> StateDir {
    StateDir::from_path(dir.to_path_buf())
}

fn print_control_response(resp: &ControlResponse, json: bool) -> Result<()> {
    if json {
        let line = resp.to_line().map_err(|e| eyre!(e))?;
        println!("{line}");
        return Ok(());
    }
    match resp {
        ControlResponse::Ok {
            agents: Some(agents),
            ..
        } => {
            if agents.is_empty() {
                println!("(no agents)");
            }
            for a in agents {
                println!(
                    "{}\t{}\t{}\t{}",
                    a.id,
                    a.backend,
                    a.status,
                    a.title.as_deref().unwrap_or_else(|| "")
                );
            }
        }
        ControlResponse::Ok { agent: Some(a), .. } => {
            println!("id:\t{}", a.id);
            println!("backend:\t{}", a.backend);
            println!("status:\t{}", a.status);
            if let Some(t) = &a.title {
                println!("title:\t{t}");
            }
            if let Some(m) = &a.model {
                println!("model:\t{m}");
            }
        }
        ControlResponse::Ok { state: Some(_), .. } => {
            let line = resp.to_line().map_err(|e| eyre!(e))?;
            println!("{line}");
        }
        ControlResponse::Ok {
            version: Some(v), ..
        } => {
            println!("ok\tprotocol={v}");
        }
        ControlResponse::Ok { .. } => println!("ok"),
        ControlResponse::Err { error, code } => {
            if let Some(c) = code {
                return Err(eyre!("[{c}] {error}"));
            }
            return Err(eyre!("{error}"));
        }
    }
    Ok(())
}

/// Foreground worker-only control plane (no TUI backend). Prefer TUI-owned
/// `daemon.sock` when the UI is running.
pub fn daemon_serve(state_dir: Option<PathBuf>) -> Result<()> {
    let storage = match state_dir {
        Some(p) => StateDir::from_path(p),
        None => StateDir::resolve().wrap_err("state dir")?,
    };
    let worker = Arc::new(WorkerBackend::new(storage.path()));
    let plane = Arc::new(ControlPlane::new(None, Some(worker)));
    let (_tx, rx) = flume::bounded::<()>(1);
    println!(
        "listening on {}",
        storage.path().join("daemon.sock").display()
    );
    smol::block_on(daemon_server::serve(
        storage.path(),
        plane,
        rx,
        DaemonRole::Worker,
    ))
    .map_err(|e| eyre!(e))?;
    Ok(())
}

fn workflow_from_mode(mode: CliAgentMode) -> bool {
    matches!(mode, CliAgentMode::Team | CliAgentMode::Workflow)
}

fn runtime_mode_from_cli(mode: CliAgentMode) -> RuntimeAgentMode {
    if mode == CliAgentMode::Research {
        RuntimeAgentMode::Research
    } else {
        RuntimeAgentMode::Build
    }
}

fn agent_mode_str(mode: &RuntimeAgentMode) -> &'static str {
    match mode {
        RuntimeAgentMode::Research => "research",
        _ => "build",
    }
}

fn runtime_mode_from_str(mode: &str) -> RuntimeAgentMode {
    if mode == "research" {
        RuntimeAgentMode::Research
    } else {
        RuntimeAgentMode::Build
    }
}

const RESEARCH_EXCLUDED_TOOLS: &[&str] =
    &["write", "edit", "multiedit", "edit_lines", "insert_lines"];

const MAX_AGENT_ID_LEN: usize = 64;

fn validate_agent_id(id: &str) -> Result<()> {
    if id.is_empty() {
        return Err(color_eyre::eyre::eyre!("agent id cannot be empty"));
    }
    if id.len() > MAX_AGENT_ID_LEN {
        return Err(color_eyre::eyre::eyre!(
            "agent id must be {MAX_AGENT_ID_LEN} characters or fewer"
        ));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(color_eyre::eyre::eyre!(
            "agent id must contain only ASCII letters, digits, hyphens, and underscores"
        ));
    }
    Ok(())
}

fn build_message(
    mode: CliAgentMode,
    prompt: &str,
    goal: Option<&str>,
    team_mode: Option<&str>,
    max_agents: Option<usize>,
    waves: bool,
    workflow_inputs: Option<&str>,
    task_description: Option<&str>,
) -> Result<String> {
    match mode {
        CliAgentMode::Team => build_team_message(prompt, goal, team_mode, max_agents, waves),
        CliAgentMode::Workflow => build_workflow_message(prompt, goal, workflow_inputs),
        CliAgentMode::Task => build_task_message(prompt, goal, task_description),
        _ => Ok(build_generic_message(prompt, goal)),
    }
}

fn build_team_message(
    prompt: &str,
    goal: Option<&str>,
    team_mode: Option<&str>,
    max_agents: Option<usize>,
    waves: bool,
) -> Result<String> {
    let mode = team_mode.map_or_else(|| "autonomous", |m| m);
    if !matches!(mode, "supervised" | "autonomous" | "swarm") {
        return Err(color_eyre::eyre::eyre!(
            "team mode must be 'supervised', 'autonomous', or 'swarm'"
        ));
    }

    let mut goal_text = goal.map_or_else(|| prompt.to_string(), ToString::to_string);
    if let Some(g) = goal
        && !prompt.is_empty()
        && prompt != g
    {
        goal_text.push_str("\n\nAdditional context:\n");
        goal_text.push_str(prompt);
    }

    let mut input = serde_json::Map::new();
    input.insert("goal".to_string(), json!(goal_text));
    input.insert("mode".to_string(), json!(mode));
    input.insert("auto_tier".to_string(), json!(true));
    input.insert("compact".to_string(), json!(true));
    input.insert("use_retrieval".to_string(), json!(true));
    if let Some(n) = max_agents {
        input.insert("max_agents".to_string(), json!(n));
    }
    if waves {
        input.insert("waves".to_string(), json!(true));
    }

    let payload = serde_json::Value::Object(input);
    Ok(format!(
        "Use the team tool now. Do not only describe this request.\n\n{}",
        serde_json::to_string(&payload)?
    ))
}

fn build_workflow_message(
    prompt: &str,
    goal: Option<&str>,
    workflow_inputs: Option<&str>,
) -> Result<String> {
    let mut inputs: serde_json::Map<String, serde_json::Value> = if let Some(s) = workflow_inputs {
        serde_json::from_str(s).context("invalid --workflow-inputs JSON: expected an object")?
    } else {
        serde_json::Map::new()
    };
    if let Some(g) = goal {
        inputs.insert("goal".to_string(), json!(g));
    }

    let mut input = serde_json::Map::new();
    input.insert("script".to_string(), json!(prompt));
    if !inputs.is_empty() {
        input.insert("inputs".to_string(), serde_json::Value::Object(inputs));
    }

    let payload = serde_json::Value::Object(input);
    Ok(format!(
        "Use the workflow tool now. Do not only describe this request.\n\n{}",
        serde_json::to_string(&payload)?
    ))
}

fn build_task_message(
    prompt: &str,
    goal: Option<&str>,
    task_description: Option<&str>,
) -> Result<String> {
    let description = task_description.or(goal).map_or_else(
        || {
            prompt
                .split_whitespace()
                .take(5)
                .collect::<Vec<_>>()
                .join(" ")
        },
        ToString::to_string,
    );

    let mut input = serde_json::Map::new();
    input.insert("description".to_string(), json!(description));
    input.insert("prompt".to_string(), json!(prompt));
    input.insert("auto_tier".to_string(), json!(true));

    let payload = serde_json::Value::Object(input);
    Ok(format!(
        "Use the task tool now. Do not only describe this request.\n\n{}",
        serde_json::to_string(&payload)?
    ))
}

fn build_generic_message(prompt: &str, goal: Option<&str>) -> String {
    if let Some(g) = goal {
        format!("Goal: {g}\n\n{prompt}")
    } else {
        prompt.to_string()
    }
}

pub struct AgentRunOptions<'a> {
    pub prompt: &'a str,
    pub model: Option<&'a str>,
    pub mode: CliAgentMode,
    pub goal: Option<&'a str>,
    pub team_mode: Option<&'a str>,
    pub max_agents: Option<usize>,
    pub waves: bool,
    pub workflow_inputs: Option<&'a str>,
    pub task_description: Option<&'a str>,
    pub yolo: bool,
    pub no_jit: bool,
    pub fusion: bool,
    pub project_trusted: bool,
}

struct PreparedEnv {
    #[cfg_attr(not(unix), allow(dead_code))]
    storage: StateDir,
    cwd: PathBuf,
    model: Model,
    #[cfg_attr(not(unix), allow(dead_code))]
    model_spec: String,
    agent_config: Arc<AgentConfig>,
    permissions: PermissionsConfig,
    timeouts: Timeouts,
    openai_options: OpenAiOptions,
    mcp_handle: Option<McpHandle>,
    prompt_slots: ResolvedSlots,
    state_persistence: Arc<dyn headless::SessionStatePersistence>,
    _plugin_host: PluginHost,
}

#[cfg(unix)]
struct ConnectionContext {
    input_tx: Sender<AgentInput>,
    event_rx: flume::Receiver<Envelope>,
    cancel_tx: Sender<()>,
    shutdown_tx: Sender<()>,
    message_lock: Arc<Mutex<()>>,
    paused: Arc<AtomicBool>,
    storage: StateDir,
    agent_id: String,
    mode: CliAgentMode,
    task: Arc<Mutex<Option<smol::Task<()>>>>,
    next_run_id: Arc<AtomicU64>,
    server_stop_tx: Sender<()>,
}

fn prepare_agent_env(opts: &AgentRunOptions<'_>) -> Result<PreparedEnv> {
    let storage = StateDir::resolve().context("resolve data directory")?;
    n00n_providers::model_registry::load_from_storage(&storage);

    let cwd = env::current_dir().unwrap_or_else(|_| ".".into());
    load_env_files(&cwd, opts.project_trusted);

    let mut plugin_host =
        PluginHost::with_jit(Arc::clone(ToolRegistry::global_arc()), !opts.no_jit)
            .context("initialize lua plugin host")?;

    let raw_config = plugin_host
        .load_init_files(&cwd, opts.project_trusted)
        .context("load init.lua files")?;

    let mut config = raw_config
        .unwrap_or_else(Default::default)
        .into_config(false)
        .context("invalid config")?;
    config.permissions = load_permissions(&cwd, opts.project_trusted);
    config.project_trusted = opts.project_trusted;

    setup::init_logging(&config.storage);

    if opts.yolo || config.always_yolo {
        config.permissions.yolo = true;
    }
    config.agent.fusion.enabled = super::resolve_fusion_opt_in(
        opts.fusion,
        config.always_fusion,
        config.agent.fusion.enabled,
    );
    config.validate()?;

    plugin_host
        .load_builtins(&config.plugins)
        .context("load builtin plugins")?;

    let timeouts = Timeouts {
        connect: config.provider.connect_timeout,
        low_speed: config.provider.low_speed_timeout,
        stream: config.provider.stream_timeout,
    };

    let providers_toml = ProvidersConfig::load_or_exit();
    let model = setup::resolve_model_with_fusion(
        opts.model,
        &config.provider,
        &providers_toml,
        &storage,
        Some(&config.agent.fusion),
    )?;
    let model_spec = model.spec();
    setup::install_panic_log_hook();

    let (mcp_handle, _mcp_config_errors) = smol::block_on(n00n_agent::mcp::start(
        &cwd,
        config.agent.mcp_tool_desc_max_chars,
        config.project_trusted,
    ));

    let event_handle = plugin_host
        .event_handle()
        .ok_or_else(|| eyre!("lua plugin host is unavailable"))?;
    let prompt_slots = event_handle.collect_prompt_slots();
    let state_persistence = Arc::new(event_handle) as Arc<dyn headless::SessionStatePersistence>;

    Ok(PreparedEnv {
        storage,
        cwd,
        model,
        model_spec,
        agent_config: Arc::new(config.agent),
        permissions: config.permissions,
        timeouts,
        openai_options: OpenAiOptions::from(&config.provider),
        mcp_handle,
        prompt_slots,
        state_persistence,
        _plugin_host: plugin_host,
    })
}

#[cfg(unix)]
async fn write_line<W: AsyncWriteExt + Unpin>(writer: &mut W, line: &str) -> Result<()> {
    writer
        .write_all(line.as_bytes())
        .await
        .wrap_err("failed to write line")?;
    writer
        .write_all(b"\n")
        .await
        .wrap_err("failed to write newline")?;
    writer.flush().await.wrap_err("failed to flush writer")?;
    Ok(())
}

#[cfg(unix)]
async fn write_line_until_disconnect<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    connected: &mut bool,
    line: &str,
) {
    if !*connected {
        return;
    }
    if let Err(error) = write_line(writer, line).await {
        tracing::debug!(%error, "daemon client disconnected while run continued");
        *connected = false;
    }
}

pub fn run(opts: &AgentRunOptions<'_>, json: bool) -> Result<()> {
    let env = prepare_agent_env(opts)?;
    let message = build_message(
        opts.mode,
        opts.prompt,
        opts.goal,
        opts.team_mode,
        opts.max_agents,
        opts.waves,
        opts.workflow_inputs,
        opts.task_description,
    )?;

    let mode = runtime_mode_from_cli(opts.mode);
    let excluded_tools: Vec<&str> = if mode == RuntimeAgentMode::Research {
        RESEARCH_EXCLUDED_TOOLS.to_vec()
    } else {
        Vec::new()
    };
    let headless_params = headless::HeadlessParams {
        model: env.model,
        config: env.agent_config,
        permissions_config: env.permissions,
        timeouts: env.timeouts,
        openai_options: env.openai_options,
        prompt: message,
        images: Vec::new(),
        prompt_slots: env.prompt_slots,
        state_persistence: Some(Arc::clone(&env.state_persistence)),
        excluded_tools,
        mcp_handle: env.mcp_handle,
        initial_wd: env.cwd,
        fast: false,
        workflow: workflow_from_mode(opts.mode),
        mode,
    };

    let handle = headless::spawn(headless_params);

    // Collect events and final result
    let mut final_output = String::new();
    let mut final_usage = None;
    let mut stop_reason = String::from("completed");
    let mut error_message: Option<String> = None;

    while let Ok(event) = handle.event_rx.recv() {
        match event.event {
            n00n_agent::AgentEvent::TextDelta { text } => {
                final_output.push_str(&text);
            }
            n00n_agent::AgentEvent::Done { usage, .. } => {
                final_usage = Some(usage);
            }
            n00n_agent::AgentEvent::Error { message } => {
                stop_reason = format!("error: {message}");
                error_message = Some(message.clone());
                eprintln!("Error: {message}");
            }
            _ => {}
        }
    }

    smol::block_on(handle.task);

    if json {
        let output = serde_json::json!({
            "session_id": handle.session_id,
            "output": final_output,
            "usage": final_usage,
            "stop_reason": stop_reason,
        });
        let json_output = serde_json::to_string_pretty(&output)?;
        println!("{json_output}");
    } else {
        println!("{final_output}");
    }

    if let Some(err) = error_message {
        return Err(eyre!(err));
    }

    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
struct AgentState {
    id: String,
    session_id: String,
    socket_path: String,
    pid: u32,
    status: String,
    prompt: String,
    model: String,
    created_at: u64,
    updated_at: u64,
    #[serde(default = "default_mode", skip_serializing_if = "is_build_mode")]
    mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
}

fn default_mode() -> String {
    "build".to_string()
}

fn is_build_mode(mode: &str) -> bool {
    mode == "build"
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum ClientCommand {
    Message { text: String },
    Pause,
    Resume,
    Stop,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerEvent {
    TextDelta {
        text: String,
    },
    ToolOutput {
        id: String,
        content: String,
    },
    Error {
        message: String,
    },
    Done {
        text: String,
        usage: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

const AGENTS_SUBDIR: &str = "agents";
const STATE_FILE: &str = "agent.json";
const STATUS_PAUSED: &str = "paused";
const STATUS_RUNNING: &str = "running";
const STATUS_STOPPING: &str = "stopping";
const STATUS_WORKING: &str = "working";
#[cfg(unix)]
const SOCKET_FILE: &str = "control.sock";
const DIR_PERMISSIONS: u32 = 0o700;
const FILE_PERMISSIONS: u32 = 0o600;

fn agent_dir(state_dir: &StateDir, agent_id: &str) -> Result<PathBuf> {
    validate_agent_id(agent_id)?;
    let agents_dir = state_dir.ensure_subdir(AGENTS_SUBDIR)?;
    Ok(agents_dir.join(agent_id))
}

#[cfg(unix)]
fn socket_path(state_dir: &StateDir, agent_id: &str) -> Result<PathBuf> {
    Ok(agent_dir(state_dir, agent_id)?.join(SOCKET_FILE))
}

#[cfg(unix)]
fn restrict_dir_permissions(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(DIR_PERMISSIONS))
        .wrap_err("failed to set agent directory permissions")
}

#[cfg(unix)]
fn restrict_file_permissions(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(FILE_PERMISSIONS))
        .wrap_err("failed to set socket permissions")
}

fn state_file_path(state_dir: &StateDir, agent_id: &str) -> Result<PathBuf> {
    Ok(agent_dir(state_dir, agent_id)?.join(STATE_FILE))
}

#[cfg(unix)]
fn write_agent_state(state_dir: &StateDir, state: &AgentState) -> Result<()> {
    let path = state_file_path(state_dir, &state.id)?;
    let data = serde_json::to_vec_pretty(state).wrap_err("failed to serialize agent state")?;
    n00n_storage::atomic_write(&path, &data).wrap_err("failed to write agent state")?;
    Ok(())
}

fn read_agent_state(state_dir: &StateDir, agent_id: &str) -> Result<AgentState> {
    let path = state_file_path(state_dir, agent_id)?;
    let data = fs::read_to_string(&path).wrap_err("failed to read agent state")?;
    let state: AgentState = serde_json::from_str(&data).wrap_err("failed to parse agent state")?;
    Ok(state)
}

fn list_agent_states(state_dir: &StateDir) -> Result<Vec<AgentState>> {
    let agents_dir = state_dir.ensure_subdir(AGENTS_SUBDIR)?;
    let mut states = Vec::new();

    for entry in fs::read_dir(&agents_dir).wrap_err("failed to read agents directory")? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            let state_path = path.join(STATE_FILE);
            if state_path.exists() {
                let data =
                    fs::read_to_string(&state_path).wrap_err("failed to read agent state")?;
                let state: AgentState =
                    serde_json::from_str(&data).wrap_err("failed to parse agent state")?;
                states.push(state);
            }
        }
    }

    states.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
    Ok(states)
}

#[cfg(unix)]
fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(unix)]
pub fn server(opts: &AgentRunOptions<'_>, agent_id: Option<String>) -> Result<()> {
    server_unix(opts, agent_id)
}

#[cfg(not(unix))]
pub fn server(_opts: &AgentRunOptions<'_>, _agent_id: Option<String>) -> Result<()> {
    Err(eyre!(
        "background agent mode requires Unix domain sockets; use `n00n agent daemon` on this platform"
    ))
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn server_unix(opts: &AgentRunOptions<'_>, agent_id: Option<String>) -> Result<()> {
    // SAFETY: `fork` is the only way to detach a background server from the
    // controlling terminal; we immediately `setsid` in the child and exit the parent.
    match unsafe { libc::fork() } {
        0 => {
            // SAFETY: `setsid` creates a new session and detaches from the terminal.
            if unsafe { libc::setsid() } < 0 {
                return Err(eyre!("failed to create new session"));
            }
        }
        pid if pid > 0 => {
            println!("Background agent started with PID {pid}");
            return Ok(());
        }
        _ => return Err(eyre!("fork failed")),
    }

    let env = prepare_agent_env(opts)?;
    let message = build_message(
        opts.mode,
        opts.prompt,
        opts.goal,
        opts.team_mode,
        opts.max_agents,
        opts.waves,
        opts.workflow_inputs,
        opts.task_description,
    )?;
    let storage = env.storage.clone();
    let model_spec = env.model_spec;

    let mode = runtime_mode_from_cli(opts.mode);
    let excluded_tools: Vec<&str> = if mode == RuntimeAgentMode::Research {
        RESEARCH_EXCLUDED_TOOLS.to_vec()
    } else {
        Vec::new()
    };
    let interactive_params = headless::InteractiveParams {
        model: env.model,
        config: env.agent_config,
        permissions_config: env.permissions,
        timeouts: env.timeouts,
        openai_options: env.openai_options,
        prompt_slots: Arc::new(env.prompt_slots),
        state_persistence: Some(Arc::clone(&env.state_persistence)),
        excluded_tools,
        mcp_handle: env.mcp_handle,
        initial_wd: env.cwd,
        session_id: None,
        initial_history: Vec::new(),
        initial_transcript: Vec::new(),
        yolo: opts.yolo,
        system_prompt_override: None,
        append_system_prompt: None,
        workflow: workflow_from_mode(opts.mode),
        mode: mode.clone(),
    };

    let handle = headless::spawn_interactive(interactive_params);

    let agent_id =
        agent_id.unwrap_or_else(|| handle.session_id.to_string().chars().take(12).collect());

    let agent_dir_path = agent_dir(&storage, &agent_id)?;
    fs::create_dir_all(&agent_dir_path).wrap_err("failed to create agent directory")?;
    restrict_dir_permissions(&agent_dir_path)?;

    let socket_path_value = socket_path(&storage, &agent_id)?;

    let mut state = AgentState {
        id: agent_id.clone(),
        session_id: handle.session_id.to_string(),
        socket_path: socket_path_value.to_string_lossy().into_owned(),
        pid: std::process::id(),
        status: STATUS_RUNNING.to_string(),
        prompt: opts.prompt.to_string(),
        model: model_spec,
        created_at: now_epoch(),
        updated_at: now_epoch(),
        mode: agent_mode_str(&mode).to_string(),
        cwd: std::env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().into_owned()),
    };

    write_agent_state(&storage, &state)?;

    let listener = UnixListener::bind(&socket_path_value).wrap_err("failed to bind socket")?;
    restrict_file_permissions(&socket_path_value)?;

    let message_lock = Arc::new(Mutex::new(()));
    let paused = Arc::new(AtomicBool::new(false));
    let task = Arc::new(Mutex::new(Some(handle.task)));
    let next_run_id = Arc::new(AtomicU64::new(0));
    let (server_stop_tx, server_stop_rx) = flume::bounded(1);

    if !opts.prompt.is_empty() {
        state.status = STATUS_WORKING.to_string();
        write_agent_state(&storage, &state)?;

        let input_tx = handle.input_tx.clone();
        let event_rx = handle.event_rx.clone();
        let message_lock = Arc::clone(&message_lock);
        let next_run_id = Arc::clone(&next_run_id);
        let storage = storage.clone();
        let agent_id = agent_id.clone();
        let plan_path = mode.plan_path().map(PathBuf::from);
        let (initial_started_tx, initial_started_rx) = flume::bounded(1);
        let input = AgentInput {
            message,
            mode,
            images: Vec::new(),
            preamble: Vec::new(),
            thinking: ThinkingConfig::default(),
            fast: false,
            workflow: workflow_from_mode(opts.mode),
            prompt: None,
            control: false,
            plan_path,
            run_delivery: None,
        };
        smol::spawn(async move {
            let _lock = message_lock.lock().await;
            while event_rx.try_recv().is_ok() {}
            let queued = match input_tx.send(input) {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(%error, "queued prompt lost: input channel closed");
                    false
                }
            };
            if queued {
                next_run_id.store(1, Ordering::Release);
            }
            let _ = initial_started_tx.send(());
            if queued {
                wait_for_run_done(&event_rx, 0).await;
            }
            match read_agent_state(&storage, &agent_id) {
                Ok(mut state) => {
                    state.status = STATUS_RUNNING.to_string();
                    state.updated_at = now_epoch();
                    if let Err(error) = write_agent_state(&storage, &state) {
                        tracing::warn!(%error, "failed to update initial agent run state");
                    }
                }
                Err(error) => tracing::warn!(%error, "failed to read initial agent run state"),
            }
        })
        .detach();
        smol::block_on(initial_started_rx.recv_async())
            .wrap_err("initial background run failed to start")?;
    }

    smol::block_on(async {
        loop {
            let accepted = futures_lite::future::or(
                async {
                    let _ = server_stop_rx.recv_async().await;
                    None
                },
                async { Some(listener.accept().await) },
            )
            .await;
            let Some(accepted) = accepted else {
                break;
            };
            let (stream, _) = match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    tracing::warn!(%error, "failed to accept agent connection");
                    continue;
                }
            };
            let context = ConnectionContext {
                input_tx: handle.input_tx.clone(),
                event_rx: handle.event_rx.clone(),
                cancel_tx: handle.cancel_tx.clone(),
                shutdown_tx: handle.shutdown_tx.clone(),
                message_lock: Arc::clone(&message_lock),
                paused: Arc::clone(&paused),
                storage: storage.clone(),
                agent_id: agent_id.clone(),
                mode: opts.mode,
                task: Arc::clone(&task),
                next_run_id: Arc::clone(&next_run_id),
                server_stop_tx: server_stop_tx.clone(),
            };

            smol::spawn(async move {
                if let Err(error) = handle_connection(stream, context).await {
                    tracing::warn!(%error, "agent server connection failed");
                }
            })
            .detach();
        }
        Ok::<(), color_eyre::Report>(())
    })?;

    Ok(())
}

#[cfg(not(unix))]
pub fn server(_opts: &AgentRunOptions<'_>, _agent_id: Option<String>) -> Result<()> {
    Err(eyre!(
        "background agent mode requires Unix domain sockets; use `n00n agent daemon` on this platform"
    ))
}

#[cfg(unix)]
async fn wait_for_run_done(event_rx: &flume::Receiver<Envelope>, run_id: u64) {
    while let Ok(envelope) = event_rx.recv_async().await {
        if envelope.run_id == run_id
            && matches!(
                envelope.event,
                AgentEvent::Done { .. } | AgentEvent::Error { .. }
            )
        {
            break;
        }
    }
}

#[cfg(unix)]
async fn collect_owned_run_events(
    event_rx: &flume::Receiver<Envelope>,
    run_id: u64,
    output_tx: &Sender<ServerEvent>,
) {
    let mut accumulated_text = String::new();
    let mut final_usage: Option<serde_json::Value> = None;
    let mut error_message: Option<String> = None;

    while let Ok(envelope) = event_rx.recv_async().await {
        if envelope.run_id != run_id {
            continue;
        }

        match envelope.event {
            AgentEvent::TextDelta { text } => {
                accumulated_text.push_str(&text);
                let _ = output_tx.send(ServerEvent::TextDelta { text });
            }
            AgentEvent::ToolOutput { id, content } => {
                let _ = output_tx.send(ServerEvent::ToolOutput { id, content });
            }
            AgentEvent::Error { message } => {
                error_message = Some(message.clone());
                let _ = output_tx.send(ServerEvent::Error { message });
                break;
            }
            AgentEvent::Done { usage, .. } => {
                final_usage = Some(match serde_json::to_value(usage) {
                    Ok(usage) => usage,
                    Err(error) => {
                        tracing::warn!(%error, "failed to serialize worker usage");
                        serde_json::Value::Null
                    }
                });
                break;
            }
            _ => {}
        }
    }

    let usage = match final_usage {
        Some(usage) => usage,
        None => serde_json::Value::Null,
    };
    let _ = output_tx.send(ServerEvent::Done {
        text: accumulated_text,
        usage,
        error: error_message,
    });
}

#[cfg(unix)]
async fn stop_interactive_task(
    cancel_tx: &Sender<()>,
    shutdown_tx: &Sender<()>,
    task: &Arc<Mutex<Option<smol::Task<()>>>>,
) {
    let _ = cancel_tx.try_send(());
    let _ = shutdown_tx.try_send(());
    if let Some(task) = task.lock().await.take() {
        task.await;
    }
}

#[cfg(unix)]
async fn handle_connection(
    stream: smol::net::unix::UnixStream,
    context: ConnectionContext,
) -> Result<()> {
    let ConnectionContext {
        input_tx,
        event_rx,
        cancel_tx,
        shutdown_tx,
        message_lock,
        paused,
        storage,
        agent_id,
        mode,
        task,
        next_run_id,
        server_stop_tx,
    } = context;
    let (reader, mut writer) = split(stream);
    let mut reader = BufReader::new(reader);

    let mut line = String::new();
    reader
        .read_line(&mut line)
        .await
        .wrap_err("failed to read command")?;
    if line.is_empty() {
        return Ok(());
    }

    let cmd: ClientCommand = serde_json::from_str(&line).wrap_err("failed to parse command")?;

    match cmd {
        ClientCommand::Message { text } => {
            let _lock = message_lock.lock().await;

            if paused.load(Ordering::Relaxed) {
                let response = serde_json::json!({"ok": false, "error": "agent is paused"});
                let response_json = serde_json::to_string(&response)?;
                write_line(&mut writer, &response_json)
                    .await
                    .wrap_err("failed to write response")?;
                return Ok(());
            }

            let mut state = read_agent_state(&storage, &agent_id)?;
            let message_mode = runtime_mode_from_str(&state.mode);
            state.status = STATUS_WORKING.to_string();
            state.updated_at = now_epoch();
            write_agent_state(&storage, &state)?;

            while event_rx.try_recv().is_ok() {}
            let current_run_id = next_run_id.fetch_add(1, Ordering::Relaxed);

            let plan_path = message_mode.plan_path().map(PathBuf::from);
            input_tx
                .send(AgentInput {
                    message: text.clone(),
                    mode: message_mode,
                    images: Vec::new(),
                    preamble: Vec::new(),
                    thinking: ThinkingConfig::default(),
                    fast: false,
                    workflow: workflow_from_mode(mode),
                    prompt: None,
                    control: true,
                    plan_path,
                    run_delivery: None,
                })
                .wrap_err("failed to send input")?;

            let (output_tx, output_rx) = flume::unbounded();
            let writer_task = smol::spawn(async move {
                while let Ok(event) = output_rx.recv_async().await {
                    let json = match serde_json::to_string(&event) {
                        Ok(json) => json,
                        Err(error) => {
                            tracing::warn!(%error, "failed to serialize worker event");
                            break;
                        }
                    };
                    if let Err(error) = write_line(&mut writer, &json).await {
                        tracing::debug!(%error, "daemon client disconnected while run continued");
                        break;
                    }
                }
            });

            collect_owned_run_events(&event_rx, current_run_id, &output_tx).await;
            drop(output_tx);
            writer_task.await;

            let mut state = read_agent_state(&storage, &agent_id)?;
            if paused.load(Ordering::Relaxed) {
                state.status = STATUS_PAUSED.to_string();
            } else {
                state.status = STATUS_RUNNING.to_string();
            }
            state.updated_at = now_epoch();
            write_agent_state(&storage, &state)?;
        }
        ClientCommand::Pause => {
            paused.store(true, Ordering::Relaxed);
            let _ = cancel_tx.send(());

            let mut state = read_agent_state(&storage, &agent_id)?;
            state.status = STATUS_PAUSED.to_string();
            state.updated_at = now_epoch();
            write_agent_state(&storage, &state)?;

            let response = serde_json::json!({ "ok": true });
            let response_json = serde_json::to_string(&response)?;
            write_line(&mut writer, &response_json)
                .await
                .wrap_err("failed to write response")?;
        }
        ClientCommand::Resume => {
            paused.store(false, Ordering::Relaxed);

            let mut state = read_agent_state(&storage, &agent_id)?;
            state.status = STATUS_RUNNING.to_string();
            state.updated_at = now_epoch();
            write_agent_state(&storage, &state)?;

            let response = serde_json::json!({ "ok": true });
            let response_json = serde_json::to_string(&response)?;
            write_line(&mut writer, &response_json)
                .await
                .wrap_err("failed to write response")?;
        }
        ClientCommand::Stop => {
            let mut state = read_agent_state(&storage, &agent_id)?;
            state.status = STATUS_STOPPING.to_string();
            state.updated_at = now_epoch();
            write_agent_state(&storage, &state)?;

            stop_interactive_task(&cancel_tx, &shutdown_tx, &task).await;
            let _run = message_lock.lock().await;

            let agent_dir_path = agent_dir(&storage, &agent_id)?;
            if let Err(error) = fs::remove_file(&state.socket_path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, path = %state.socket_path, "failed to remove agent socket");
            }
            if let Err(error) = fs::remove_dir_all(&agent_dir_path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, path = %agent_dir_path.display(), "failed to remove agent state directory");
            }

            let response = serde_json::json!({ "ok": true });
            let response_json = serde_json::to_string(&response)?;
            let mut connected = true;
            write_line_until_disconnect(&mut writer, &mut connected, &response_json).await;
            let _ = server_stop_tx.try_send(());
        }
    }

    Ok(())
}

pub fn message_client(
    id: &str,
    text: &str,
    json: bool,
    state_dir_override: Option<PathBuf>,
) -> Result<()> {
    let state_dir = agent_state_dir(state_dir_override)?;
    if let Some(result) = try_daemon(
        &state_dir,
        &ControlRequest::Message {
            id: id.to_owned(),
            text: text.to_owned(),
            backend: None,
            opts: MessageOpts {
                steer: true,
                control: true,
            },
        },
    ) {
        return print_control_response(&result?, json);
    }

    #[cfg(not(unix))]
    {
        let _ = (&state_dir, text, json);
        return Err(eyre!(
            "agent {id} has no daemon listener; direct worker sockets require Unix"
        ));
    }

    #[cfg(unix)]
    {
        let storage = agent_storage(&state_dir);
        let state = read_agent_state(&storage, id).wrap_err("failed to read agent state")?;

        let stream = smol::block_on(UnixStream::connect(&state.socket_path))
            .wrap_err("failed to connect to agent socket")?;

        let cmd = ClientCommand::Message {
            text: text.to_string(),
        };
        let cmd_json = serde_json::to_string(&cmd).wrap_err("failed to serialize command")?;

        smol::block_on(async {
            let (reader, mut writer) = split(stream);
            let mut reader = BufReader::new(reader);

            write_line(&mut writer, &cmd_json)
                .await
                .wrap_err("failed to send command")?;

            let mut line = String::new();

            loop {
                line.clear();
                let n = reader
                    .read_line(&mut line)
                    .await
                    .wrap_err("failed to read agent event stream")?;
                if n == 0 {
                    return Err(eyre!("agent stream closed without a Done event"));
                }

                if let Ok(event) = serde_json::from_str::<ServerEvent>(&line) {
                    if json {
                        print!("{line}");
                    }
                    match event {
                        ServerEvent::TextDelta { text } => {
                            if !json {
                                print!("{text}");
                            }
                        }
                        ServerEvent::Done {
                            error: Some(message),
                            ..
                        } => {
                            eprintln!("\nError: {message}");
                            return Err(eyre!(message));
                        }
                        ServerEvent::Done { .. } => {
                            if !json {
                                println!();
                            }
                            break;
                        }
                        ServerEvent::Error { message } => {
                            eprintln!("Error: {message}");
                            return Err(eyre!(message));
                        }
                        ServerEvent::ToolOutput { .. } => {}
                    }
                } else if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line)
                    && value.get("ok").and_then(serde_json::Value::as_bool) == Some(false)
                {
                    let message = match value.get("error").and_then(serde_json::Value::as_str) {
                        Some(message) => message.to_string(),
                        None => "control request rejected".to_string(),
                    };
                    return Err(eyre!("{message}"));
                } else {
                    return Err(eyre!("malformed server event: {line}"));
                }
            }

            Ok(())
        })
    }
}

pub fn stop_client(
    id: &str,
    state_dir_override: Option<PathBuf>,
    safety: &SafetyFlags,
) -> Result<()> {
    if !crate::safety::allow(
        safety,
        &format!("stop agent '{id}' and discard its session"),
    )? {
        return Ok(());
    }

    let state_dir = agent_state_dir(state_dir_override)?;
    if let Some(result) = try_daemon(
        &state_dir,
        &ControlRequest::Stop {
            id: id.to_owned(),
            backend: None,
        },
    ) {
        return print_control_response(&result?, false);
    }

    let storage = agent_storage(&state_dir);

    let state = match read_agent_state(&storage, id) {
        Ok(s) => s,
        Err(e) if e.to_string().contains("not found") || e.to_string().contains("No such file") => {
            let agent_dir_path = agent_dir(&storage, id)?;
            let _ = fs::remove_dir_all(&agent_dir_path);
            eprintln!("Agent {id} not found, cleaned up directory");
            return Ok(());
        }
        Err(e) => return Err(e.wrap_err("failed to read agent state")),
    };

    #[cfg(not(unix))]
    {
        return Err(eyre!("direct agent socket control requires unix"));
    }

    #[cfg(unix)]
    {
        let stream = smol::block_on(UnixStream::connect(&state.socket_path))
            .wrap_err("failed to connect to agent socket")?;

        let cmd = ClientCommand::Stop;
        let cmd_json = serde_json::to_string(&cmd).wrap_err("failed to serialize command")?;

        smol::block_on(async {
            let (reader, mut writer) = split(stream);
            let mut reader = BufReader::new(reader);

            write_line(&mut writer, &cmd_json)
                .await
                .wrap_err("failed to send command")?;

            let mut line = String::new();
            let _ = reader
                .read_line(&mut line)
                .await
                .wrap_err("failed to read response")?;

            let response: serde_json::Value =
                serde_json::from_str(&line).wrap_err("failed to parse response")?;

            match response.get("ok").and_then(serde_json::Value::as_bool) {
                Some(true) => println!("Agent {id} stopped"),
                Some(false) => {
                    let message = match response.get("error").and_then(serde_json::Value::as_str) {
                        Some(message) => message.to_string(),
                        None => "control request rejected".to_string(),
                    };
                    return Err(eyre!("Failed to stop agent {id}: {message}"));
                }
                None => return Err(eyre!("control response missing ok field")),
            }

            Ok(())
        })
    }
}

fn agent_state_to_record(state: &AgentState) -> AgentRecord {
    let title = if state.prompt.is_empty() {
        None
    } else {
        Some(state.prompt.chars().take(40).collect())
    };
    AgentRecord {
        id: state.id.clone(),
        backend: BackendKind::Worker,
        session_id: Some(state.session_id.clone()),
        status: state.status.clone(),
        title,
        model: Some(state.model.clone()),
        output: None,
        cwd: state.cwd.clone(),
    }
}

fn fetch_daemon_agents(state_dir: &std::path::Path) -> Option<Result<Vec<AgentRecord>>> {
    let result = try_daemon(state_dir, &ControlRequest::List)?;
    match result {
        Ok(ControlResponse::Ok {
            agents: Some(agents),
            ..
        }) => Some(Ok(agents)),
        Ok(other) => Some(Err(eyre!("unexpected daemon list response: {other:?}"))),
        Err(e) => Some(Err(e)),
    }
}

fn filter_active_agents(agents: Vec<AgentRecord>) -> Vec<AgentRecord> {
    agents
        .into_iter()
        .filter(|agent| {
            !(agent.backend == BackendKind::Worker && is_terminal_worker_status(&agent.status))
        })
        .collect()
}

fn filter_agents_by_cwd(agents: Vec<AgentRecord>, cwd: &std::path::Path) -> Vec<AgentRecord> {
    let filter = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    agents
        .into_iter()
        .filter(|agent| {
            let Some(record_cwd) = agent.cwd.as_deref() else {
                return false;
            };
            let Ok(canonical) = std::fs::canonicalize(record_cwd) else {
                return false;
            };
            canonical == filter
        })
        .collect()
}

fn print_agent_table(agents: &[AgentRecord]) {
    if agents.is_empty() {
        println!("(no agents)");
        return;
    }
    for agent in agents {
        println!(
            "{}\t{}\t{}\t{}",
            agent.id,
            agent.backend,
            agent.status,
            agent.title.as_deref().unwrap_or_else(|| "")
        );
    }
}

pub fn list_client(
    json: bool,
    all: bool,
    cwd: Option<PathBuf>,
    state_dir_override: Option<PathBuf>,
) -> Result<()> {
    let state_dir = agent_state_dir(state_dir_override)?;
    let (mut agents, from_daemon) = match fetch_daemon_agents(&state_dir) {
        Some(Ok(list)) => (list, true),
        Some(Err(e)) => return Err(e),
        None => {
            let storage = agent_storage(&state_dir);
            let list = list_agent_states(&storage)?
                .iter()
                .map(agent_state_to_record)
                .collect();
            (list, false)
        }
    };

    if !all {
        agents = filter_active_agents(agents);
    }
    if let Some(cwd) = cwd {
        agents = filter_agents_by_cwd(agents, &cwd);
    }

    if json {
        let views: Vec<AgentScriptView> = agents.iter().map(AgentScriptView::from_record).collect();
        let output =
            serde_json::to_string_pretty(&views).wrap_err("failed to serialize agent list")?;
        println!("{output}");
        return Ok(());
    }

    if from_daemon {
        print_agent_table(&agents);
        return Ok(());
    }

    if agents.is_empty() {
        println!("No background agents running");
        return Ok(());
    }

    println!("Background agents:");
    for agent in &agents {
        println!(
            "  {} - {} - {} - {}",
            agent.id,
            agent.status,
            agent.model.as_deref().unwrap_or_else(|| "?"),
            agent.title.as_deref().unwrap_or_else(|| "")
        );
    }

    Ok(())
}

pub fn status_client(id: &str, json: bool, state_dir_override: Option<PathBuf>) -> Result<()> {
    let state_dir = agent_state_dir(state_dir_override)?;
    if let Some(result) = try_daemon(
        &state_dir,
        &ControlRequest::Status {
            id: id.to_owned(),
            backend: None,
        },
    ) {
        let resp = result?;
        if json {
            match &resp {
                ControlResponse::Ok {
                    agent: Some(record),
                    ..
                } => {
                    let view = AgentScriptView::from_record(record);
                    let output = serde_json::to_string_pretty(&view)
                        .wrap_err("failed to serialize agent status")?;
                    println!("{output}");
                    return Ok(());
                }
                ControlResponse::Err { error, code } => {
                    if let Some(c) = code {
                        return Err(eyre!("[{c}] {error}"));
                    }
                    return Err(eyre!("{error}"));
                }
                ControlResponse::Ok { .. } => {
                    return Err(eyre!("unexpected daemon status response: {resp:?}"));
                }
            }
        }
        return print_control_response(&resp, false);
    }

    let storage = agent_storage(&state_dir);
    let state = read_agent_state(&storage, id).wrap_err("failed to read agent state")?;

    if json {
        let view = AgentScriptView::from_record(&agent_state_to_record(&state));
        let output =
            serde_json::to_string_pretty(&view).wrap_err("failed to serialize agent status")?;
        println!("{output}");
    } else {
        println!("Agent: {}", state.id);
        println!("  session:  {}", state.session_id);
        println!("  status:   {}", state.status);
        println!("  model:    {}", state.model);
        println!("  prompt:   {}", state.prompt);
        println!("  socket:   {}", state.socket_path);
        println!("  pid:      {}", state.pid);
        println!("  created:  {}", state.created_at);
        println!("  updated:  {}", state.updated_at);
    }

    Ok(())
}

pub fn pause_client(id: &str, state_dir_override: Option<PathBuf>) -> Result<()> {
    let state_dir = agent_state_dir(state_dir_override)?;
    if let Some(result) = try_daemon(
        &state_dir,
        &ControlRequest::Pause {
            id: id.to_owned(),
            backend: None,
        },
    ) {
        return print_control_response(&result?, false);
    }
    control_command_client(&state_dir, id, &ClientCommand::Pause, "paused")
}

pub fn resume_client(id: &str, state_dir_override: Option<PathBuf>) -> Result<()> {
    let state_dir = agent_state_dir(state_dir_override)?;
    if let Some(result) = try_daemon(
        &state_dir,
        &ControlRequest::Resume {
            id: id.to_owned(),
            backend: None,
        },
    ) {
        return print_control_response(&result?, false);
    }
    control_command_client(&state_dir, id, &ClientCommand::Resume, "resumed")
}

#[cfg(unix)]
fn control_command_client(
    state_dir: &std::path::Path,
    id: &str,
    command: &ClientCommand,
    success_label: &str,
) -> Result<()> {
    use smol::net::unix::UnixStream;

    let storage = agent_storage(state_dir);
    let state = read_agent_state(&storage, id).wrap_err("failed to read agent state")?;

    let stream = smol::block_on(UnixStream::connect(&state.socket_path))
        .wrap_err("failed to connect to agent socket")?;

    let cmd_json = serde_json::to_string(&command).wrap_err("failed to serialize command")?;

    smol::block_on(async {
        let (reader, mut writer) = split(stream);
        let mut reader = BufReader::new(reader);

        write_line(&mut writer, &cmd_json)
            .await
            .wrap_err("failed to send command")?;

        let mut line = String::new();
        let _ = reader
            .read_line(&mut line)
            .await
            .wrap_err("failed to read response")?;

        let response: serde_json::Value =
            serde_json::from_str(&line).wrap_err("failed to parse response")?;

        match response.get("ok").and_then(serde_json::Value::as_bool) {
            Some(true) => println!("Agent {id} {success_label}"),
            Some(false) => {
                let message = match response.get("error").and_then(serde_json::Value::as_str) {
                    Some(message) => message.to_string(),
                    None => "control request rejected".to_string(),
                };
                return Err(eyre!("Failed to {success_label} agent {id}: {message}"));
            }
            None => return Err(eyre!("control response missing ok field")),
        }

        Ok(())
    })
}

#[cfg(not(unix))]
fn control_command_client(
    _state_dir: &std::path::Path,
    id: &str,
    _command: &ClientCommand,
    _success_label: &str,
) -> Result<()> {
    Err(eyre!(
        "agent {id} has no daemon listener; direct worker sockets require Unix"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(unix)]
    fn done_envelope(run_id: u64) -> Envelope {
        Envelope {
            event: AgentEvent::Done {
                usage: n00n_providers::TokenUsage::default(),
                num_turns: 1,
                stop_reason: None,
                fusion: None,
            },
            subagent: None,
            run_id,
        }
    }

    #[cfg(unix)]
    #[test]
    fn disconnected_client_does_not_release_run_event_ownership() {
        smol::block_on(async {
            let (event_tx, event_rx) = flume::unbounded();
            event_tx.send(done_envelope(6)).unwrap();
            event_tx
                .send(Envelope {
                    event: AgentEvent::TextDelta {
                        text: "owned".into(),
                    },
                    subagent: None,
                    run_id: 7,
                })
                .unwrap();
            event_tx.send(done_envelope(7)).unwrap();
            let (output_tx, output_rx) = flume::unbounded();
            drop(output_rx);

            collect_owned_run_events(&event_rx, 7, &output_tx).await;

            assert!(event_rx.is_empty(), "expected empty, got {event_rx:?}");
        });
    }

    #[cfg(unix)]
    #[test]
    fn stop_control_bypasses_initial_run_lock_and_waits_for_cleanup() {
        smol::block_on(async {
            let initial_run_lock = Arc::new(Mutex::new(()));
            let _initial_run = initial_run_lock.lock().await;
            let (cancel_tx, cancel_rx) = flume::bounded(1);
            let (shutdown_tx, shutdown_rx) = flume::bounded(1);
            let (cleanup_tx, cleanup_rx) = flume::bounded(1);
            let interactive = smol::spawn(async move {
                shutdown_rx.recv_async().await.unwrap();
                cleanup_tx.send_async(()).await.unwrap();
            });
            let task = Arc::new(Mutex::new(Some(interactive)));

            stop_interactive_task(&cancel_tx, &shutdown_tx, &task).await;

            assert_eq!(cancel_rx.try_recv(), Ok(()));
            assert_eq!(cleanup_rx.try_recv(), Ok(()));
            assert!(task.lock().await.is_none());
        });
    }

    #[test]
    fn agent_state_serialization_roundtrip() {
        let state = AgentState {
            id: "test-agent".to_string(),
            session_id: "session-123".to_string(),
            socket_path: "/tmp/test.sock".to_string(),
            pid: 12345,
            status: "running".to_string(),
            prompt: "test prompt".to_string(),
            model: "anthropic/claude-3-opus".to_string(),
            created_at: 1_234_567_890,
            updated_at: 1_234_567_900,
            mode: "build".to_string(),
            cwd: Some("/tmp/proj".into()),
        };

        let json = serde_json::to_string(&state).unwrap();
        let decoded: AgentState = serde_json::from_str(&json).unwrap();

        assert_eq!(decoded.id, state.id);
        assert_eq!(decoded.session_id, state.session_id);
        assert_eq!(decoded.socket_path, state.socket_path);
        assert_eq!(decoded.pid, state.pid);
        assert_eq!(decoded.status, state.status);
        assert_eq!(decoded.prompt, state.prompt);
        assert_eq!(decoded.model, state.model);
        assert_eq!(decoded.created_at, state.created_at);
        assert_eq!(decoded.updated_at, state.updated_at);
    }

    #[test]
    fn client_command_message_serialization() {
        let cmd = ClientCommand::Message {
            text: "hello".to_string(),
        };
        let json = serde_json::to_string(&cmd).unwrap();
        let decoded: ClientCommand = serde_json::from_str(&json).unwrap();

        assert!(matches!(
            decoded,
            ClientCommand::Message { text } if text == "hello"
        ));
    }

    #[test]
    fn client_command_stop_serialization() {
        let cmd = ClientCommand::Stop;
        let json = serde_json::to_string(&cmd).unwrap();
        let decoded: ClientCommand = serde_json::from_str(&json).unwrap();

        assert!(matches!(decoded, ClientCommand::Stop));
    }

    #[test]
    fn server_event_text_delta_serialization() {
        let event = ServerEvent::TextDelta {
            text: "hello".to_string(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let decoded: ServerEvent = serde_json::from_str(&json).unwrap();

        assert!(matches!(
            decoded,
            ServerEvent::TextDelta { text } if text == "hello"
        ));
    }

    #[test]
    fn server_event_done_serialization() {
        let event = ServerEvent::Done {
            text: "result".to_string(),
            usage: serde_json::json!({ "total_tokens": 100 }),
            error: None,
        };
        let json = serde_json::to_string(&event).unwrap();
        let decoded: ServerEvent = serde_json::from_str(&json).unwrap();

        assert!(matches!(
            decoded,
            ServerEvent::Done { text, .. } if text == "result"
        ));
    }

    #[test]
    fn list_agent_states_empty_directory() {
        let tmp = TempDir::new().unwrap();
        let state_dir = StateDir::from_path(tmp.path().to_path_buf());
        let _agents_dir = state_dir.ensure_subdir(AGENTS_SUBDIR).unwrap();

        let states = list_agent_states(&state_dir).unwrap();
        assert!(states.is_empty(), "expected empty, got {states:?}");
    }

    #[test]
    fn list_agent_states_with_entries() {
        let tmp = TempDir::new().unwrap();
        let state_dir = StateDir::from_path(tmp.path().to_path_buf());
        let agents_root = state_dir.ensure_subdir(AGENTS_SUBDIR).unwrap();

        let agent1_path = agents_root.join("agent1");
        fs::create_dir_all(&agent1_path).unwrap();
        let first_state = AgentState {
            id: "agent1".to_string(),
            session_id: "session1".to_string(),
            socket_path: "/tmp/agent1.sock".to_string(),
            pid: 1,
            status: "running".to_string(),
            prompt: "prompt1".to_string(),
            model: "model1".to_string(),
            created_at: 100,
            updated_at: 200,
            mode: "build".to_string(),
            cwd: None,
        };
        let data1 = serde_json::to_vec_pretty(&first_state).unwrap();
        n00n_storage::atomic_write(&agent1_path.join(STATE_FILE), &data1).unwrap();

        let agent2_path = agents_root.join("agent2");
        fs::create_dir_all(&agent2_path).unwrap();
        let second_state = AgentState {
            id: "agent2".to_string(),
            session_id: "session2".to_string(),
            socket_path: "/tmp/agent2.sock".to_string(),
            pid: 2,
            status: "running".to_string(),
            prompt: "prompt2".to_string(),
            model: "model2".to_string(),
            created_at: 50,
            updated_at: 300,
            mode: "build".to_string(),
            cwd: None,
        };
        let data2 = serde_json::to_vec_pretty(&second_state).unwrap();
        n00n_storage::atomic_write(&agent2_path.join(STATE_FILE), &data2).unwrap();

        let all = list_agent_states(&state_dir).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, "agent2");
        assert_eq!(all[1].id, "agent1");
    }

    #[test]
    fn validate_agent_id_accepts_safe_ids() {
        assert!(validate_agent_id("my-agent_1").is_ok());
        assert!(validate_agent_id("a").is_ok());
        assert!(validate_agent_id(&"x".repeat(64)).is_ok());
    }

    #[test]
    fn validate_agent_id_rejects_unsafe_ids() {
        assert!(validate_agent_id("").is_err());
        assert!(validate_agent_id("a/b").is_err());
        assert!(validate_agent_id("..").is_err());
        assert!(validate_agent_id("../../../etc/passwd").is_err());
        assert!(validate_agent_id("a b").is_err());
        assert!(validate_agent_id(&"x".repeat(65)).is_err());
    }

    #[test]
    fn filter_active_agents_hides_terminal_workers() {
        let agents = vec![
            AgentRecord {
                id: "live".into(),
                backend: BackendKind::Worker,
                session_id: None,
                status: "running".into(),
                title: None,
                model: None,
                output: None,
                cwd: None,
            },
            AgentRecord {
                id: "done".into(),
                backend: BackendKind::Worker,
                session_id: None,
                status: "stopped".into(),
                title: None,
                model: None,
                output: None,
                cwd: None,
            },
        ];
        let filtered = filter_active_agents(agents);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "live");
    }

    #[test]
    fn filter_agents_by_cwd_matches_canonical_path() {
        let tmp = TempDir::new().unwrap();
        let cwd = tmp.path().to_path_buf();
        let agents = vec![
            AgentRecord {
                id: "here".into(),
                backend: BackendKind::Tui,
                session_id: Some("here".into()),
                status: "idle".into(),
                title: None,
                model: None,
                output: None,
                cwd: Some(cwd.to_string_lossy().into_owned()),
            },
            AgentRecord {
                id: "elsewhere".into(),
                backend: BackendKind::Tui,
                session_id: Some("elsewhere".into()),
                status: "idle".into(),
                title: None,
                model: None,
                output: None,
                cwd: Some("/tmp/other".into()),
            },
        ];
        let filtered = filter_agents_by_cwd(agents, &cwd);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "here");
    }

    #[test]
    fn agent_dir_rejects_path_traversal_id() {
        let tmp = TempDir::new().unwrap();
        let state_dir = StateDir::from_path(tmp.path().to_path_buf());
        assert!(agent_dir(&state_dir, "../escape").is_err());
    }

    #[test]
    fn build_team_message_uses_goal_and_appends_prompt_context() {
        let msg = build_team_message(
            "use rust",
            Some("ship feature"),
            Some("autonomous"),
            Some(8),
            true,
        )
        .unwrap();
        assert!(msg.starts_with("Use the team tool now."));
        assert!(msg.contains("ship feature"));
        assert!(msg.contains("use rust"));
        assert!(msg.contains("\"mode\":\"autonomous\""));
        assert!(msg.contains("\"max_agents\":8"));
        assert!(msg.contains("\"waves\":true"));
    }

    #[test]
    fn build_team_message_defaults_prompt_to_goal() {
        let msg = build_team_message("ship feature", None, None, None, false).unwrap();
        assert!(msg.contains("\"goal\":\"ship feature\""));
        assert!(msg.contains("\"mode\":\"autonomous\""));
    }

    #[test]
    fn build_team_message_rejects_invalid_mode() {
        assert!(build_team_message("g", None, Some("fast"), None, false).is_err());
    }

    #[test]
    fn build_workflow_message_includes_script_inputs_and_goal() {
        let msg = build_workflow_message(
            "return agent({prompt = inputs.goal})",
            Some("find bugs"),
            Some(r#"{"foo":"bar"}"#),
        )
        .unwrap();
        assert!(msg.starts_with("Use the workflow tool now."));
        assert!(msg.contains("find bugs"));
        assert!(msg.contains("bar"));
        assert!(msg.contains("return agent({prompt = inputs.goal})"));
    }

    #[test]
    fn build_task_message_uses_description_and_prompt() {
        let msg =
            build_task_message("refactor this module", Some("cleanup"), Some("refactor")).unwrap();
        assert!(msg.starts_with("Use the task tool now."));
        assert!(msg.contains("\"description\":\"refactor\""));
        assert!(msg.contains("\"prompt\":\"refactor this module\""));
    }

    #[test]
    fn build_generic_message_prepends_goal() {
        let msg = build_generic_message("do it", Some("win"));
        assert_eq!(msg, "Goal: win\n\ndo it");
    }
}
