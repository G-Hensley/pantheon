use std::collections::VecDeque;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Deserialize;
use uuid::Uuid;

/// How long an interactive pane must be silent before a caller may start a
/// headless child in the same checkout.
pub const HEADLESS_QUIET_MS: u64 = 30_000;
pub const HEADLESS_TERMINATION_GRACE: Duration = Duration::from_secs(10);
/// Interactive close remains responsive and completes cleanup promptly. Normal
/// task timeouts retain the longer grace above, where no UI callback is waiting.
pub(crate) const HEADLESS_CLOSE_GRACE: Duration = Duration::from_millis(500);
const STDERR_RING_BYTES: usize = 2 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub enum LaunchEndpoint {
    Dedicated { url: String, token: String },
    Shared,
}

impl fmt::Debug for LaunchEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dedicated { url, .. } => formatter
                .debug_struct("Dedicated")
                .field("url", url)
                .field("token", &"<redacted>")
                .finish(),
            Self::Shared => formatter.write_str("Shared"),
        }
    }
}

/// Everything Pantheon must retain to reproduce a pane's launch environment.
#[derive(Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub cwd: PathBuf,
    pub program: String,
    /// The exact argv used for the interactive pane.
    pub args: Vec<String>,
    /// Model selection kept separately so a headless command can reuse it
    /// without copying the interactive pane's argv.
    pub model_args: Vec<String>,
    /// MCP argv must remain last because Claude's `--mcp-config` is variadic.
    pub mcp_args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub endpoint: LaunchEndpoint,
}

impl LaunchSpec {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_session(
        cwd: PathBuf,
        program: String,
        pane_args: Vec<String>,
        model: Option<&str>,
        model_flag: Option<&str>,
        mcp_args: Vec<String>,
        mut mcp_env: Vec<(String, String)>,
        session_id: &str,
        endpoint: LaunchEndpoint,
    ) -> Self {
        // Trimmed because the free-model guard and the inline opencode pin
        // trim it: the flag must carry the string that was judged.
        let model = model.map(str::trim).filter(|m| !m.is_empty());
        let model_args = match (model, model_flag) {
            (Some(model), Some(flag)) => vec![flag.to_string(), model.to_string()],
            _ => Vec::new(),
        };
        // opencode v2 has no top-level model flag: `opencode -m <model>` exits
        // 1 before the TUI starts. Its pane takes the model from the inline
        // config layer instead (see `opencode_model_pin` in lib.rs), while
        // `opencode run` still takes `-m`, so `model_args` is kept for headless.
        let mut args = if normalized_program(&program) == "opencode" {
            Vec::new()
        } else {
            model_args.clone()
        };
        args.extend(pane_args);
        args.extend(mcp_args.iter().cloned());
        mcp_env.push(("PANTHEON_SESSION".to_string(), session_id.to_string()));

        Self {
            cwd,
            program,
            args,
            model_args,
            mcp_args,
            env: mcp_env,
            endpoint,
        }
    }
}

/// Pure policy check. The dispatch caller owns queueing and decides when to
/// call the runner again.
pub fn is_headless_quiet(last_output: u64, now: u64) -> bool {
    now.saturating_sub(last_output) >= HEADLESS_QUIET_MS
}

/// Platform process-tree control retained independently from the child handle
/// so app shutdown can terminate a runner owned by another thread.
pub(crate) trait ProcessTree: Send + Sync {
    fn terminate(&self) -> io::Result<()>;
    fn kill(&self) -> io::Result<()>;
}

pub(crate) struct SpawnedProcessTree {
    pub child: Child,
    pub tree: Arc<dyn ProcessTree>,
}

#[cfg(unix)]
struct UnixProcessTree {
    process_group: libc::pid_t,
}

#[cfg(unix)]
impl UnixProcessTree {
    fn signal(&self, signal: libc::c_int) -> io::Result<()> {
        // A negative pid addresses the whole process group. The child is its
        // group leader because spawn configured process_group(0).
        if unsafe { libc::kill(-self.process_group, signal) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        }
    }
}

#[cfg(unix)]
impl ProcessTree for UnixProcessTree {
    fn terminate(&self) -> io::Result<()> {
        self.signal(libc::SIGTERM)
    }

    fn kill(&self) -> io::Result<()> {
        self.signal(libc::SIGKILL)
    }
}

#[cfg(windows)]
struct WindowsProcessTree {
    job: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
// SAFETY: the Job Object handle stays valid until Drop, and Windows permits
// TerminateJobObject and CloseHandle to be called from any process thread.
unsafe impl Send for WindowsProcessTree {}
#[cfg(windows)]
// SAFETY: operations do not mutate Rust-owned memory, and the kernel
// synchronizes concurrent access to the Job Object handle.
unsafe impl Sync for WindowsProcessTree {}

#[cfg(windows)]
impl ProcessTree for WindowsProcessTree {
    fn terminate(&self) -> io::Result<()> {
        self.terminate_job()
    }

    fn kill(&self) -> io::Result<()> {
        self.terminate_job()
    }
}

#[cfg(windows)]
impl WindowsProcessTree {
    fn terminate_job(&self) -> io::Result<()> {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;

        if unsafe { TerminateJobObject(self.job, 1) } != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsProcessTree {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.job);
        }
    }
}

#[cfg(unix)]
pub(crate) fn spawn_process_tree(command: &mut Command) -> io::Result<SpawnedProcessTree> {
    use std::os::unix::process::CommandExt;

    command.process_group(0);
    let child = command.spawn()?;
    let process_group = libc::pid_t::try_from(child.id())
        .map_err(|_| io::Error::other("child pid did not fit pid_t"))?;
    Ok(SpawnedProcessTree {
        child,
        tree: Arc::new(UnixProcessTree { process_group }),
    })
}

#[cfg(windows)]
pub(crate) fn spawn_process_tree(command: &mut Command) -> io::Result<SpawnedProcessTree> {
    use std::mem::{size_of, zeroed};
    use std::os::windows::io::AsRawHandle;
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }

    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let configured = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            ptr::from_ref(&limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if configured == 0 {
        let error = io::Error::last_os_error();
        unsafe { CloseHandle(job) };
        return Err(error);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            unsafe { CloseHandle(job) };
            return Err(error);
        }
    };
    let process = child.as_raw_handle() as HANDLE;
    if unsafe { AssignProcessToJobObject(job, process) } == 0 {
        let error = io::Error::last_os_error();
        let _ = child.kill();
        let _ = child.wait();
        unsafe { CloseHandle(job) };
        return Err(error);
    }

    Ok(SpawnedProcessTree {
        child,
        tree: Arc::new(WindowsProcessTree { job }),
    })
}

pub(crate) fn terminate_process_tree(tree: &dyn ProcessTree, grace: Duration) -> io::Result<()> {
    let terminate_result = tree.terminate();
    thread::sleep(grace);
    let kill_result = tree.kill();
    match (terminate_result, kill_result) {
        (_, Ok(())) => Ok(()),
        (_, Err(kill_error)) => Err(kill_error),
    }
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HeadlessUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub turns: Option<u64>,
    pub duration_ms: Option<u64>,
    pub duration_api_ms: Option<u64>,
    /// OpenCode JSONL events successfully read so far. `None` for CLIs whose
    /// output is not an event stream.
    pub events_read: Option<u64>,
    /// One entry per tool the child was refused, named where the JSON says
    /// so, so a task that completed after being silently refused a tool is
    /// visibly different from a clean one. Empty in the common case.
    #[serde(default)]
    pub permission_denials: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HeadlessOutcome {
    pub result: String,
    pub cli_session: String,
    pub usage: Option<HeadlessUsage>,
    pub exit_code: Option<i32>,
    pub stderr: String,
}

#[derive(Debug)]
pub enum HeadlessError {
    SessionNotFound(String),
    Unsupported(String),
    SharedEndpoint(String),
    InvalidBudget,
    Spawn(io::Error),
    Input(io::Error),
    Output(io::Error),
    Wait(io::Error),
    Timeout {
        timeout: Duration,
        exit_code: Option<i32>,
        stderr: String,
    },
    BudgetExceeded {
        budget_usd: f64,
        exit_code: Option<i32>,
        stderr: String,
        usage: Box<HeadlessUsage>,
    },
    Cancelled {
        exit_code: Option<i32>,
        usage: Option<Box<HeadlessUsage>>,
    },
    Exited {
        exit_code: Option<i32>,
        message: String,
        stderr: String,
        usage: Option<Box<HeadlessUsage>>,
    },
    InvalidJson {
        error: String,
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
    },
}

impl fmt::Display for HeadlessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled { .. } => formatter.write_str("headless child cancelled"),
            Self::SessionNotFound(id) => write!(formatter, "no live session '{id}'"),
            Self::Unsupported(program) => {
                write!(
                    formatter,
                    "headless dispatch does not support {program} yet"
                )
            }
            Self::SharedEndpoint(id) => write!(
                formatter,
                "refused: {id} has no per-session endpoint; restart the pane or send a pane brief"
            ),
            Self::InvalidBudget => {
                formatter.write_str("budget_usd must be finite and greater than zero")
            }
            Self::Spawn(error) => write!(formatter, "headless child failed to spawn: {error}"),
            Self::Input(error) => write!(formatter, "headless child rejected its brief: {error}"),
            Self::Output(error) => write!(formatter, "headless child output failed: {error}"),
            Self::Wait(error) => write!(formatter, "headless child wait failed: {error}"),
            Self::Timeout {
                timeout, stderr, ..
            } => write!(
                formatter,
                "headless child exceeded {} ms: {stderr}",
                timeout.as_millis()
            ),
            Self::BudgetExceeded {
                budget_usd, usage, ..
            } => write!(
                formatter,
                "headless opencode child exceeded its ${budget_usd:.2} budget (usage so far: ${:.6}, {} event(s))",
                usage.cost_usd.unwrap_or(0.0),
                usage.events_read.unwrap_or(0)
            ),
            Self::Exited {
                exit_code,
                message,
                stderr,
                ..
            } => write!(
                formatter,
                "headless child exited {}: {}{}",
                display_exit_code(*exit_code),
                message,
                display_stderr(stderr)
            ),
            Self::InvalidJson {
                error,
                stdout,
                stderr,
                ..
            } => write!(
                formatter,
                "headless child returned invalid JSON ({error}): {stdout}{}",
                display_stderr(stderr)
            ),
        }
    }
}

impl std::error::Error for HeadlessError {}

fn display_exit_code(exit_code: Option<i32>) -> String {
    exit_code
        .map(|code| code.to_string())
        .unwrap_or_else(|| "without an exit code".to_string())
}

fn display_stderr(stderr: &str) -> String {
    if stderr.is_empty() {
        String::new()
    } else {
        format!(": {stderr}")
    }
}

#[derive(Deserialize)]
struct ClaudeJson {
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    errors: Vec<String>,
    #[serde(default)]
    subtype: String,
    #[serde(default)]
    terminal_reason: String,
    session_id: String,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    usage: Option<ClaudeTokenUsage>,
    #[serde(default)]
    total_cost_usd: Option<f64>,
    #[serde(default)]
    num_turns: Option<u64>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    duration_api_ms: Option<u64>,
    /// Present on every measured response, always empty in the runs on
    /// record; the shape of a non-empty entry has not been observed, so
    /// this is deliberately loose (`serde_json::Value`) rather than a typed
    /// struct that could fail to deserialize a shape it has never seen.
    #[serde(default)]
    permission_denials: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct ClaudeTokenUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
}

/// A denial entry's shape has never been observed non-empty (see the
/// `permission_denials` field above), so this reads defensively: a plain
/// string, or an object naming the tool under `tool_name` or `tool`,
/// whichever a real response turns out to use.
fn denial_tool_name(entry: &serde_json::Value) -> String {
    if let Some(name) = entry.as_str() {
        return name.to_string();
    }
    entry
        .get("tool_name")
        .or_else(|| entry.get("tool"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| "unknown tool".to_string())
}

fn parse_claude_output(
    stdout: &[u8],
    stderr: String,
    exit_code: Option<i32>,
) -> Result<HeadlessOutcome, HeadlessError> {
    let parsed: ClaudeJson =
        serde_json::from_slice(stdout).map_err(|error| HeadlessError::InvalidJson {
            error: error.to_string(),
            exit_code,
            stdout: String::from_utf8_lossy(stdout).into_owned(),
            stderr: stderr.clone(),
        })?;
    let permission_denials: Vec<String> = parsed
        .permission_denials
        .iter()
        .map(denial_tool_name)
        .collect();
    let usage = if parsed.usage.is_some()
        || parsed.total_cost_usd.is_some()
        || parsed.num_turns.is_some()
        || parsed.duration_ms.is_some()
        || parsed.duration_api_ms.is_some()
        || !permission_denials.is_empty()
    {
        let tokens = parsed.usage.unwrap_or(ClaudeTokenUsage {
            input_tokens: None,
            output_tokens: None,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
        });
        Some(HeadlessUsage {
            input_tokens: tokens.input_tokens,
            output_tokens: tokens.output_tokens,
            cache_creation_input_tokens: tokens.cache_creation_input_tokens,
            cache_read_input_tokens: tokens.cache_read_input_tokens,
            cost_usd: parsed.total_cost_usd,
            turns: parsed.num_turns,
            duration_ms: parsed.duration_ms,
            duration_api_ms: parsed.duration_api_ms,
            events_read: None,
            permission_denials,
        })
    } else {
        None
    };

    if parsed.is_error || exit_code != Some(0) {
        let mut details = parsed.errors;
        if let Some(result) = parsed.result.filter(|s| !s.is_empty()) {
            details.push(result);
        }
        if !parsed.subtype.is_empty() {
            details.push(parsed.subtype);
        }
        if !parsed.terminal_reason.is_empty() {
            details.push(parsed.terminal_reason);
        }
        return Err(HeadlessError::Exited {
            exit_code,
            message: details.join(": "),
            stderr,
            usage: usage.map(Box::new),
        });
    }

    Ok(HeadlessOutcome {
        result: parsed.result.ok_or_else(|| HeadlessError::InvalidJson {
            error: "successful JSON result is missing result text".into(),
            exit_code,
            stdout: String::from_utf8_lossy(stdout).into_owned(),
            stderr: stderr.clone(),
        })?,
        cli_session: parsed.session_id,
        usage,
        exit_code,
        stderr,
    })
}

/// `opencode run --format json` writes one JSON event per line rather than
/// Claude's single JSON object, so every event this project has observed
/// (`step_start`, `text`, `step_finish`, `error`) is matched by tag and
/// anything else (a tool call, a patch, a future event kind) is ignored
/// through `#[serde(other)]` rather than failing the whole parse.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum OpencodeEvent {
    #[serde(rename = "text")]
    Text(OpencodeTextEvent),
    #[serde(rename = "step_finish")]
    StepFinish(OpencodeStepFinishEvent),
    #[serde(rename = "error")]
    Error(OpencodeErrorEvent),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct OpencodeTextEvent {
    #[serde(rename = "sessionID")]
    session_id: String,
    part: OpencodeTextPart,
}

#[derive(Deserialize)]
struct OpencodeTextPart {
    id: String,
    text: String,
}

#[derive(Deserialize)]
struct OpencodeStepFinishEvent {
    #[serde(rename = "sessionID")]
    session_id: String,
    part: OpencodeStepFinishPart,
}

#[derive(Deserialize)]
struct OpencodeStepFinishPart {
    #[serde(default)]
    tokens: OpencodeTokens,
    #[serde(default)]
    cost: Option<f64>,
}

#[derive(Deserialize, Default)]
struct OpencodeTokens {
    #[serde(default)]
    input: Option<u64>,
    #[serde(default)]
    output: Option<u64>,
    #[serde(default)]
    cache: Option<OpencodeCacheTokens>,
}

#[derive(Deserialize, Default)]
struct OpencodeCacheTokens {
    #[serde(default)]
    write: Option<u64>,
    #[serde(default)]
    read: Option<u64>,
}

#[derive(Deserialize)]
struct OpencodeErrorEvent {
    #[serde(rename = "sessionID", default)]
    session_id: Option<String>,
    error: OpencodeErrorBody,
}

#[derive(Deserialize)]
struct OpencodeErrorBody {
    #[serde(default)]
    name: String,
    #[serde(default)]
    data: Option<OpencodeErrorData>,
}

#[derive(Deserialize, Default)]
struct OpencodeErrorData {
    #[serde(default)]
    message: String,
}

/// The one event accumulator used by both the complete-stream parser and the
/// live stdout reader. Keeping token and cost accounting here prevents a
/// budget-stop report from disagreeing with a normally completed run.
#[derive(Default)]
struct OpencodeStream {
    session_id: String,
    // (part id, text) in first-seen order; a repeated id overwrites its text
    // in place, so a truly streamed part still ends with its final content.
    text_parts: Vec<(String, String)>,
    input_tokens: u64,
    output_tokens: u64,
    cache_write: u64,
    cache_read: u64,
    cost_usd: f64,
    saw_usage: bool,
    error_message: Option<String>,
    events_read: u64,
}

impl OpencodeStream {
    fn apply(&mut self, event: OpencodeEvent) {
        self.events_read += 1;
        match event {
            OpencodeEvent::Text(event) => {
                if self.session_id.is_empty() {
                    self.session_id = event.session_id;
                }
                match self
                    .text_parts
                    .iter_mut()
                    .find(|(id, _)| *id == event.part.id)
                {
                    Some(existing) => existing.1 = event.part.text,
                    None => self.text_parts.push((event.part.id, event.part.text)),
                }
            }
            OpencodeEvent::StepFinish(event) => {
                if self.session_id.is_empty() {
                    self.session_id = event.session_id;
                }
                self.saw_usage = true;
                self.input_tokens += event.part.tokens.input.unwrap_or(0);
                self.output_tokens += event.part.tokens.output.unwrap_or(0);
                if let Some(cache) = event.part.tokens.cache {
                    self.cache_write += cache.write.unwrap_or(0);
                    self.cache_read += cache.read.unwrap_or(0);
                }
                self.cost_usd += event.part.cost.unwrap_or(0.0);
            }
            OpencodeEvent::Error(event) => {
                if let Some(id) = event.session_id {
                    if self.session_id.is_empty() {
                        self.session_id = id;
                    }
                }
                let message = event
                    .error
                    .data
                    .map(|data| data.message)
                    .filter(|message| !message.is_empty())
                    .unwrap_or(event.error.name);
                self.error_message = Some(message);
            }
            OpencodeEvent::Other => {}
        }
    }

    fn usage(&self) -> Option<HeadlessUsage> {
        self.saw_usage.then(|| HeadlessUsage {
            input_tokens: Some(self.input_tokens),
            output_tokens: Some(self.output_tokens),
            cache_creation_input_tokens: Some(self.cache_write),
            cache_read_input_tokens: Some(self.cache_read),
            cost_usd: Some(self.cost_usd),
            events_read: Some(self.events_read),
            ..Default::default()
        })
    }

    fn result(&self) -> String {
        self.text_parts
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

fn parse_opencode_event(line: &[u8]) -> Result<OpencodeEvent, serde_json::Error> {
    serde_json::from_slice(line)
}

/// Parses the complete recorded stream after the child has exited. The live
/// reader uses the same `OpencodeStream` accumulator to report its progress.
fn parse_opencode_output(
    stdout: &[u8],
    stderr: String,
    exit_code: Option<i32>,
) -> Result<HeadlessOutcome, HeadlessError> {
    let stdout_text = String::from_utf8_lossy(stdout).into_owned();
    let mut stream = OpencodeStream::default();

    for line in stdout_text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let event =
            parse_opencode_event(line.as_bytes()).map_err(|error| HeadlessError::InvalidJson {
                error: error.to_string(),
                exit_code,
                stdout: stdout_text.clone(),
                stderr: stderr.clone(),
            })?;
        stream.apply(event);
    }

    let usage = stream.usage();
    let result = stream.result();

    if let Some(message) = stream.error_message {
        return Err(HeadlessError::Exited {
            exit_code,
            message,
            stderr,
            usage: usage.map(Box::new),
        });
    }
    if exit_code != Some(0) {
        return Err(HeadlessError::Exited {
            exit_code,
            message: if result.is_empty() {
                "opencode exited without emitting an error event".to_string()
            } else {
                result
            },
            stderr,
            usage: usage.map(Box::new),
        });
    }
    if result.is_empty() {
        return Err(HeadlessError::InvalidJson {
            error: "successful JSON stream carried no text part".into(),
            exit_code,
            stdout: stdout_text,
            stderr,
        });
    }

    Ok(HeadlessOutcome {
        result,
        cli_session: stream.session_id,
        usage,
        exit_code,
        stderr,
    })
}

fn normalized_program(program: &str) -> String {
    program
        .to_ascii_lowercase()
        .trim_end_matches(".exe")
        .trim_end_matches(".cmd")
        .to_string()
}

/// Both CLIs ship as npm packages, so on Windows the real binary is a `.cmd`
/// shim that needs a shell to resolve; `cmd.exe /c <program>` is how the
/// interactive pane already launches either one.
fn program_command(program: &str) -> Command {
    #[cfg(windows)]
    {
        let mut command = Command::new("cmd.exe");
        command.arg("/c");
        command.arg(program);
        command
    }
    #[cfg(not(windows))]
    {
        Command::new(program)
    }
}

fn build_claude_command(spec: &LaunchSpec, cli_session: &str, budget_usd: f64) -> Command {
    let headless_args = [
        "-p".to_string(),
        "--output-format".to_string(),
        "json".to_string(),
        "--session-id".to_string(),
        cli_session.to_string(),
        "--permission-mode".to_string(),
        "acceptEdits".to_string(),
        "--permission-prompts".to_string(),
        "none".to_string(),
        "--max-budget-usd".to_string(),
        budget_usd.to_string(),
    ];

    let mut command = program_command(&spec.program);
    command.args(headless_args);
    command.args(&spec.model_args);
    // Must stay last because Claude treats every following argument as another
    // MCP config path.
    command.args(&spec.mcp_args);
    command.current_dir(&spec.cwd);
    command.envs(spec.env.iter().map(|(key, value)| (key, value)));
    command
}

/// `opencode run` reads its message from stdin when no positional message is
/// given, so the brief travels the same way it does for Claude's print mode
/// and for the same reasons (see `docs/design/headless-dispatch/design.md`):
/// argv is readable by every local process, on Windows it is parsed by
/// `cmd.exe` before the `.cmd` shim sees it (the `BatBadBut` class,
/// CVE-2024-27980), and every platform caps it far below the size of a long
/// brief. Nothing the conductor wrote is ever placed on the command line.
/// `opencode` has no `--mcp-config`-style flag: the pane's MCP wiring already
/// lives in `spec.env` (`OPENCODE_CONFIG`, see `agent_mcp_wiring`), so it
/// rides along for free, and `spec.mcp_args` carries the `--standalone` that
/// makes opencode v2 read it. v2 removed `run --dir` (it exits 1 on the flag),
/// so the working directory is the child's cwd alone. It has no CLI flag to
/// cap spend the way Claude's
/// `--max-budget-usd` does. `HeadlessChild` therefore reads its JSONL stream
/// incrementally and stops the process tree when cumulative `step_finish`
/// cost exceeds the admitted `budget_usd`.
fn build_opencode_command(spec: &LaunchSpec) -> Command {
    let mut command = program_command(&spec.program);
    command.arg("run");
    command.arg("--format").arg("json");
    command.args(&spec.model_args);
    command.args(&spec.mcp_args);
    command.current_dir(&spec.cwd);
    command.envs(spec.env.iter().map(|(key, value)| (key, value)));
    command
}

enum ReaderResult {
    Stdout(io::Result<Vec<u8>>),
    Stderr(io::Result<Vec<u8>>),
    /// A valid OpenCode JSONL event has arrived. The usage snapshot is sent
    /// after every event so the wait loop can stop before the next one when a
    /// `step_finish` pushes cumulative cost past the admitted budget.
    OpencodeProgress(Option<HeadlessUsage>),
}

struct RawOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
    budget_exceeded: Option<HeadlessUsage>,
    input_error: Option<io::Error>,
}

/// Which parser `wait` applies to the collected stdout. Kept on the child
/// rather than re-derived from `spec.program` at wait time, since a raw
/// `Command` built straight from a fixture or test fixture has no
/// `LaunchSpec` to re-derive it from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HeadlessProgram {
    Claude,
    Opencode,
}

pub(crate) struct HeadlessChild {
    child: Child,
    tree: Arc<dyn ProcessTree>,
    cli_session: String,
    program: HeadlessProgram,
    opencode_budget_usd: Option<f64>,
    started: Instant,
    input: Option<JoinHandle<io::Result<()>>>,
    reader_rx: mpsc::Receiver<ReaderResult>,
    readers: Vec<JoinHandle<()>>,
}

impl HeadlessChild {
    pub(crate) fn spawn(
        pane_id: &str,
        spec: &LaunchSpec,
        brief: &str,
        budget_usd: f64,
    ) -> Result<Self, HeadlessError> {
        if matches!(spec.endpoint, LaunchEndpoint::Shared) {
            return Err(HeadlessError::SharedEndpoint(pane_id.to_string()));
        }
        let program = match normalized_program(&spec.program).as_str() {
            "claude" => HeadlessProgram::Claude,
            "opencode" => HeadlessProgram::Opencode,
            _ => return Err(HeadlessError::Unsupported(spec.program.clone())),
        };
        if !budget_usd.is_finite() || budget_usd <= 0.0 {
            return Err(HeadlessError::InvalidBudget);
        }

        let cli_session = Uuid::new_v4().to_string();
        match program {
            HeadlessProgram::Claude => {
                let command = build_claude_command(spec, &cli_session, budget_usd);
                Self::spawn_command(command, brief, cli_session, program)
            }
            HeadlessProgram::Opencode => {
                let command = build_opencode_command(spec);
                let mut child = Self::spawn_command(command, brief, cli_session, program)?;
                child.opencode_budget_usd = Some(budget_usd);
                Ok(child)
            }
        }
    }

    fn spawn_command(
        mut command: Command,
        brief: &str,
        cli_session: String,
        program: HeadlessProgram,
    ) -> Result<Self, HeadlessError> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let started = Instant::now();
        let mut process = spawn_process_tree(&mut command).map_err(HeadlessError::Spawn)?;
        let stdout = process.child.stdout.take().ok_or_else(|| {
            HeadlessError::Spawn(io::Error::other("headless stdout was not piped"))
        })?;
        let stderr = process.child.stderr.take().ok_or_else(|| {
            HeadlessError::Spawn(io::Error::other("headless stderr was not piped"))
        })?;
        let (reader_tx, reader_rx) = mpsc::channel();
        let stdout_tx = reader_tx.clone();
        let stdout_reader = thread::spawn(move || {
            let result = match program {
                HeadlessProgram::Claude => {
                    let mut stdout = stdout;
                    let mut bytes = Vec::new();
                    stdout.read_to_end(&mut bytes).map(|_| bytes)
                }
                HeadlessProgram::Opencode => read_opencode_stdout(stdout, &stdout_tx),
            };
            let _ = stdout_tx.send(ReaderResult::Stdout(result));
        });
        let stderr_reader = thread::spawn(move || {
            let result = read_stderr_ring(stderr, STDERR_RING_BYTES);
            let _ = reader_tx.send(ReaderResult::Stderr(result));
        });

        let input = process.child.stdin.take().map(|mut stdin| {
            let brief = brief.as_bytes().to_vec();
            thread::spawn(move || stdin.write_all(&brief))
        });

        Ok(Self {
            child: process.child,
            tree: process.tree,
            cli_session,
            program,
            opencode_budget_usd: None,
            started,
            input,
            reader_rx,
            readers: vec![stdout_reader, stderr_reader],
        })
    }

    pub(crate) fn cli_session(&self) -> &str {
        &self.cli_session
    }

    pub(crate) fn process_tree(&self) -> Arc<dyn ProcessTree> {
        self.tree.clone()
    }

    pub(crate) fn wait(mut self, timeout: Duration) -> Result<HeadlessOutcome, HeadlessError> {
        let raw = self.collect_output(timeout, HEADLESS_TERMINATION_GRACE)?;
        let exit_code = raw.status.code();
        let stderr = String::from_utf8_lossy(&raw.stderr).into_owned();
        if raw.timed_out {
            return Err(HeadlessError::Timeout {
                timeout,
                exit_code,
                stderr,
            });
        }
        if let Some(usage) = raw.budget_exceeded {
            return Err(HeadlessError::BudgetExceeded {
                budget_usd: self
                    .opencode_budget_usd
                    .expect("OpenCode budget is set at spawn"),
                exit_code,
                stderr,
                usage: Box::new(usage),
            });
        }
        if let Some(error) = raw.input_error {
            return Err(HeadlessError::Input(error));
        }
        match self.program {
            HeadlessProgram::Claude => parse_claude_output(&raw.stdout, stderr, exit_code),
            HeadlessProgram::Opencode => parse_opencode_output(&raw.stdout, stderr, exit_code),
        }
    }

    fn collect_output(
        &mut self,
        timeout: Duration,
        termination_grace: Duration,
    ) -> Result<RawOutput, HeadlessError> {
        let deadline = self.started + timeout;
        let mut stdout = None;
        let mut stderr = None;
        let mut timed_out = false;
        let mut budget_exceeded = None;
        while stdout.is_none() || stderr.is_none() {
            let now = Instant::now();
            let message = if budget_exceeded.is_some() {
                self.reader_rx
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
            } else if now >= deadline {
                Err(mpsc::RecvTimeoutError::Timeout)
            } else {
                self.reader_rx.recv_timeout(deadline - now)
            };
            match message {
                Ok(ReaderResult::Stdout(result)) => stdout = Some(result),
                Ok(ReaderResult::Stderr(result)) => stderr = Some(result),
                Ok(ReaderResult::OpencodeProgress(usage)) => {
                    if !timed_out && budget_exceeded.is_none() {
                        if let (Some(budget_usd), Some(usage)) = (self.opencode_budget_usd, usage) {
                            if usage.cost_usd.is_some_and(|cost| cost > budget_usd) {
                                terminate_process_tree(self.tree.as_ref(), termination_grace)
                                    .map_err(HeadlessError::Output)?;
                                budget_exceeded = Some(usage);
                            }
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    timed_out = true;
                    terminate_process_tree(self.tree.as_ref(), termination_grace)
                        .map_err(HeadlessError::Output)?;
                    while stdout.is_none() || stderr.is_none() {
                        match self.reader_rx.recv().map_err(|_| {
                            HeadlessError::Output(io::Error::other(
                                "headless output readers disconnected",
                            ))
                        })? {
                            ReaderResult::Stdout(result) => stdout = Some(result),
                            ReaderResult::Stderr(result) => stderr = Some(result),
                            ReaderResult::OpencodeProgress(_) => {}
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(HeadlessError::Output(io::Error::other(
                        "headless output readers disconnected",
                    )))
                }
            }
        }

        for reader in self.readers.drain(..) {
            reader.join().map_err(|_| {
                HeadlessError::Output(io::Error::other("headless output reader panicked"))
            })?;
        }
        let stdout = stdout.unwrap().map_err(HeadlessError::Output)?;
        let stderr = stderr.unwrap().map_err(HeadlessError::Output)?;
        // Both pipes are drained before probing or waiting, so neither child
        // stream can fill and deadlock the parent at process exit. Keep the
        // deadline active even if a child closes its pipes and continues to run.
        let status = loop {
            if let Some(status) = self.child.try_wait().map_err(HeadlessError::Wait)? {
                break status;
            }
            if !timed_out && budget_exceeded.is_none() && Instant::now() >= deadline {
                timed_out = true;
                terminate_process_tree(self.tree.as_ref(), termination_grace)
                    .map_err(HeadlessError::Output)?;
                break self.child.wait().map_err(HeadlessError::Wait)?;
            }
            thread::sleep(Duration::from_millis(10));
        };
        let input_error = self.input.take().and_then(|input| match input.join() {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => Some(io::Error::other("headless input writer panicked")),
        });
        Ok(RawOutput {
            status,
            stdout,
            stderr,
            timed_out,
            budget_exceeded,
            input_error,
        })
    }
}

fn read_opencode_stdout(
    stdout: impl Read,
    progress_tx: &mpsc::Sender<ReaderResult>,
) -> io::Result<Vec<u8>> {
    let mut reader = BufReader::new(stdout);
    let mut bytes = Vec::new();
    let mut line = Vec::new();
    let mut stream = OpencodeStream::default();
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&line);
        if line.iter().all(|byte| byte.is_ascii_whitespace()) {
            continue;
        }
        // Keep malformed output in `bytes` so the complete-stream parser can
        // return its existing InvalidJson result after the child exits.
        if let Ok(event) = parse_opencode_event(&line) {
            stream.apply(event);
            if progress_tx
                .send(ReaderResult::OpencodeProgress(stream.usage()))
                .is_err()
            {
                break;
            }
        }
    }
    Ok(bytes)
}

fn read_stderr_ring(mut stderr: impl Read, capacity: usize) -> io::Result<Vec<u8>> {
    let mut ring = VecDeque::with_capacity(capacity);
    let mut buffer = [0u8; 8 * 1024];
    loop {
        let read = stderr.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        for byte in &buffer[..read] {
            if ring.len() == capacity {
                ring.pop_front();
            }
            ring.push_back(*byte);
        }
    }
    Ok(ring.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::{
        build_claude_command, build_opencode_command, is_headless_quiet, parse_claude_output,
        parse_opencode_output, spawn_process_tree, terminate_process_tree, HeadlessChild,
        HeadlessError, HeadlessProgram, LaunchEndpoint, LaunchSpec, HEADLESS_QUIET_MS,
    };
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::{Duration, Instant};
    #[cfg(unix)]
    use std::{fs, os::unix::fs::PermissionsExt};

    fn spec(endpoint: LaunchEndpoint) -> LaunchSpec {
        LaunchSpec::for_session(
            PathBuf::from("/tmp/pantheon-session"),
            "claude".to_string(),
            vec!["--dangerously-skip-permissions".to_string()],
            Some("claude-sonnet-4-5"),
            Some("--model"),
            vec![
                "--mcp-config".to_string(),
                "/tmp/pantheon-session/claude-mcp.json".to_string(),
            ],
            vec![("PANTHEON_MCP_TOKEN".to_string(), "secret".to_string())],
            "sess-4",
            endpoint,
        )
    }

    #[test]
    fn success_requires_result_text() {
        assert!(matches!(
            parse_claude_output(
                br#"{"session_id":"uuid","is_error":false}"#,
                String::new(),
                Some(0)
            ),
            Err(HeadlessError::InvalidJson { .. })
        ));
    }

    #[test]
    fn measured_budget_error_retains_error_array_and_usage_without_result() {
        let error = parse_claude_output(br#"{"session_id":"uuid","is_error":true,"subtype":"error_max_budget_usd","terminal_reason":"budget_exhausted","errors":["Reached maximum budget ($0.05)"],"total_cost_usd":0.24,"usage":{"input_tokens":1,"cache_creation_input_tokens":2000}}"#, String::new(), Some(1)).unwrap_err();
        match error {
            HeadlessError::Exited {
                exit_code,
                message,
                usage,
                ..
            } => {
                assert_eq!(exit_code, Some(1));
                assert!(message.contains("Reached maximum budget ($0.05)"));
                assert!(message.contains("budget_exhausted"));
                assert_eq!(usage.unwrap().cost_usd, Some(0.24));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn json_error_flag_at_exit_zero_is_still_an_error() {
        assert!(matches!(
            parse_claude_output(
                br#"{"session_id":"uuid","is_error":true,"result":"failed"}"#,
                String::new(),
                Some(0)
            ),
            Err(HeadlessError::Exited { .. })
        ));
    }

    #[test]
    fn a_successful_run_carries_its_permission_denials_by_tool_name() {
        let outcome = parse_claude_output(
            br#"{"session_id":"uuid","is_error":false,"result":"done",
                "permission_denials":[{"tool_name":"Bash"},{"tool":"WebFetch"},"Read"]}"#,
            String::new(),
            Some(0),
        )
        .unwrap();
        let usage = outcome.usage.expect("denials imply usage");
        assert_eq!(usage.permission_denials, vec!["Bash", "WebFetch", "Read"]);
    }

    #[test]
    fn no_denials_is_the_common_case_and_stays_empty() {
        let outcome = parse_claude_output(
            br#"{"session_id":"uuid","is_error":false,"result":"done","permission_denials":[]}"#,
            String::new(),
            Some(0),
        )
        .unwrap();
        assert!(outcome
            .usage
            .map(|u| u.permission_denials.is_empty())
            .unwrap_or(true));
    }

    #[test]
    fn launch_spec_retains_dedicated_endpoint_and_exact_pane_launch() {
        let endpoint = LaunchEndpoint::Dedicated {
            url: "http://127.0.0.1:43123/mcp".to_string(),
            token: "secret".to_string(),
        };
        let spec = spec(endpoint.clone());

        assert_eq!(spec.endpoint, endpoint);
        assert_eq!(spec.cwd, PathBuf::from("/tmp/pantheon-session"));
        assert_eq!(spec.program, "claude");
        assert_eq!(
            spec.args,
            [
                "--model",
                "claude-sonnet-4-5",
                "--dangerously-skip-permissions",
                "--mcp-config",
                "/tmp/pantheon-session/claude-mcp.json",
            ]
        );
        assert_eq!(
            spec.env
                .last()
                .map(|(key, value)| (key.as_str(), value.as_str())),
            Some(("PANTHEON_SESSION", "sess-4"))
        );
    }

    #[test]
    fn launch_spec_retains_the_shared_fallback_without_a_token() {
        let spec = spec(LaunchEndpoint::Shared);
        assert_eq!(spec.endpoint, LaunchEndpoint::Shared);
        assert_eq!(
            spec.mcp_args,
            ["--mcp-config", "/tmp/pantheon-session/claude-mcp.json"]
        );
    }

    #[test]
    fn quiet_gate_is_anchored_to_last_output_and_handles_clock_saturation() {
        assert!(!is_headless_quiet(1_000, 1_000 + HEADLESS_QUIET_MS - 1));
        assert!(is_headless_quiet(1_000, 1_000 + HEADLESS_QUIET_MS));
        assert!(!is_headless_quiet(2_000, 1_000));
    }

    #[test]
    fn claude_command_uses_print_mode_budget_model_and_mcp_config_last() {
        let spec = spec(LaunchEndpoint::Dedicated {
            url: "http://127.0.0.1:43123/mcp".to_string(),
            token: "secret".to_string(),
        });
        let command = build_claude_command(&spec, "cli-session", 1.25);
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        // On Windows the program runs through `cmd.exe /c <program>`, so the
        // headless arguments begin after those two.
        #[cfg(windows)]
        {
            assert_eq!(&args[..2], ["/c", "claude"]);
        }
        #[cfg(windows)]
        let args = args[2..].to_vec();

        assert_eq!(
            args,
            [
                "-p",
                "--output-format",
                "json",
                "--session-id",
                "cli-session",
                "--permission-mode",
                "acceptEdits",
                "--permission-prompts",
                "none",
                "--max-budget-usd",
                "1.25",
                "--model",
                "claude-sonnet-4-5",
                "--mcp-config",
                "/tmp/pantheon-session/claude-mcp.json",
            ]
        );
        assert!(!args.iter().any(|arg| arg == "--max-turns"));
        assert_eq!(
            command.get_current_dir(),
            Some(std::path::Path::new("/tmp/pantheon-session"))
        );
        assert_eq!(
            command
                .get_envs()
                .find(|(key, _)| *key == "PANTHEON_SESSION"),
            Some((
                std::ffi::OsStr::new("PANTHEON_SESSION"),
                Some(std::ffi::OsStr::new("sess-4"))
            ))
        );
    }

    #[test]
    fn parses_claude_json_fixture_with_session_and_usage() {
        let outcome = parse_claude_output(
            include_bytes!("../tests/fixtures/claude-output.json"),
            String::new(),
            Some(0),
        )
        .unwrap();

        assert_eq!(outcome.result, "Implemented and verified the change.");
        assert_eq!(outcome.cli_session, "4f1ea546-80af-4fad-a3c9-9fc94892561e");
        assert_eq!(outcome.exit_code, Some(0));
        let usage = outcome.usage.unwrap();
        assert_eq!(usage.input_tokens, Some(412));
        assert_eq!(usage.output_tokens, Some(287));
        assert_eq!(usage.cache_creation_input_tokens, Some(203));
        assert_eq!(usage.cache_read_input_tokens, Some(1100));
        assert_eq!(usage.cost_usd, Some(0.037));
        assert_eq!(usage.turns, Some(3));
        assert_eq!(usage.duration_ms, Some(1842));
        assert_eq!(usage.duration_api_ms, Some(1301));
    }

    #[test]
    fn shared_endpoint_is_refused_before_spawning() {
        let error = match HeadlessChild::spawn(
            "sess-shared",
            &spec(LaunchEndpoint::Shared),
            "brief",
            1.0,
        ) {
            Ok(_) => panic!("a shared endpoint cannot identify its headless child"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            HeadlessError::SharedEndpoint(ref id) if id == "sess-shared"
        ));
        assert_eq!(
            error.to_string(),
            "refused: sess-shared has no per-session endpoint; restart the pane or send a pane brief"
        );
    }

    #[test]
    fn codex_is_unsupported_in_this_increment() {
        let mut launch = spec(LaunchEndpoint::Dedicated {
            url: "http://127.0.0.1:43123/mcp".to_string(),
            token: "secret".to_string(),
        });
        launch.program = "codex".to_string();
        let error = match HeadlessChild::spawn("sess-4", &launch, "brief", 1.0) {
            Ok(_) => panic!("codex must not spawn until it gets its own headless increment"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            HeadlessError::Unsupported(ref found) if found == "codex"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn readers_drain_one_megabyte_of_stderr_without_deadlocking() {
        let mut command = Command::new("sh");
        command.args(["-c", "head -c 1048576 /dev/zero >&2"]);
        let mut child = HeadlessChild::spawn_command(
            command,
            "",
            "reader-test".to_string(),
            HeadlessProgram::Claude,
        )
        .unwrap();

        let raw = child
            .collect_output(Duration::from_secs(5), Duration::from_millis(100))
            .unwrap();
        assert!(raw.status.success());
        assert!(!raw.timed_out);
        assert_eq!(raw.stderr.len(), 2 * 1024);
        assert!(raw.stderr.iter().all(|byte| *byte == 0));
    }

    #[cfg(unix)]
    #[test]
    fn timeout_terminates_the_whole_process_tree() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 60 & sleep 60"]);
        let mut child = HeadlessChild::spawn_command(
            command,
            "",
            "timeout-test".to_string(),
            HeadlessProgram::Claude,
        )
        .unwrap();

        let raw = child
            .collect_output(Duration::from_millis(20), Duration::from_millis(50))
            .unwrap();
        assert!(raw.timed_out);
    }

    #[cfg(unix)]
    #[test]
    fn timeout_still_applies_after_a_child_closes_both_output_pipes() {
        let mut command = Command::new("sh");
        command.args(["-c", "exec 1>&- 2>&-; sleep 60"]);
        let mut child = HeadlessChild::spawn_command(
            command,
            "",
            "closed-pipes-test".to_string(),
            HeadlessProgram::Claude,
        )
        .unwrap();

        let started = Instant::now();
        let raw = child
            .collect_output(Duration::from_millis(20), Duration::from_millis(50))
            .unwrap();
        assert!(raw.timed_out);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[test]
    fn unix_process_tree_kills_a_shell_and_both_sleep_children() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 60 & sleep 60"]);
        let mut process = spawn_process_tree(&mut command).unwrap();
        let process_group = process.child.id() as libc::pid_t;

        terminate_process_tree(process.tree.as_ref(), Duration::from_millis(100)).unwrap();
        process.child.wait().unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let result = unsafe { libc::kill(-process_group, 0) };
            if result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "process group {process_group} survived termination"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn opencode_spec(endpoint: LaunchEndpoint) -> LaunchSpec {
        LaunchSpec::for_session(
            PathBuf::from("/tmp/pantheon-session"),
            "opencode".to_string(),
            Vec::new(),
            Some("ollama/llama3"),
            Some("-m"),
            // What `agent_mcp_wiring` returns for opencode; see its arm in lib.rs.
            vec!["--standalone".to_string()],
            vec![(
                "OPENCODE_CONFIG".to_string(),
                "/tmp/pantheon-session/opencode.json".to_string(),
            )],
            "sess-4",
            endpoint,
        )
    }

    #[test]
    fn opencode_pane_argv_carries_no_model_flag_but_headless_keeps_it() {
        // opencode v2 has no top-level model flag: `opencode -m <model>` exits
        // 1 before the TUI starts. `-m` exists only on `opencode run`, so the
        // pane argv must omit it while the headless argv keeps it. The pane's
        // model travels in the inline config layer instead.
        let spec = opencode_spec(LaunchEndpoint::Dedicated {
            url: "http://127.0.0.1:43123/mcp".to_string(),
            token: "secret".to_string(),
        });
        assert_eq!(spec.args, ["--standalone"]);
        assert_eq!(spec.model_args, ["-m", "ollama/llama3"]);
    }

    #[test]
    fn model_flag_value_is_trimmed_like_the_guard_and_the_pin_trim_it() {
        // The free-model guard and the inline pin both trim the id. An
        // untrimmed `-m " x "` would hand `opencode run` a different string
        // from the one that was judged and pinned.
        let spec = LaunchSpec::for_session(
            PathBuf::from("/tmp"),
            "opencode".to_string(),
            Vec::new(),
            Some("  ollama/llama3\t"),
            Some("-m"),
            vec!["--standalone".to_string()],
            Vec::new(),
            "sess-trim",
            LaunchEndpoint::Dedicated {
                url: "http://127.0.0.1:43123/mcp".to_string(),
                token: "secret".to_string(),
            },
        );
        assert_eq!(spec.model_args, ["-m", "ollama/llama3"]);
    }

    #[test]
    fn a_blank_model_reaches_no_cli_as_an_empty_flag_value() {
        // A blank model means "none chosen", so this layer drops the flag for
        // every program instead of passing `--model ""`. claude and codex then
        // run on their own default. opencode never gets that far in
        // production: the free-model guard refuses a blank model before
        // launch, so it is covered here only as this function's own contract.
        for (program, flag) in [("claude", "--model"), ("codex", "-m"), ("opencode", "-m")] {
            for blank in ["", "   ", "\t"] {
                let spec = LaunchSpec::for_session(
                    PathBuf::from("/tmp"),
                    program.to_string(),
                    Vec::new(),
                    Some(blank),
                    Some(flag),
                    vec!["--standalone".to_string()],
                    Vec::new(),
                    "sess-blank-model",
                    LaunchEndpoint::Dedicated {
                        url: "http://127.0.0.1:43123/mcp".to_string(),
                        token: "secret".to_string(),
                    },
                );
                assert!(
                    spec.model_args.is_empty(),
                    "{program} {blank:?}: {:?}",
                    spec.model_args
                );
                // Only the wiring argument is left: no flag, no empty value.
                assert_eq!(spec.args, ["--standalone"], "{program} {blank:?}");
            }
        }
    }

    #[test]
    fn opencode_command_runs_json_format_standalone_with_model_and_no_dir_flag() {
        let spec = opencode_spec(LaunchEndpoint::Dedicated {
            url: "http://127.0.0.1:43123/mcp".to_string(),
            token: "secret".to_string(),
        });
        let command = build_opencode_command(&spec);
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        // On Windows the program runs through `cmd.exe /c <program>`, so the
        // opencode arguments begin after those two, same as Claude's test.
        #[cfg(windows)]
        {
            assert_eq!(&args[..2], ["/c", "opencode"]);
        }
        #[cfg(windows)]
        let args = args[2..].to_vec();

        assert_eq!(
            args,
            [
                "run",
                "--format",
                "json",
                "-m",
                "ollama/llama3",
                "--standalone",
            ]
        );
        // opencode v2 removed `run --dir` and exits 1 on it. The working
        // directory is the child's cwd, which is all v2 offers.
        assert_eq!(
            command.get_current_dir(),
            Some(std::path::Path::new("/tmp/pantheon-session"))
        );
        // The pane's MCP wiring rides in `env` (`OPENCODE_CONFIG`), not argv;
        // see `agent_mcp_wiring`'s `"opencode"` arm in lib.rs.
        assert_eq!(
            command
                .get_envs()
                .find(|(key, _)| *key == "OPENCODE_CONFIG"),
            Some((
                std::ffi::OsStr::new("OPENCODE_CONFIG"),
                Some(std::ffi::OsStr::new("/tmp/pantheon-session/opencode.json"))
            ))
        );
    }

    /// The brief never touches argv: not the option parser (a leading `-`),
    /// not `cmd.exe` (its metacharacters), and not any argv size ceiling
    /// (200 000 bytes is past Linux's 128 KiB per-element cap and far past
    /// Windows' 8 191-character `cmd.exe` line). The fake binary records what
    /// arrived on stdin, and the test asserts it byte for byte.
    #[cfg(unix)]
    #[test]
    fn opencode_brief_travels_over_stdin_and_never_argv() {
        let fixture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/opencode-output.jsonl"
        );
        let scratch = tempfile::tempdir().unwrap();
        let received = scratch.path().join("received");
        let script = scratch.path().join("fake-opencode");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nfor arg in \"$@\"; do case \"$arg\" in *calc*) exit 99;; esac; done\ncat > '{}'\ncat '{fixture}'\n",
                received.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();

        let mut brief = String::from(
            "-x do the task\" & calc.exe & echo \"%COMSPEC% /c whoami > out.txt | `id` $(id)\n",
        );
        brief.push_str(&"y".repeat(200_000));

        // The command comes from `build_opencode_command` itself, with the
        // fake binary as the program, so the script's argv guard runs over
        // the real argument list and would catch a regression that put the
        // brief back on it. `spawn` hands the brief to `spawn_command`
        // unchanged, which is the delivery exercised here.
        let spec = LaunchSpec::for_session(
            scratch.path().to_path_buf(),
            script.to_string_lossy().into_owned(),
            Vec::new(),
            Some("ollama/llama3"),
            Some("-m"),
            // As `agent_mcp_wiring` supplies it, so the argv is the real one.
            vec!["--standalone".to_string()],
            Vec::new(),
            "sess-4",
            LaunchEndpoint::Dedicated {
                url: "http://127.0.0.1:43123/mcp".to_string(),
                token: "secret".to_string(),
            },
        );
        let command = build_opencode_command(&spec);
        assert!(
            command.get_args().count() >= 6,
            "the guard below is only meaningful over a real argument list"
        );
        let child = HeadlessChild::spawn_command(
            command,
            &brief,
            "opencode-stdin-test".to_string(),
            HeadlessProgram::Opencode,
        )
        .unwrap();
        let outcome = child.wait(Duration::from_secs(10)).unwrap();

        assert_eq!(fs::read_to_string(&received).unwrap(), brief);
        assert_eq!(outcome.cli_session, "ses_f4faf50a6ffe67GHvPhuteMbsa");
    }

    #[test]
    fn parses_opencode_jsonl_fixture_with_session_and_usage() {
        let outcome = parse_opencode_output(
            include_bytes!("../tests/fixtures/opencode-output.jsonl"),
            String::new(),
            Some(0),
        )
        .unwrap();

        assert_eq!(
            outcome.result,
            "I don't have the ability to generate original text, but I can provide two \
             concise sentences about the ocean:\n\n1. The ocean is vast and mysterious, \
             covering over 70% of Earth's surface.  \n2. Its deep blues hide secret life \
             forms that glide silently through the water.  "
        );
        assert_eq!(outcome.cli_session, "ses_f4faf50a6ffe67GHvPhuteMbsa");
        assert_eq!(outcome.exit_code, Some(0));
        let usage = outcome.usage.unwrap();
        assert_eq!(usage.input_tokens, Some(4));
        assert_eq!(usage.output_tokens, Some(63));
        assert_eq!(usage.cache_creation_input_tokens, Some(0));
        assert_eq!(usage.cache_read_input_tokens, Some(14019));
        // Local model: opencode itself reports $0, not an unknown cost. See
        // `build_opencode_command`'s doc comment on why that is reported as
        // written rather than degraded to `None`.
        assert_eq!(usage.cost_usd, Some(0.0));
        assert_eq!(usage.events_read, Some(3));
    }

    #[cfg(unix)]
    #[test]
    fn opencode_budget_stop_kills_the_tree_and_retains_usage_so_far() {
        let scratch = tempfile::tempdir().unwrap();
        let script = scratch.path().join("fake-opencode");
        fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"step_finish\",\"sessionID\":\"ses_budget\",\"part\":{\"tokens\":{\"input\":2,\"output\":3,\"cache\":{\"write\":4,\"read\":5}},\"cost\":0.40}}'\nprintf '%s\\n' '{\"type\":\"step_finish\",\"sessionID\":\"ses_budget\",\"part\":{\"tokens\":{\"input\":7,\"output\":11,\"cache\":{\"write\":13,\"read\":17}},\"cost\":0.20}}'\nsleep 60 & sleep 60\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();

        let mut command = Command::new("sh");
        command.arg(&script);
        let mut child = HeadlessChild::spawn_command(
            command,
            "",
            "opencode-budget-stop".to_string(),
            HeadlessProgram::Opencode,
        )
        .unwrap();
        child.opencode_budget_usd = Some(0.50);
        let process_group = child.child.id() as libc::pid_t;
        let started = Instant::now();
        let error = child.wait(Duration::from_secs(45)).unwrap_err();

        match error {
            HeadlessError::BudgetExceeded {
                budget_usd, usage, ..
            } => {
                assert_eq!(budget_usd, 0.50);
                assert_eq!(usage.input_tokens, Some(9));
                assert_eq!(usage.output_tokens, Some(14));
                assert_eq!(usage.cache_creation_input_tokens, Some(17));
                assert_eq!(usage.cache_read_input_tokens, Some(22));
                assert!((usage.cost_usd.unwrap() - 0.60).abs() < f64::EPSILON);
                assert_eq!(usage.events_read, Some(2));
            }
            other => panic!("expected budget stop, got {other}"),
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "budget stop waited for the fake process instead of terminating it"
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let result = unsafe { libc::kill(-process_group, 0) };
            if result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "budget-stop process group {process_group} survived termination"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn opencode_under_budget_completes_with_the_incremental_totals() {
        let scratch = tempfile::tempdir().unwrap();
        let script = scratch.path().join("fake-opencode");
        fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"text\",\"sessionID\":\"ses_under\",\"part\":{\"id\":\"p1\",\"text\":\"done\"}}'\nprintf '%s\\n' '{\"type\":\"step_finish\",\"sessionID\":\"ses_under\",\"part\":{\"tokens\":{\"input\":2,\"output\":3},\"cost\":0.40}}'\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();

        let mut command = Command::new("sh");
        command.arg(&script);
        let mut child = HeadlessChild::spawn_command(
            command,
            "",
            "opencode-under-budget".to_string(),
            HeadlessProgram::Opencode,
        )
        .unwrap();
        child.opencode_budget_usd = Some(0.50);
        let outcome = child.wait(Duration::from_secs(5)).unwrap();

        assert_eq!(outcome.result, "done");
        let usage = outcome.usage.unwrap();
        assert_eq!(usage.cost_usd, Some(0.40));
        assert_eq!(usage.input_tokens, Some(2));
        assert_eq!(usage.events_read, Some(2));
    }

    #[cfg(unix)]
    #[test]
    fn opencode_costless_step_finish_does_not_stop_the_budget() {
        let scratch = tempfile::tempdir().unwrap();
        let script = scratch.path().join("fake-opencode");
        fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"text\",\"sessionID\":\"ses_free\",\"part\":{\"id\":\"p1\",\"text\":\"done\"}}'\nprintf '%s\\n' '{\"type\":\"step_finish\",\"sessionID\":\"ses_free\",\"part\":{\"tokens\":{}}}'\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();

        let mut command = Command::new("sh");
        command.arg(&script);
        let mut child = HeadlessChild::spawn_command(
            command,
            "",
            "opencode-costless-step".to_string(),
            HeadlessProgram::Opencode,
        )
        .unwrap();
        child.opencode_budget_usd = Some(0.01);
        let outcome = child.wait(Duration::from_secs(5)).unwrap();

        assert_eq!(outcome.result, "done");
        assert_eq!(outcome.usage.unwrap().cost_usd, Some(0.0));
    }

    #[test]
    fn opencode_error_event_is_reported_with_its_message() {
        let error = parse_opencode_output(
            br#"{"type":"error","timestamp":1789663971130,"sessionID":"ses_f4fb6fa08ffeDAooJb645z28jf","error":{"name":"UnknownError","data":{"message":"Unexpected server error. Check server logs for details.","ref":"err_a04b968d"}}}"#,
            String::new(),
            Some(1),
        )
        .unwrap_err();
        match error {
            HeadlessError::Exited {
                exit_code, message, ..
            } => {
                assert_eq!(exit_code, Some(1));
                assert_eq!(
                    message,
                    "Unexpected server error. Check server logs for details."
                );
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn opencode_success_with_no_text_parts_is_reported_as_invalid_json() {
        assert!(matches!(
            parse_opencode_output(
                br#"{"type":"step_finish","timestamp":1,"sessionID":"ses_x","part":{"id":"p1","reason":"stop","messageID":"m1","sessionID":"ses_x","type":"step-finish","tokens":{"total":1,"input":1,"output":0,"reasoning":0,"cache":{"write":0,"read":0}},"cost":0}}"#,
                String::new(),
                Some(0)
            ),
            Err(HeadlessError::InvalidJson { .. })
        ));
    }

    /// The acceptance test for pantheon#58: a fake `opencode` binary sleeps
    /// past the 30s ceiling that cancels the same request in an interactive
    /// pane (measured at 30.4s/30.5s, see BACKLOG.md's archived "Dispatch
    /// headlessly" section and issue #57), then emits a JSON stream captured
    /// once from the real CLI (`tests/fixtures/opencode-output.jsonl`, see
    /// the PR description for the exact command). Headless measured
    /// 32.7s/33.2s against the same request, so this sleeps 31s: past the
    /// pane's ceiling, short of the measured headless completion, run for
    /// real rather than simulated so a truncation defect in the reader
    /// threads would actually show up.
    #[cfg(unix)]
    #[test]
    fn opencode_headless_completes_past_the_interactive_thirty_second_timeout() {
        let fixture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/opencode-output.jsonl"
        );
        let scratch = tempfile::tempdir().unwrap();
        let script = scratch.path().join("fake-opencode");
        fs::write(&script, format!("#!/bin/sh\nsleep 31\ncat '{fixture}'\n")).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();

        let command = Command::new(&script);
        let started = Instant::now();
        let child = HeadlessChild::spawn_command(
            command,
            "",
            "opencode-timeout-test".to_string(),
            HeadlessProgram::Opencode,
        )
        .unwrap();

        let outcome = child.wait(Duration::from_secs(50)).unwrap();

        assert!(
            started.elapsed() >= Duration::from_secs(31),
            "the fake binary must actually run past the 30s ceiling for this to prove anything"
        );
        assert_eq!(
            outcome.result,
            "I don't have the ability to generate original text, but I can provide two \
             concise sentences about the ocean:\n\n1. The ocean is vast and mysterious, \
             covering over 70% of Earth's surface.  \n2. Its deep blues hide secret life \
             forms that glide silently through the water.  "
        );
        assert_eq!(outcome.cli_session, "ses_f4faf50a6ffe67GHvPhuteMbsa");
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.usage.unwrap().output_tokens, Some(63));
    }
}
