// Pantheon "shared brain": an in-process MCP server on loopback that every agent
// CLI connects to. Agents publish decisions/facts/broadcasts and read the shared
// context, so one agent's decision instantly becomes another's knowledge. The
// tool handlers touch app state directly (same process), and each write emits a
// `context-changed` event so the sidebar updates live.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::response::IntoResponse;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::tower::StreamableHttpService;
use rmcp::transport::streamable_http_server::StreamableHttpServerConfig;
use rmcp::{tool, tool_handler, tool_router, ServerHandler};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

/// Conservative limit for host-independent notices. Explicit dispatch uses
/// the current target's measured allowance; unknown hosts retain this ceiling.
const MAX_INJECTION_BYTES: usize = crate::pane_input::LEGACY_MAX_BYTES + 1;

/// How far an injection exceeds what can be delivered intact, or `None` if it
/// fits. Bytes, not chars: the truncation is a byte-buffer effect.
fn injection_overage(injection: &str) -> Option<usize> {
    let len = injection.len();
    // `>=`, not `>`: at exactly 1024 there is one complete leading chunk, and
    // it is the one that gets dropped.
    (len >= MAX_INJECTION_BYTES).then(|| len - MAX_INJECTION_BYTES + 1)
}

/// The refusal for a brief too long to deliver whole, or `None` to proceed.
///
/// A free function for the same reason `dispatch_precheck` is one: `Shared`
/// needs a Tauri `AppHandle` and cannot be built in a unit test, so policy
/// that lives inside a method is policy nothing can assert on.
///
/// The message has to give the conductor the move, not just the verdict. It is
/// read by a model deciding what to do next, and "too long" alone invites a
/// retry of the same brief.
fn oversize_refusal(injection: &str) -> Option<String> {
    oversize_refusal_at(injection, MAX_INJECTION_BYTES - 1)
}

fn oversize_refusal_at(injection: &str, maximum: usize) -> Option<String> {
    (injection.len() > maximum).then(|| {
        let over = injection.len() - maximum;
        format!(
            "brief is {over} bytes too long to deliver intact ({} bytes; the most that \
             can be delivered is {}). Longer briefs exceed the verified limit for this target. \
             Split this into smaller tasks, or shorten it and point \
             the agent at a file for the detail, or use headless: true for Claude.",
            injection.len(),
            maximum
        )
    })
}

/// Collapse CR/LF into spaces so an injected message stays on one terminal
/// line. Embedded CR/LF characters can become unintended submit events in a
/// target CLI. Preserves all other whitespace, because quoted commands and
/// code fragments may depend on it. Shared by every message Pantheon types
/// into a pane: a dispatch brief, a retarget, a review request, a rework
/// notice.
fn single_line(s: &str) -> String {
    s.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

fn dispatch_prompt(conductor: &str, task_id: &str, task: &str) -> String {
    dispatch_prompt_raw(conductor, task_id, &single_line(task))
}

fn dispatch_prompt_raw(conductor: &str, task_id: &str, task: &str) -> String {
    crate::pane_input::dispatch_prompt(conductor, task_id, task)
}

/// Truncate `s` to at most `max_bytes`, on a char boundary, marking the cut.
/// Byte-based to match `MAX_INJECTION_BYTES`, which measures the same way.
fn truncate_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes.saturating_sub(3);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// Build an injection from a fixed wrapper and one variable part, shrinking
/// the variable part to fit `MAX_INJECTION_BYTES` rather than refusing.
///
/// This is the other half of size handling from `oversize_refusal`: a
/// dispatch has a caller to hand a refusal back to, but a review request or
/// rework notice is typed in on its own, by `drain_pane`, with nobody on
/// the line to refuse to. Truncating instead is safe here specifically
/// because the full text stays reachable by id through `get_task_result`:
/// nothing is actually lost, only what reaches the terminal is shortened.
fn fit_injection(build: impl Fn(&str) -> String, variable: &str) -> String {
    let full = build(variable);
    match injection_overage(&full) {
        None => full,
        Some(over) => {
            let trimmed = truncate_bytes(variable, variable.len().saturating_sub(over));
            build(&trimmed)
        }
    }
}

/// What a reviewer's terminal receives when a task reaches them for review.
fn review_request_notice(id: &str, target: &str, brief: &str) -> String {
    let brief = single_line(&truncate_chars(brief, TASK_ECHO_CHARS));
    fit_injection(
        |v| {
            format!(
                "[pantheon] Review task {id} from {target}: {v} Call the pantheon \
                 get_task_result tool with that id for the result, then review_task with \
                 verdict approve or rework."
            )
        },
        &brief,
    )
}

/// What a target's terminal receives when its reviewer sends a task back.
fn rework_notice(id: &str, reviewer: &str, findings: &str) -> String {
    let stored_bytes = findings.len();
    let findings = single_line(findings);
    let build = |text: &str| {
        format!(
            "[pantheon] Task {id} sent back by {reviewer}: {text} Fix, then call the \
         pantheon complete_task tool again with task_id \"{id}\"."
        )
    };
    let complete = build(&findings);
    if injection_overage(&complete).is_none() {
        return complete;
    }
    // Reserve the retrieval instruction before fitting the preview. The worker
    // must never mistake a shortened preview for the complete findings.
    fit_injection(
        |preview| {
            format!(
                "[pantheon] Task {id} sent back by {reviewer}. Findings truncated \
             ({} of {} normalized bytes; {stored_bytes} stored bytes). Before editing, call pantheon \
             get_task_result with task_id \"{id}\" for the complete findings. \
             Preview: {preview} Then fix and call complete_task with task_id \"{id}\".",
                preview.strip_suffix("...").unwrap_or(preview).len(),
                findings.len()
            )
        },
        &findings,
    )
}

/// What a pane is told, in its own terminal, at the moment it becomes conductor.
///
/// This is *typed into the composer and left there unsent*: see `set_conductor`
/// for why. That shapes the text: it has to be short enough to read at a glance
/// and to type after, because the user is expected to append their actual first
/// instruction to it and send both together.
///
/// So this carries only what MCP cannot: the role is live *now*, and who is
/// actually running. The playbook for writing a task, recording decisions, and
/// choosing subagents versus sessions is already in BRAIN_INSTRUCTIONS, which
/// every agent receives on connect. Repeating it here just buried the two facts
/// that were new.
fn conductor_briefing(peers: &[String]) -> String {
    // Single line: a newline lands in most composers as a submit, which would
    // fire this off half-written: exactly what we are avoiding.
    let roster = if peers.is_empty() {
        "No other sessions are open yet: request_session asks the human for the panes you need (or Ctrl+Shift+K).".to_string()
    } else {
        format!(
            "Live sessions you can dispatch to: {}. If all are busy, request_session asks for more.",
            // Just id, kind, and model. `roster_lines` also carries brain= and the
            // conductor marker, which are useful in list_sessions output but are
            // noise in a line the user has to read and type around; the agent can
            // call list_sessions for the full picture.
            peers
                .iter()
                .map(|l| {
                    let l = l.trim_start_matches("- ").replace('\n', " ");
                    match l.find(" brain=") {
                        Some(i) => l[..i].to_string(),
                        None => l,
                    }
                })
                .collect::<Vec<_>>()
                .join("; ")
        )
    };
    format!(
        "[pantheon] You are now the conductor of this workspace. \
{roster} \
Each is a live agent idling until you give it work. Use the pantheon dispatch tool rather than doing separable work yourself; it returns immediately, so fan out every independent piece and collect with get_task_result. "
    )
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Entry {
    pub kind: String, // "decision" | "fact" | "broadcast"
    pub author: String,
    pub topic: String,
    pub body: String,
    pub ts_ms: u64,
    pub room: String, // which brain this belongs to
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Default)]
pub struct AgentSession {
    pub name: String,
    pub kind: String,
    /// The model id the user selected at launch, or empty when none was given.
    /// Empty is a deliberate distinction from "unknown": an empty string means
    /// the user chose not to pass one, and the CLI picked its own default.
    #[serde(default)]
    pub model: String,
}

/// One dispatched unit of work, from the conductor to another session.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Task {
    #[serde(default = "pane_mode")]
    pub mode: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub cli_session: String,
    #[serde(default)]
    pub usage: Option<Usage>,
    /// The headless budget in effect for this task, in US dollars. `None` for
    /// a pane-mode task, which has no per-run budget of its own.
    /// `serde(default)` for the same reason as the other headless fields:
    /// tasks written before this existed predate it and load as `None`.
    #[serde(default)]
    pub budget_usd: Option<f64>,
    pub id: String,
    pub from: String,
    pub target: String,
    pub task: String,
    /// "pending" | "overdue" | "in_review" | "rework" | "done" | "cancelled"
    /// | "error" | "abandoned".
    /// "overdue" is non-terminal: still running, result still accepted.
    /// "in_review" and "rework" are also non-terminal: the work exists but has
    /// not been signed off, which is the whole point of them being distinct
    /// from "done".
    /// "abandoned" is terminal and means the pane holding this work is gone. It
    /// is deliberately distinct from "cancelled", which a human chose, and from
    /// "overdue", which is still working. Collapsing the three loses the only
    /// question a conductor actually has: is anyone still doing this.
    pub status: String,
    pub result: String,
    pub ts_ms: u64,
    /// Session that must sign off before this counts as done. Empty means the
    /// conductor waived review, which is the honest way to express "a typo fix
    /// does not need a round trip" without leaving it to whoever remembers.
    ///
    /// `serde(default)` is load-bearing: every task already written to
    /// `brain.jsonl` predates this field, and a workspace must not lose its
    /// history to a schema change.
    #[serde(default)]
    pub reviewer: String,
    /// What the reviewer said, kept whether they approved or rejected. A
    /// rejection whose reasons are discarded makes the next attempt guesswork.
    #[serde(default)]
    pub findings: String,
    /// When this task reached a terminal state, if it has. Distinct from
    /// `ts_ms`, which is stamped once at dispatch and never moves: reading
    /// that as a completion time says a task "finished" the moment it was
    /// handed out.
    ///
    /// `None` while the task is still live, including `in_review` and
    /// `rework`: neither is finished, so neither may claim a finish time.
    ///
    /// This is what lets the UI tell a result that just arrived from one that
    /// was already sitting in the store at startup. Without it, a restart
    /// cannot distinguish them and announces the whole history at once.
    ///
    /// `serde(default)` for the same reason as the fields above: tasks already
    /// written to `brain.jsonl` predate it, and they load as `None`, which is
    /// the honest answer for a task whose finish time was never recorded.
    #[serde(default)]
    pub done_ms: Option<u64>,
    /// Questions this task's agent put to the conductor, with their answers.
    ///
    /// Kept on the task rather than thrown away after delivery because a
    /// question answered and then lost is one the next agent asks again. This
    /// is a decision made mid-task, and the reasoning behind a brief is exactly
    /// what the brief had to compress out.
    ///
    /// The last entry with an empty `answer` is the open question; there is at
    /// most one, because asking blocks. `serde(default)` for the same reason as
    /// the fields above: older records predate it and load as empty.
    #[serde(default)]
    pub exchanges: Vec<Exchange>,
    /// True while this task is `in_review` or `rework` and its named reviewer
    /// is not live. Not abandonment: the submitted work already exists, so a
    /// dead reviewer means nobody will sign it off, not that nothing is there
    /// to sign off on. Set and cleared by the same sweep that abandons a dead
    /// target, so it is never stale by more than one reconciliation.
    ///
    /// `serde(default)` for the same reason as the fields above: tasks already
    /// written to `brain.jsonl` predate it and load as `false`, which is the
    /// honest answer before the first sweep has looked.
    #[serde(default)]
    pub reviewer_gone: bool,
    /// Whether the message this task owes its own pane has reached it: the
    /// review request for an `in_review` task (to `reviewer`), or the rework
    /// notice for a `rework` task (to `target`). Meaningless, and left
    /// `true`, for every other status: there is nothing to notify about.
    ///
    /// `serde(default)` loads every task written before this field as
    /// `false`: "not yet delivered". That is the honest answer for an
    /// `in_review` or `rework` task from before Pantheon had any delivery
    /// mechanism at all, and it is also the useful one, closing what
    /// BACKLOG.md's "review request was never delivered" entry named: a
    /// workspace upgrading mid-run retries exactly the notifications that
    /// never had anywhere to go.
    #[serde(default)]
    pub notice_delivered: bool,
    /// First-load recovery never attaches a prior process's assignment to a
    /// restored pane ID. For in_review this suspends assignment until an
    /// explicit reassignment; for abandoned work it explains the interruption.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub recovery_reason: String,
}

fn headless_ready(activity_age_ms: Option<u64>, connected: bool) -> bool {
    connected && activity_age_ms.is_some_and(|age| age >= crate::headless::HEADLESS_QUIET_MS)
}

fn abandon_headless_on_load(tasks: &mut [Task]) -> Vec<Task> {
    let mut changed = Vec::new();
    for t in tasks
        .iter_mut()
        .filter(|t| t.mode == "headless" && is_open(&t.status))
    {
        t.status = STATUS_ABANDONED.into();
        t.done_ms = Some(Shared::now_ms());
        if t.result.is_empty() {
            t.result = "headless task abandoned after app restart".into();
        }
        changed.push(t.clone());
    }
    changed
}

/// Recover pane assignments once per app run, before any restored pane can
/// drain them. A session ID identifies a pane, not its previous process.
fn recover_pane_tasks_on_load(tasks: &mut [Task], now_ms: u64) -> Vec<Task> {
    let mut changed = Vec::new();
    for task in tasks
        .iter_mut()
        .filter(|t| t.mode == "pane" && is_open(&t.status))
    {
        if !task.recovery_reason.is_empty() {
            continue;
        }
        task.recovery_reason = if task.status == "in_review" {
            "App restarted. Submitted work is preserved; explicitly reassign the review before proceeding."
        } else {
            "App restarted. The previous pane process cannot report this task's completion. Inspect preserved work before explicitly reassigning or dispatching again."
        }.into();
        // Neither queued briefs nor unseen review/rework notices may replay
        // into a new process solely because its pane ID happens to match.
        task.notice_delivered = true;
        if task.status == "in_review" {
            task.reviewer_gone = true;
        } else {
            task.status = STATUS_ABANDONED.into();
            task.done_ms = Some(now_ms);
            task.reviewer_gone = false;
        }
        changed.push(task.clone());
    }
    changed
}

fn review_assignment_interrupted(task: &Task) -> bool {
    task.status == "in_review" && !task.recovery_reason.is_empty()
}

/// Append a `permission denials: <n> (<tool names>)` line when the run's
/// usage carries any, so a task that completed after being silently refused
/// a tool reads differently from a clean one (design section 6's silent-
/// denial mitigation). A no-op, returning `result` unchanged, when there are
/// none, which is the common case.
fn append_denial_note(mut result: String, usage: Option<&Usage>) -> String {
    let denials = usage
        .map(|u| u.permission_denials.as_slice())
        .unwrap_or(&[]);
    if !denials.is_empty() {
        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str(&format!(
            "permission denials: {} ({})",
            denials.len(),
            denials.join(", ")
        ));
    }
    result
}

fn apply_headless_exit(
    t: &mut Task,
    outcome: &Result<crate::headless::HeadlessOutcome, crate::headless::HeadlessError>,
    now: u64,
) {
    use crate::headless::HeadlessError;
    let (code, failure) = match outcome {
        Ok(o) => {
            t.usage = o.usage.clone();
            // The registered UUID is authoritative; retain it on errors too.
            if t.cli_session.is_empty() {
                t.cli_session = o.cli_session.clone();
            }
            (
                o.exit_code,
                if o.exit_code == Some(0) {
                    None
                } else {
                    Some(o.stderr.clone())
                },
            )
        }
        Err(HeadlessError::Exited {
            exit_code,
            message,
            stderr,
            usage,
        }) => {
            t.usage = usage.as_deref().cloned();
            (
                *exit_code,
                Some(if message.is_empty() {
                    stderr.clone()
                } else {
                    message.clone()
                }),
            )
        }
        Err(HeadlessError::Cancelled { exit_code, usage }) => {
            t.usage = usage.as_deref().cloned();
            (*exit_code, Some("headless child cancelled".into()))
        }
        Err(HeadlessError::InvalidJson {
            exit_code,
            stderr,
            error,
            ..
        }) => (
            *exit_code,
            Some(if stderr.is_empty() {
                format!("invalid JSON: {error}")
            } else {
                stderr.clone()
            }),
        ),
        Err(HeadlessError::Timeout {
            exit_code,
            timeout,
            stderr,
        }) => (
            *exit_code,
            Some(format!(
                "wall-clock cap exceeded ({} ms): {stderr}",
                timeout.as_millis()
            )),
        ),
        Err(HeadlessError::BudgetExceeded {
            budget_usd, usage, ..
        }) => {
            t.usage = Some(usage.as_ref().clone());
            (
                None,
                Some(format!(
                    "opencode budget cap exceeded (${budget_usd:.2}); process tree stopped"
                )),
            )
        }
        Err(error) => (None, Some(error.to_string())),
    };
    t.exit_code = code;
    if accepts_result(&t.status) {
        if let Some(reason) = failure {
            t.status = if matches!(
                outcome,
                Err(HeadlessError::SessionNotFound(_) | HeadlessError::Cancelled { .. })
            ) {
                "cancelled"
            } else {
                "error"
            }
            .into();
            t.done_ms = Some(now);
            t.result = append_denial_note(
                format!(
                    "exited {}: {reason}",
                    code.map(|c| c.to_string())
                        .unwrap_or_else(|| "unknown".into())
                ),
                t.usage.as_ref(),
            );
        }
    }
}

fn pane_mode() -> String {
    "pane".to_string()
}

pub type Usage = crate::headless::HeadlessUsage;
const HEADLESS_MAX_MS: u64 = 2 * TASK_OVERDUE_MS;
/// Applied when a conductor dispatches headless without naming `budget_usd`.
/// A cold-cache first call alone can bill $0.17 to $0.25 in cache_creation
/// before any real work happens (measured fact, category
/// `headless-measurement`), so this has to leave real headroom above that,
/// not merely above zero.
const HEADLESS_BUDGET_DEFAULT_USD: f64 = 5.00;
/// Refused outright above this, never silently clamped: a conductor asking
/// for more than this is almost always a mistyped amount, and clamping it
/// would hide that instead of surfacing it.
const HEADLESS_BUDGET_CEILING_USD: f64 = 25.00;

/// The budget a headless dispatch should run with: the conductor's own
/// figure when they gave one and it is usable, the default otherwise, or a
/// refusal when it is not usable. Non-finite and non-positive amounts are
/// refused rather than defaulted, on the theory that a conductor who typed
/// one meant it, and silently ignoring a bad value is worse than saying so.
fn effective_headless_budget(requested: Option<f64>) -> Result<f64, String> {
    let Some(requested) = requested else {
        return Ok(HEADLESS_BUDGET_DEFAULT_USD);
    };
    if !requested.is_finite() || requested <= 0.0 {
        return Err(format!(
            "budget_usd must be a finite number greater than zero, got {requested}"
        ));
    }
    if requested > HEADLESS_BUDGET_CEILING_USD {
        return Err(format!(
            "budget_usd {requested} exceeds the ${HEADLESS_BUDGET_CEILING_USD:.2} ceiling; dispatch again under that"
        ));
    }
    Ok(requested)
}

/// One question from a working agent and the conductor's answer to it.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Default)]
pub struct Exchange {
    pub question: String,
    /// Empty while the question is still open.
    pub answer: String,
    pub asked_ms: u64,
}

/// Terminal states: the ones that stamp `done_ms` and never accept a result
/// afterwards. `in_review` and `rework` are deliberately absent: the work
/// exists but has not been signed off, which is the whole point of them.
///
/// `abandoned` is terminal because the pane that held the work no longer
/// exists. Its per-session MCP endpoint was shut down with it (see
/// `release_session`), so there is no longer any caller that could report a
/// result for the task. This is the one terminal state nobody chose.
fn is_terminal(status: &str) -> bool {
    matches!(status, "done" | "cancelled" | "error" | "abandoned")
}

/// The status a task reaches when the pane doing it is gone.
///
/// A named constant rather than a bare string because this value is compared in
/// five places and written in three, and a typo in any of them produces a task
/// that is silently neither open nor terminal.
pub const STATUS_ABANDONED: &str = "abandoned";

/// The status a task holds while its agent waits on an answer from the
/// conductor. Open, not terminal: the agent is alive and the work is unfinished.
pub const STATUS_BLOCKED: &str = "blocked";

/// The status a freshly dispatched (or redirected) task holds while its
/// target pane is occupied: recorded, but not yet typed into any terminal.
/// Open, not terminal, and deliberately not counted as "busy" the way
/// `pending` is (see `attribute_open_tasks`), because nothing is running
/// yet for it to be slow at. `drain_pane` is what moves a task off this
/// status once its pane is free.
pub const STATUS_QUEUED: &str = "queued";

/// How many tasks may sit queued behind one pane at once. A ceiling for the
/// same reason `MAX_IN_FLIGHT` and `MAX_QUESTIONS_PER_TASK` are: a
/// conductor that keeps dispatching to a pane that never catches up should
/// be told to stop and reconsider, not let the queue grow without limit.
const QUEUE_CAP: usize = 3;

/// How many questions one task may put to the conductor.
///
/// A pane that can interrupt the conductor can do so in a loop, and the
/// conductor's context is the scarce resource in a long session. Same reasoning
/// as `MAX_IN_FLIGHT`, and the same shape of answer: a hard ceiling that
/// refuses rather than a heuristic that hopes.
const MAX_QUESTIONS_PER_TASK: usize = 5;

/// How long a blocked agent waits for its answer before giving up and deciding
/// for itself.
///
/// Bounded for the same reason `wait_for_tasks` is: a conductor that never
/// answers must not strand a pane forever. On expiry the agent is told to use
/// its own judgement and say what it assumed, which is strictly better than
/// stalling, and the question stays on the task so the record is not lost.
const ASK_TIMEOUT_SECS: u64 = 900;

/// How often a blocked agent re-checks for its answer.
const ASK_POLL_MS: u64 = 1500;

const STORE_FILE: &str = "brain.jsonl";

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
enum StoreRecord {
    Entry(Entry),
    Session(AgentSession),
    Task(Box<Task>),
}

#[derive(Default)]
struct StoredBrain {
    entries: Vec<Entry>,
    sessions: Vec<AgentSession>,
    tasks: Vec<Task>,
}

fn load_brain(dir: &Path) -> StoredBrain {
    let Ok(contents) = fs::read_to_string(dir.join(STORE_FILE)) else {
        return StoredBrain::default();
    };
    let mut brain = StoredBrain::default();
    for record in contents
        .lines()
        .filter_map(|line| serde_json::from_str::<StoreRecord>(line).ok())
    {
        match record {
            StoreRecord::Entry(entry) => brain.entries.push(entry),
            StoreRecord::Session(session) => {
                if let Some(existing) = brain.sessions.iter_mut().find(|s| s.name == session.name) {
                    *existing = session;
                } else {
                    brain.sessions.push(session);
                }
            }
            StoreRecord::Task(task) => {
                let task = *task;
                if let Some(existing) = brain.tasks.iter_mut().find(|t| t.id == task.id) {
                    *existing = task;
                } else {
                    brain.tasks.push(task);
                }
            }
        }
    }
    brain
}

fn append_record(dir: &Path, record: &StoreRecord) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut line = serde_json::to_string(record).map_err(std::io::Error::other)?;
    line.push('\n');
    append_line(&dir.join(STORE_FILE), &line)
}

/// Guardrails. Note that depth is bounded structurally: only the conductor may
/// dispatch, so a dispatched agent cannot dispatch onward.
///
/// How many dispatched tasks may be queued or running at once. This bounds
/// how much unattended work can be open at one time, not how much may ever
/// be dispatched: a slot comes back by itself when a task leaves the states
/// `is_in_flight` names, so there is nothing for a human to reset.
///
/// The count is over the loaded project's task list, like pane occupancy
/// and the per-pane queue: `load_project_storage` swaps that list on a
/// project switch, so another project's open tasks are not counted here.
const MAX_IN_FLIGHT: usize = 40;

/// Whether a task in `status` holds one of the `MAX_IN_FLIGHT` slots: it is
/// waiting for its target (`queued`) or its target owes work on it
/// (`pending`, `overdue`, `blocked`, `rework`).
///
/// `in_review` is open but deliberately not counted. Its work is already
/// submitted, so nothing is queued or running for it, and a pane task in
/// review is the one open state that outlives both its pane and an app
/// restart: `abandon_lost` and `recover_pane_tasks_on_load` preserve it.
/// Counting it would let unreviewed work from an earlier run hold slots
/// until a human cleared them, which is the manual reset this cap replaced.
///
/// Every status counted here ends without a reset: the task finishes or is
/// cancelled, or its pane closes (`abandon_lost`), or the app restarts
/// (`recover_pane_tasks_on_load`, `abandon_headless_on_load`). Stop frees
/// only `pending` and `queued` pane work and open headless work. A slot can
/// still be held for as long as a live pane sits silent on its task;
/// `cancel_task` or closing the pane ends that.
fn is_in_flight(status: &str) -> bool {
    matches!(
        status,
        "pending" | "overdue" | "rework" | STATUS_BLOCKED | STATUS_QUEUED
    )
}

fn in_flight_count(tasks: &[Task]) -> usize {
    tasks.iter().filter(|t| is_in_flight(&t.status)).count()
}

/// What a caller is told when `MAX_IN_FLIGHT` is reached. One wording for
/// dispatch and for reviving an abandoned task, so the conductor reads the
/// same move either way. `in_flight` is the real count, which a review
/// rejection can leave above the limit.
fn in_flight_refusal(in_flight: usize) -> String {
    format!(
        "Dispatch capacity is full: {in_flight} tasks are queued or running and the limit is \
         {MAX_IN_FLIGHT}. A slot frees by itself when a task finishes or is cancelled. To free \
         one sooner: collect finished work with wait_for_tasks, answer a blocked task with \
         answer_question, or cancel work that is no longer needed with cancel_task. Then try again."
    )
}

/// Dispatch capacity for the loaded project, derived from its task list on
/// every read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct DispatchCapacity {
    pub in_flight: usize,
    pub limit: usize,
    /// Carried rather than left for a reader to compute: review rejections
    /// (`in_review` back to `rework`) are not admissions and can lift
    /// `in_flight` above `limit`, where a subtraction would underflow.
    pub free: usize,
}

impl DispatchCapacity {
    pub fn of(tasks: &[Task]) -> Self {
        let in_flight = in_flight_count(tasks);
        Self {
            in_flight,
            limit: MAX_IN_FLIGHT,
            free: MAX_IN_FLIGHT.saturating_sub(in_flight),
        }
    }
}

/// How long before a still-running task is reported as "overdue".
///
/// This is a reporting threshold, not a deadline. Nothing here cancels an
/// agent: the dispatched CLI keeps working, and its `complete_task` call is
/// still accepted afterwards. Crossing this line only changes what the
/// conductor is told, so that a slow task is visible without its result being
/// thrown away.
///
/// Twenty minutes because real dispatched work routinely runs past ten. A
/// threshold most tasks trip is noise, and noise gets ignored.
const TASK_OVERDUE_MS: u64 = 20 * 60 * 1000;

/// How long `wait_for_tasks` waits when the caller does not say.
///
/// Measured 2026-09-03: a Claude Code pane's MCP transport kills the call
/// somewhere between 45 and 110 seconds ("The operation timed out"), while a
/// 45 second call reliably returns. The previous ten-minute default never
/// fired on that host at all: the transport gave up first, so the caller got
/// a transport error rather than the honest "still running" this tool exists
/// to report, and had no way to tell the two apart. 45 sits inside the
/// measured working range rather than at its edge, and the tool description
/// says outright that a wait returns within this window and should simply be
/// called again: a conductor that treats one call as the whole wait was the
/// failure mode a longer default invited.
const WAIT_DEFAULT_SECS: u64 = 45;

/// The longest any single wait may last, whatever the caller asks for.
///
/// A wait that could be unbounded is a wait that can hang a conductor forever
/// on a pane that will never answer. Dead panes are settled by
/// `reconcile_abandoned`, which ends a wait properly, but a live pane that has
/// simply stopped is not detectable, and this is the backstop for that case.
/// Capped at 55, not 1800: the same transport measurement that set
/// `WAIT_DEFAULT_SECS` puts failure somewhere between 45 and 110 seconds, so a
/// cap anywhere near the old 30 minutes was never reachable from a Claude Code
/// pane: the call would die en route and look like a hang rather than the
/// timeout report this tool is supposed to hand back.
const WAIT_MAX_SECS: u64 = 55;

/// How often a wait re-reads task state.
///
/// Polling rather than a condvar because the wait has to re-run liveness
/// reconciliation on each pass, not merely observe a status write: a pane can
/// die without anything writing a task record, and that death is exactly what
/// has to end the wait. Two seconds is far below any realistic task duration
/// and costs one non-blocking probe per pane per pass.
const WAIT_POLL_MS: u64 = 2000;

/// A task record was created, and either typed in or queued. `delivered` is
/// false both when the target was occupied (`queued` is `true`) and when the
/// prompt could not be written to a free target's terminal (`queued` is
/// `false` and the task exists in "error" status), so check `queued` to tell
/// the two apart.
#[derive(Clone, Debug, Serialize)]
pub struct DispatchOutcome {
    pub task_id: String,
    pub delivered: bool,
    /// Who will review it, empty when nobody will. Reported back because the
    /// conductor usually did not choose this: omitting a reviewer picks one,
    /// and a conductor that is not told which cannot follow up.
    pub reviewer: String,
    /// The id of the task this one is queued behind, set exactly when
    /// `queued` is `true`. Before the per-pane queue existed, a dispatch to
    /// an occupied target still typed the new brief in on top of the old
    /// one; this field named the older task so the conductor could act on
    /// it. Queueing closed that gap, and this now names what the new task
    /// is actually waiting on.
    pub already_busy: Option<String>,
    /// True when this dispatch was held rather than typed in immediately,
    /// because the target pane was occupied.
    pub queued: bool,
    /// 1-based position in the target's queue, set exactly when `queued` is
    /// `true`.
    pub queue_position: Option<usize>,
    pub quiet_age_secs: Option<u64>,
}

/// The checks a dispatch must pass before any task record is created, in the
/// order they're applied: that order is what decides which message wins when
/// more than one would refuse. Kept pure (no lock, no I/O) so it's testable
/// without a live `Shared`, which needs a real `AppHandle` to construct.
///
/// The in-flight cap is deliberately NOT one of these checks: counting open
/// tasks has to be atomic with adding one (or two concurrent dispatches could
/// both pass), so `enqueue_within_cap` checks it itself, under the same
/// `tasks` lock hold that pushes the new task.
///
/// `injection` reaches the flat, non-headless branch of
/// `dispatch_mode_precheck` (`oversize_refusal`, bounded by
/// `MAX_INJECTION_BYTES`), which stayed even after per-target byte limits
/// (`oversize_refusal_at` with `engine.prompt_limit(target)`) were added
/// elsewhere: `dispatch_task_mode`'s only call to this function always
/// passes `""` here, and checks the real, per-target size itself
/// immediately after, so this parameter's own gate never actually fires in
/// production today. It is kept, with `injection` still a real parameter
/// rather than hardcoded, because it is the one pure, lock-free surface this
/// ordering (halted, self-dispatch, liveness, then size) is unit-tested
/// against directly; `the_gate_refuses_an_oversized_brief_but_reports_the_target_first`
/// below exercises that ordering and this gate's own flat bound, not the
/// live per-target limit a real oversized dispatch is refused by.
fn dispatch_precheck(
    halted: bool,
    from: &str,
    target: &str,
    target_is_live: bool,
    injection: &str,
) -> Result<(), String> {
    if halted {
        return Err("dispatch is halted by the user (Stop). Do not retry.".to_string());
    }
    if target == from {
        return Err("cannot dispatch to yourself.".to_string());
    }
    if !target_is_live {
        return Err(format!(
            "no live session '{target}'. Call list_sessions for valid targets."
        ));
    }
    dispatch_mode_precheck(target, injection, None)
}

fn dispatch_mode_precheck(
    target: &str,
    injection: &str,
    launch: Option<&crate::headless::LaunchSpec>,
) -> Result<(), String> {
    if let Some(launch) = launch {
        let normalized = launch
            .program
            .to_ascii_lowercase()
            .trim_end_matches(".exe")
            .trim_end_matches(".cmd")
            .to_string();
        if normalized != "claude" && normalized != "opencode" {
            return Err(format!(
                "headless dispatch does not support {} yet",
                launch.program
            ));
        }
        if matches!(launch.endpoint, crate::headless::LaunchEndpoint::Shared) {
            return Err(format!("refused: {target} has no per-session endpoint; restart the pane or send a pane brief"));
        }
        return Ok(());
    }
    // Last, so a conductor that got the target wrong hears about the target.
    // Both errors are actionable, but only one of them is about the thing the
    // conductor just typed.
    if let Some(refusal) = oversize_refusal(injection) {
        return Err(refusal);
    }
    Ok(())
}

/// How `Shared` tells the UI something changed.
///
/// A seam, for one reason: `Shared` used to hold an `AppHandle` directly, and
/// an `AppHandle` cannot be built outside a running app. That made every policy
/// living on a `Shared` method unreachable from a test, so it could only be
/// verified by reading the code, which is exactly how the dispatch gate's
/// ordering went untested until a reviewer asked.
///
/// `tauri::test::mock_app()` is the other way to solve this, but its handle is
/// `AppHandle<MockRuntime>`, so taking it means making `Shared` generic over the
/// runtime and threading that parameter through every caller. This is smaller
/// and the emissions are fire-and-forget anyway.
/// A closure rather than an `AppHandle` variant, and that detail is the whole
/// point. Holding an `AppHandle` anywhere in `Shared`'s type graph makes the
/// compiler instantiate `AppHandle<Wry>`'s drop glue for any test that builds a
/// `Shared`, which drags Wry's runtime into the test binary and fails it at
/// *load* time with `STATUS_ENTRYPOINT_NOT_FOUND`: before a single test runs,
/// with no hint as to the cause. Erasing the handle behind `dyn Fn` keeps it
/// out of `Shared` entirely.
/// Named so the `Notifier` field stays readable; clippy flags the raw form as
/// a very complex type.
#[cfg(test)]
type TestSeam = Arc<dyn Fn(&str) + Send + Sync>;

type EmitFn = Box<dyn Fn(&str) + Send + Sync>;

pub struct Notifier(Option<EmitFn>);

impl Notifier {
    pub fn to_app(app: AppHandle) -> Self {
        Notifier(Some(Box::new(move |event| {
            let _ = app.emit(event, ());
        })))
    }

    /// Drops events. Tests assert on state, not on notifications.
    #[cfg(test)]
    pub fn silent() -> Self {
        Notifier(None)
    }

    fn emit(&self, event: &str) {
        if let Some(send) = &self.0 {
            send(event);
        }
    }
}

// ---------------------------------------------------------------------------
// Conductor-requested sessions (task jz8nsh)
//
// A conductor can ask for a session; only the human starts one. The request is
// admitted, bounded and held here, and the launch happens later, from the UI,
// through one backend command that owns validation, ID reservation and spawning.
//
// The whole design problem is the gap between admitting a request and launching
// it. The human takes seconds or minutes to decide, and in that window the
// project can change, Stop can land, the conductor can move to another pane,
// and the requesting pane can die or be respawned. Anything captured at request
// time can therefore be stale at approval time, so every request carries the
// identity of the world it was made in and that identity is rechecked at the
// moment of commitment. A request whose world moved is `Stale`, never launched
// against the new one.
//
// Lock discipline, because this has to interleave with the delivery machinery
// above. The two epochs are atomics and the generation map is a leaf mutex, so
// the commitment path never needs a second lock while holding `requests`, and
// there is no order to get wrong. `requests` and `allocator` are held only
// across short state changes and never across a spawn, a catalogue probe or an
// event emission.

/// Concurrent `Pending` plus `Launching` requests. Small on purpose: this is a
/// queue of things a human has to read and decide on, not a work buffer.
pub const MAX_OUTSTANDING_REQUESTS: usize = 3;

/// Total requests admitted per app run, until a human reset. Bounds the whole
/// feature for the lifetime of the process.
pub const MAX_ADMITTED_REQUESTS: u32 = 10;

/// Terminal records kept for reading back. Evicting the oldest terminal record
/// loses the ability to say what became of it, which is why
/// `session_request_status` answers `NotFoundOrExpired` rather than claiming an
/// unknown ID was never issued: distinguishing the two would need a tombstone
/// per ID for the life of the process.
pub const MAX_TERMINAL_REQUESTS: usize = 64;

const MAX_REASON_BYTES: usize = 512;
const MAX_MODEL_BYTES: usize = 256;

/// The hosts a request may name. Deliberately literal rather than derived from
/// a catalogue: these are the three agent CLIs the app already knows how to
/// wire, and a request cannot introduce a fourth.
pub const REQUESTABLE_KINDS: [&str; 3] = ["claude", "codex", "opencode"];

/// Where a request is in its life.
///
/// `Pending -> Launching -> Started | Failed`, or `Pending -> Denied | Stale`.
/// `Launching` already carries the reserved session id, so a crash between
/// reservation and spawn cannot hand that id to anything else.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestState {
    Pending,
    Launching,
    Started,
    Failed,
    Denied,
    Stale,
}

impl RequestState {
    /// Whether this state can still change. Only non-terminal records count
    /// against the outstanding cap, and only terminal records may be evicted.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Launching)
    }
}

/// One admitted request, with the identity of the world it was made in.
#[derive(Clone, Debug, Serialize)]
pub struct SessionRequest {
    pub request_id: String,
    pub kind: String,
    pub model: String,
    /// False when the model could not be checked against a catalogue and is
    /// going through on the human's judgement instead. The UI must show it as
    /// unverified; nothing here claims it exists.
    pub model_verified: bool,
    pub reason: String,
    pub isolate: bool,
    /// The canonical project directory captured at request time, not whatever
    /// is selected when the human clicks Approve.
    pub project: Option<String>,
    pub brain: String,
    pub requester: String,
    pub state: RequestState,
    pub session_id: Option<String>,
    pub detail: Option<String>,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// Captured identity, rechecked at commitment. Not shown to the UI: it
    /// answers "is this still the same world", which is a backend question.
    #[serde(skip)]
    pub project_epoch: u64,
    #[serde(skip)]
    pub conductor_epoch: u64,
    #[serde(skip)]
    pub requester_generation: u64,
    /// How many times the requester's brain had been assigned when the request
    /// was made. Compared at commitment so a conductor that moves out of
    /// `main` cannot still have its request launched, including the
    /// away-and-back case that leaves `brain` reading `main` again.
    #[serde(skip)]
    pub requester_room_generation: u64,
}

/// The outcome of trying to claim a request, and whether this caller may act.
///
/// Two callers can reach a claim for the same request: a second Approve, or an
/// Approve racing a Deny. Both are answered with the authoritative record, and
/// exactly one is given `launch_authorized`.
#[derive(Clone, Debug)]
pub struct RequestClaim {
    pub request: SessionRequest,
    /// True only for the caller whose call moved the record from `Pending` to
    /// `Launching`. Only that caller may invoke the spawn helper, and only that
    /// caller may settle the result. Every other caller has started nothing, so
    /// it has nothing to report and must not overwrite what the winner records.
    pub launch_authorized: bool,
}

/// Everything the human UI needs to render the queue and its bounds.
#[derive(Clone, Debug, Serialize)]
pub struct SessionRequestList {
    pub requests: Vec<SessionRequest>,
    /// Startup state for panes these requests created, so the UI can show
    /// `Starting`, `Connected` or `ready_timeout` without a second round trip.
    pub startups: Vec<StartupRecord>,
    pub outstanding: usize,
    pub admitted: u32,
    pub outstanding_limit: usize,
    pub admitted_limit: u32,
    /// False until the frontend has completed the restore barrier. No launch,
    /// manual or requested, may proceed before that.
    pub allocator_ready: bool,
}

/// The admitted requests, their opaque ID source, and the run's admission count.
#[derive(Default)]
struct RequestStore {
    requests: Vec<SessionRequest>,
    /// Monotonic for the life of the process, and deliberately not reset by a
    /// human allowance reset: a request ID must never name two different
    /// requests, or a status poll answers about the wrong one.
    next_id: u64,
    admitted: u32,
}

/// Session id reservation, shared by manual and requested launches.
///
/// Starts uninitialized. The frontend restores its panes first and registers
/// every id it put on screen, including ones whose spawn failed, and only then
/// may anything launch. Without that barrier a restored pane and a new launch
/// can be handed the same `sess-N`, which the engine refuses, and the new pane
/// never starts.
struct Allocator {
    ready: bool,
    /// The next number to issue. Only ever raised.
    next: u64,
}

impl Default for Allocator {
    /// Closed, and pointing at `sess-1`. Zero is not a session id, so the
    /// derived default would hand out `sess-0` on a first run with nothing to
    /// restore.
    fn default() -> Self {
        Self {
            ready: false,
            next: 1,
        }
    }
}

impl Allocator {
    /// Raise the floor past every id already on screen and open the gate.
    ///
    /// Idempotent and never lowering: a second call with a shorter list cannot
    /// walk the floor back down onto ids already issued.
    fn initialize(&mut self, ids: &[String]) {
        let highest = ids.iter().filter_map(|id| parse_session_number(id)).max();
        if let Some(highest) = highest {
            self.next = self.next.max(highest.saturating_add(1));
        }
        self.ready = true;
    }

    /// Reserve the next id, or say why not.
    ///
    /// A reserved id is never handed out again, whatever becomes of the launch
    /// that took it: a failed spawn does not return its number to the pool,
    /// because a later pane wearing a dead pane's id is exactly the confusion
    /// the reservation exists to prevent.
    fn reserve(&mut self) -> Result<String, String> {
        if !self.ready {
            return Err(
                "sessions are still being restored; try again once restore finishes".to_string(),
            );
        }
        // `next` is the id to hand out, not the last one handed out. Reading it
        // before incrementing is what makes the first id after restoring
        // sess-1 and sess-2 be sess-3 rather than skipping to sess-4.
        let n = self.next;
        // Checked before handing `n` out, so `u64::MAX` itself is never
        // issued. That loses exactly one number out of 2^64, and the
        // alternative is a second piece of state tracking exhaustion for a
        // case no run can reach. Refusing early is the safer half of the
        // trade: it cannot hand the same number out twice.
        self.next = n
            .checked_add(1)
            .ok_or_else(|| "session id space is exhausted for this app run".to_string())?;
        Ok(format!("sess-{n}"))
    }
}

/// Whether a requested model can be shown to the human as catalogue-proven.
///
/// Returns `Ok(true)` when the host's own catalogue lists it, `Ok(false)` when
/// there is no catalogue to check it against, and an error when the catalogue
/// was readable and does not contain it. The middle case is the Claude one:
/// there is no model list to query, so a bounded custom string may proceed as
/// a visibly **unverified** selection for the human to judge. It is never
/// reported as verified, because nothing here proved it exists.
fn verify_requested_model(kind: &str, model: &str) -> Result<bool, String> {
    match kind {
        "claude" => Ok(false),
        "codex" | "opencode" => match crate::list_models(kind.to_string()) {
            Ok(models) if models.iter().any(|m| m == model) => Ok(true),
            Ok(models) if models.is_empty() => Err(format!(
                "{kind}'s model catalogue came back empty, so '{model}' cannot be checked; \
                 validation is unavailable rather than negative"
            )),
            Ok(_) => Err(format!("{kind} does not list a model called '{model}'")),
            Err(e) => Err(format!("could not read {kind}'s model catalogue: {e}")),
        },
        _ => Err(format!("unknown host '{kind}'")),
    }
}

/// The number in a `sess-N` id, if it is one.
fn parse_session_number(id: &str) -> Option<u64> {
    id.strip_prefix("sess-")?.parse().ok()
}

/// How long a request-created pane may go without connecting before the app
/// records `ready_timeout`.
///
/// Recording it kills nothing and starts no replacement. A process that has
/// not spoken yet is not a process known to be dead, and the honest thing to
/// report is that it has not connected, not that it failed.
pub const REQUEST_PANE_READY_TIMEOUT_MS: u64 = 120_000;

/// Startup label for a pane a session request created.
///
/// None of these is a claim about model readiness. `Connected` means the pane
/// reached its MCP endpoint, which is the strongest thing the app can actually
/// observe; whether the agent inside is ready to take work is only known from
/// an acknowledged first task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupState {
    Starting,
    Connected,
    ReadyTimeout,
}

/// What the app knows about one request-created pane's startup.
#[derive(Clone, Debug, Serialize)]
pub struct StartupRecord {
    pub pane: String,
    pub state: StartupState,
    /// Whether this pane has already accepted a dispatch. After the first one
    /// the pane behaves like any manual pane, so the extra check stops
    /// applying: it is a startup gate, not a permanent restriction.
    pub admitted: bool,
    pub launched_ms: u64,
    pub connected_ms: Option<u64>,
}

/// The label for a pane, from what has been observed about it.
///
/// Kept pure and derived rather than stored, so a pane that connects late
/// still reads as `Connected` after a `ready_timeout` was reported. The
/// timeout is an observation about a moment, not a verdict the pane is stuck
/// with.
fn startup_label(connected_ms: Option<u64>, launched_ms: u64, now_ms: u64) -> StartupState {
    if connected_ms.is_some() {
        return StartupState::Connected;
    }
    if now_ms.saturating_sub(launched_ms) >= REQUEST_PANE_READY_TIMEOUT_MS {
        StartupState::ReadyTimeout
    } else {
        StartupState::Starting
    }
}

/// Whether a request-created pane may take its first dispatch yet.
///
/// Two separate reasons to refuse, kept distinct because they need different
/// things from the user: an unconnected pane may simply need more time, while
/// a pane still producing output would lose the bytes typed into it. Reusing
/// `HEADLESS_QUIET_MS` here is deliberate, and it is a heuristic: a quiet
/// terminal is evidence the CLI finished booting, not proof the model will
/// answer.
fn startup_admission(
    pane: &str,
    state: StartupState,
    already_admitted: bool,
    output_age_ms: Option<u64>,
) -> Result<(), String> {
    if already_admitted {
        return Ok(());
    }
    match state {
        StartupState::Starting => Err(format!(
            "pane {pane} was started from a session request and has not connected to its endpoint yet. Wait for it, then dispatch again."
        )),
        StartupState::ReadyTimeout => Err(format!(
            "pane {pane} has not connected within {}s of being started from a session request. Nothing was killed and no replacement was started, so it may still connect; dispatch again if it does.",
            REQUEST_PANE_READY_TIMEOUT_MS / 1000
        )),
        StartupState::Connected => {
            let quiet = crate::headless::HEADLESS_QUIET_MS;
            match output_age_ms {
                Some(age) if age >= quiet => Ok(()),
                _ => Err(format!(
                    "pane {pane} connected but is still producing output. Wait for {}s of quiet before its first dispatch.",
                    quiet / 1000
                )),
            }
        }
    }
}

/// Why a request cannot be committed, or `None` when the world it was made in
/// is still the world it would launch into.
///
/// Pure, so every branch is checkable without a PTY, a spawned process or a
/// running app. That matters more here than anywhere else in this feature:
/// these are exactly the conditions that are awkward to reproduce by hand and
/// easy to get silently wrong, and a launch into the wrong project is not
/// something the user can see until after it has happened.
#[allow(clippy::too_many_arguments)]
fn request_staleness(
    request: &SessionRequest,
    halted: bool,
    project_epoch: u64,
    conductor_epoch: u64,
    current_conductor: Option<&str>,
    requester_room: &str,
    requester_room_generation: u64,
    requester_generation: u64,
    requester_live: bool,
) -> Option<String> {
    if halted {
        return Some("Stop was pressed before this request was approved".to_string());
    }
    if request.project_epoch != project_epoch {
        return Some("the project changed after this request was made".to_string());
    }
    if request.conductor_epoch != conductor_epoch {
        return Some("the conductor changed after this request was made".to_string());
    }
    // Epoch equality cannot establish this. The epoch says the role has not
    // moved since capture; it says nothing about whether the pane that
    // captured it held the role at the time. A demotion during the catalogue
    // probe, before admission stamped the epoch, produces a request with a
    // perfectly current epoch and a requester who is not the conductor.
    if current_conductor != Some(request.requester.as_str()) {
        return Some(format!(
            "pane {} is no longer the conductor",
            request.requester
        ));
    }
    if requester_room != request.brain {
        return Some(format!(
            "pane {} was in brain '{}' when this request was made and is now in '{requester_room}'",
            request.requester, request.brain
        ));
    }
    // And the away-and-back case, which the name comparison above reads as
    // unchanged. Status already refuses such a request; without this, approval
    // would still launch one the requester can no longer even read.
    if request.requester_room_generation != requester_room_generation {
        return Some(format!(
            "pane {} was moved between brains after this request was made",
            request.requester
        ));
    }
    if request.requester_generation != requester_generation {
        return Some(format!(
            "pane {} was respawned after this request was made",
            request.requester
        ));
    }
    if !requester_live {
        return Some(requester_gone_detail(&request.requester));
    }
    None
}

/// The one staleness reason above that the lifecycle gate does not hold still.
///
/// Named here because it is decided twice, before and after commitment, and two
/// copies of the sentence would eventually stop being the same sentence.
fn requester_gone_detail(requester: &str) -> String {
    format!("pane {requester} is no longer running")
}

/// Reject a field that is empty, oversized, or carries control characters.
///
/// Never truncates. A silently shortened model name would launch a different
/// agent than the one the human read and approved.
fn check_request_field(label: &str, value: &str, max: usize) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{label} is required"));
    }
    if value.len() > max {
        return Err(format!(
            "{label} is {} bytes, over the {max}-byte limit; shorten it rather than relying on truncation",
            value.len()
        ));
    }
    if value.chars().any(|c| c.is_control()) {
        return Err(format!("{label} contains control characters"));
    }
    Ok(())
}

/// The shared store: one instance, cloned by Arc into every agent's handler.
pub struct Shared {
    app: Notifier,
    /// Where entries are mirrored as markdown. Follows the picked project, so it
    /// changes at runtime rather than being fixed at startup.
    dir: Mutex<PathBuf>,
    /// The canonical project directory the human picked, or `None` when no
    /// project has been chosen.
    ///
    /// Distinct from `dir`, and the distinction is load-bearing. `dir` is
    /// where this project's journal is written: for `/repo` that is
    /// `/repo/.pantheon/context`, and with no project at all it is a folder
    /// under the app's own data directory. Capturing `dir` as a session
    /// request's project launched approved agents into the journal folder
    /// instead of the repository, and turned "no project selected" into a
    /// request carrying the app data path as though it were a project.
    ///
    /// Not recoverable from `dir` by stripping segments: legacy `.mosaic` and
    /// default app-data storage have different layouts, so the number of
    /// segments to strip is not knowable from the path. Both are therefore
    /// stored, and `set_selected_project` moves them together under the
    /// lifecycle gate so a request can never capture one without the other.
    project: Mutex<Option<PathBuf>>,
    /// Distinguish a brain first loaded after restart from an in-app round trip.
    loaded_dirs: Mutex<HashSet<PathBuf>>,
    /// A worker's registration and source journal must not move mid-write.
    store_gate: RwLock<()>,
    entries: Mutex<Vec<Entry>>,
    sessions: Mutex<Vec<AgentSession>>,
    /// agent name -> brain (room). The app owns this; drag reassigns it live.
    name_to_room: Mutex<HashMap<String, String>>,
    /// The live session engine, which lets dispatch type into a target's
    /// terminal.
    engine: Arc<crate::SessionManager>,
    /// Which agent (if any) is the conductor. Set by the app, never self-claimed.
    conductor: Mutex<Option<String>>,
    /// Panes whose MCP endpoint has actually received a request since their
    /// most recent spawn: the CLI is up, reading its terminal, and this is
    /// not merely a live PTY that could still be mid-boot. `note_session`
    /// runs before the PTY and its engine handle even exist, and a live
    /// process still starting up cannot receive typed input either, so
    /// neither is proof a pane can be delivered to; a connection is.
    /// `drain_pane` refuses to attempt anything against a pane not in this
    /// set. Cleared on respawn (`note_session`) so a stale connection from a
    /// prior incarnation of the same pane id cannot mark the new one ready.
    connected: Mutex<HashSet<String>>,
    pane_contact: Mutex<HashMap<String, Instant>>,
    /// Global kill-switch for all dispatch.
    halted: Mutex<bool>,
    tasks: Mutex<Vec<Task>>,
    /// Gates every terminal write, separately from `tasks`. `set_halted`
    /// takes this exclusively while it flips the flag and cancels, so a
    /// delivery path holding it as a reader cannot have Stop land between
    /// its eligibility check and the write; readers hold it only across
    /// that check and the write itself, never across the task mutex, so a
    /// blocked PTY write stalls other deliveries but never a completion,
    /// review, or cancellation.
    delivery: RwLock<()>,
    /// One mutex per pane, handed out by `pane_delivery_lock`. `delivery`
    /// above is a single `RwLock` shared by every delivery path, and
    /// `RwLock::read` lets any number of readers run at once by design, so
    /// it only ever excludes Stop and cancel (the writers) from a delivery
    /// path, never one delivery path from another: two concurrent drains of
    /// the same pane could both select the same candidate before either
    /// promoted it, and a fresh dispatch could see a pane as free in the
    /// same window, landing concurrently with, and out of order with, a
    /// drain that had already picked its queue head but not yet delivered
    /// it. `drain_pane`, `dispatch_task`, and `reassign_task`'s own delivery
    /// all hold the lock for their pane across the whole "decide what this
    /// pane gets next, then send it" section, so only one of them can ever
    /// be inside that section for a given pane at a time. Entries are never
    /// removed: a project has few, long-lived pane names, so the map does
    /// not grow without bound.
    pane_delivery: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    headless_running: Mutex<HashMap<String, String>>,
    headless_reported: Mutex<HashSet<String>>,
    /// Conductor-requested sessions awaiting or past a human decision.
    /// Held only across short state changes, never across a spawn.
    requests: Mutex<RequestStore>,
    /// Startup state for panes a session request created, keyed by pane id. A
    /// leaf: nothing is taken while it is held.
    request_panes: Mutex<HashMap<String, StartupRecord>>,
    /// Session id reservation for every launch path, manual or requested.
    allocator: Mutex<Allocator>,
    /// pane -> how many times its brain assignment has been set.
    ///
    /// Per-pane rather than one global epoch on purpose: `set_room` runs on
    /// every spawn, so a global counter would stale every pending request
    /// whenever any unrelated pane started. Comparing the brain *name* at
    /// commitment is not enough on its own either, because a conductor that
    /// moves out of `main` and back arrives at the same string through two
    /// context changes.
    pane_room_generation: Mutex<HashMap<String, u64>>,
    /// Bumped by `set_dir` on every change, including an A-to-B-to-A return,
    /// so "the project is the same string again" is not mistaken for "the
    /// project never moved". An atomic rather than a mutex so the commitment
    /// path can recheck it while holding `requests` with no lock order to get
    /// wrong.
    project_epoch: std::sync::atomic::AtomicU64,
    /// Bumped by `set_conductor`. A request made by a pane that is no longer
    /// the conductor is stale, whoever holds the role now.
    conductor_epoch: std::sync::atomic::AtomicU64,
    /// pane -> how many times it has connected. `note_session` bumps it, so a
    /// respawned pane wearing the same id is a different generation and cannot
    /// inherit a request the previous incarnation made. Leaf lock: nothing is
    /// acquired while it is held.
    pane_generation: Mutex<HashMap<String, u64>>,
    /// A test-only pause point, absent from every non-test build (the field
    /// does not exist at all outside `#[cfg(test)]`, so this costs nothing
    /// in production). `hit_test_seam` calls the hook, if one is set, at a
    /// handful of internal boundaries a real race would need to land on:
    /// after `drain_pane` selects a candidate, after `enqueue_within_cap`'s
    /// cap check passes, and after `drain_pane` acquires its pane lock. A
    /// test sets a hook with `set_test_seam` that blocks the calling thread
    /// (a channel receive, not a sleep), giving the test explicit control
    /// over when each thread is allowed past that boundary instead of
    /// hoping the scheduler happens to interleave two threads there. See
    /// the sixth-round tests below for why: a barrier at a function's
    /// entrance, or a sleep assumed long enough for another thread to reach
    /// a lock, both let the unfixed code pass by accident when the OS
    /// schedules the two threads sequentially instead of concurrently.
    /// Test-only stand-in for pane liveness, so the commitment path can be
    /// exercised without a real PTY. Absent from non-test builds entirely, the
    /// same way `test_seam` is.
    #[cfg(test)]
    #[cfg(test)]
    test_seam: Mutex<Option<TestSeam>>,
}

impl Shared {
    fn headless_busy(&self, pane: &str) -> bool {
        self.headless_running
            .lock()
            .unwrap()
            .values()
            .any(|p| p == pane)
    }

    fn start_headless_worker(shared: &Arc<Self>) {
        let weak = Arc::downgrade(shared);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            let Some(shared) = weak.upgrade() else {
                break;
            };
            if shared.is_halted() {
                continue;
            }
            let _store = shared.store_gate.read().unwrap();
            let origin = shared.dir.lock().unwrap().clone();
            let tasks = shared.tasks_snapshot();
            for task in tasks
                .iter()
                .filter(|t| t.mode == "headless" && is_open(&t.status))
            {
                shared.drain_pane(&task.target);
                // One worker per task, including the interval before spawn and
                // after complete_task but before wait has reaped the child.
                if task.status != "pending" || !task.cli_session.is_empty() {
                    continue;
                }
                let mut running = shared.headless_running.lock().unwrap();
                if running.contains_key(&task.id) || running.values().any(|p| p == &task.target) {
                    continue;
                }
                running.insert(task.id.clone(), task.target.clone());
                drop(running);
                let worker = shared.clone();
                let task = task.clone();
                let origin = origin.clone();
                std::thread::spawn(move || {
                    worker.run_headless_task(&task, &origin);
                    worker.headless_running.lock().unwrap().remove(&task.id);
                    worker.headless_reported.lock().unwrap().remove(&task.id);
                    worker.drain_pane(&task.target);
                });
            }
        });
    }

    fn run_headless_task(&self, task: &Task, origin: &Path) {
        let store_gate = self.store_gate.read().unwrap();
        if *self.dir.lock().unwrap() != origin {
            return;
        }
        let gate = self.delivery.read().unwrap();
        let pane_lock = self.pane_delivery_lock(&task.target);
        let pane_gate = pane_lock.lock().unwrap();
        if self.is_halted()
            || !self.tasks.lock().unwrap().iter().any(|t| {
                t.id == task.id
                    && t.target == task.target
                    && t.status == "pending"
                    && t.cli_session.is_empty()
            })
        {
            return;
        }
        let Some(age) = self.engine.headless_activity_age_ms(&task.target) else {
            drop(pane_gate);
            drop(gate);
            drop(store_gate);
            self.headless_exited_at(
                origin,
                task,
                Err(crate::headless::HeadlessError::SessionNotFound(
                    task.target.clone(),
                )),
            );
            return;
        };
        if !headless_ready(Some(age), self.is_connected(&task.target)) {
            return;
        }
        let prompt = dispatch_prompt_raw(&task.from, &task.id, &task.task);
        // The callback runs synchronously after registration. Cancel/Stop cannot
        // obtain delivery.write until the new process is visible to their kill.
        //
        // The three guards below (store_gate, gate, pane_gate) are moved into
        // this closure, which is the only place that explicitly drops them.
        // That is still safe on every path out of `run_headless_registered`,
        // including one that never calls this closure at all (the session
        // vanishing between the liveness check above and its own lookup, or
        // the child failing to spawn): a moved-but-never-invoked `FnOnce`
        // still drops its captured environment when the closure itself is
        // dropped, which happens at that function's own early return. There
        // is no window where `headless_exited_at` below runs while any of
        // the three are still held; see
        // `run_headless_registered_drops_an_uninvoked_callbacks_captured_guard_on_session_not_found`
        // in lib.rs for a test pinning that down.
        let outcome = self.engine.run_headless_registered(
            &task.target,
            &prompt,
            task.budget_usd.unwrap_or(HEADLESS_BUDGET_DEFAULT_USD),
            Duration::from_millis(HEADLESS_MAX_MS),
            |session| {
                self.mutate_and_journal(|tasks| {
                    let Some(t) = tasks.iter_mut().find(|t| t.id == task.id) else {
                        return ((), vec![]);
                    };
                    t.cli_session = session.into();
                    t.ts_ms = Self::now_ms();
                    ((), vec![t.clone()])
                });
                drop(pane_gate);
                drop(gate);
                drop(store_gate);
                self.app.emit("conductor-changed");
            },
        );
        self.headless_exited_at(origin, task, outcome);
    }

    #[cfg(test)]
    fn headless_exited(
        &self,
        original: &Task,
        outcome: Result<crate::headless::HeadlessOutcome, crate::headless::HeadlessError>,
    ) {
        let origin = self.dir.lock().unwrap().clone();
        self.headless_exited_at(&origin, original, outcome);
    }

    fn headless_exited_at(
        &self,
        origin: &Path,
        original: &Task,
        outcome: Result<crate::headless::HeadlessOutcome, crate::headless::HeadlessError>,
    ) {
        let _store = self.store_gate.read().unwrap();
        if *self.dir.lock().unwrap() != origin {
            // The process exit is a one-shot event. Persist it to the original
            // brain even when another project is on screen. On return, set_dir
            // loads the result and drains its normal review/rework notices.
            let mut brain = load_brain(origin);
            let reported = self
                .headless_reported
                .lock()
                .unwrap()
                .contains(&original.id);
            let Some(t) = brain
                .tasks
                .iter_mut()
                .find(|t| t.id == original.id && t.target == original.target)
            else {
                return;
            };
            let status = t.status.clone();
            let result = t.result.clone();
            let done_ms = t.done_ms;
            apply_headless_exit(t, &outcome, Self::now_ms());
            if reported {
                t.status = status;
                t.result = result;
                t.done_ms = done_ms;
            }
            if !reported {
                if let Ok(o) = &outcome {
                    if o.exit_code == Some(0) {
                        let result = append_denial_note(o.result.clone(), o.usage.as_ref());
                        let _ = finish_pending(
                            &mut brain.tasks,
                            &original.target,
                            &original.id,
                            &result,
                            Self::now_ms(),
                        );
                    }
                }
            }
            if let Some(t) = brain.tasks.into_iter().find(|t| t.id == original.id) {
                let _ = append_record(origin, &StoreRecord::Task(Box::new(t)));
            }
            return;
        }
        let success = match &outcome {
            Ok(o) if o.exit_code == Some(0) => {
                Some(append_denial_note(o.result.clone(), o.usage.as_ref()))
            }
            _ => None,
        };
        self.mutate_and_journal(|tasks| {
            let Some(t) = tasks
                .iter_mut()
                .find(|t| t.id == original.id && t.target == original.target)
            else {
                return ((), vec![]);
            };
            let reported = self.headless_reported.lock().unwrap().contains(&t.id);
            if reported {
                let status = t.status.clone();
                let result = t.result.clone();
                let done_ms = t.done_ms;
                apply_headless_exit(t, &outcome, Self::now_ms());
                t.status = status;
                t.result = result;
                t.done_ms = done_ms;
            } else {
                apply_headless_exit(t, &outcome, Self::now_ms());
            }
            ((), vec![t.clone()])
        });
        if let Some(result) = success {
            // finish_task owns the review contract and rejects an already
            // completed or cancelled task. Never overwrite a child tool result.
            let _ = self.finish_task_inner(&original.target, &original.id, &result, true);
        }
        self.app.emit("conductor-changed");
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// Re-point storage (the user picked a different project) and rehydrate it.
    ///
    /// A live pane's identity must survive the switch. `set_project` restores
    /// panes and records their real kind (`note_session`) before the frontend
    /// calls this, so the sessions held in memory at this instant are correct
    /// for whichever panes are actually running; the new dir's own journal may
    /// still say whatever it last recorded for those names. `merge_live_identity`
    /// keeps this call's in-memory truth for every name that is live and lets
    /// the journal stand for everything else, so a pane spawned into the old
    /// dir does not read back the previous project's CLI once the new one
    /// loads. See `merge_live_identity` for the rule itself and why it is a
    /// pure helper rather than inline here.
    /// Move storage with no project selected.
    ///
    /// Test-only since `set_project` began passing both values through
    /// `set_selected_project`. Production has no caller that knows a storage
    /// directory without also knowing whether a project was picked, and adding
    /// one back is how the two drifted apart in the first place.
    #[cfg(test)]
    pub fn set_dir(&self, dir: PathBuf) {
        // Storage moved with no project selected. The app's own data directory
        // is where the brain writes before a project is picked; it is not a
        // project and must not be reported as one.
        self.set_selected_project(None, dir);
    }

    /// Move the selected project and its journal storage together.
    ///
    /// The two are separate values and the gate is what makes them one change.
    /// Admission captures the project and the epoch that dates it, so a switch
    /// landing between those two reads is exactly the tear this closes: a
    /// request holding project A with B's epoch passes every later staleness
    /// check and launches an agent into the wrong directory.
    ///
    /// Only the two captured values are under the gate. Loading the new
    /// project's journal, sweeping panes and emitting are all slower and all
    /// stay outside it.
    pub fn set_selected_project(&self, project: Option<PathBuf>, storage: PathBuf) {
        {
            let _gate = self.gate().write().unwrap();
            *self.project.lock().unwrap() = project.map(|p| fs::canonicalize(&p).unwrap_or(p));
            // Unconditional, and deliberately not compared against the current
            // project: a switch away and back leaves the same path but a
            // different world, and anything captured before it is stale.
            self.bump_project_epoch();
        }
        self.load_project_storage(storage);
    }

    /// The canonical project directory, or `None` when none is selected.
    pub fn selected_project(&self) -> Option<PathBuf> {
        self.project.lock().unwrap().clone()
    }

    fn load_project_storage(&self, dir: PathBuf) {
        let dir = fs::canonicalize(&dir).unwrap_or(dir);
        let store_gate = self.store_gate.write().unwrap();
        let mut brain = load_brain(&dir);
        let first_load = self.loaded_dirs.lock().unwrap().insert(dir.clone());
        let running = self.headless_running.lock().unwrap();
        let mut abandoned = Vec::new();
        for task in &mut brain.tasks {
            if !running.contains_key(&task.id) && first_load {
                abandoned.extend(abandon_headless_on_load(std::slice::from_mut(task)));
            }
        }
        drop(running);
        if first_load {
            abandoned.extend(recover_pane_tasks_on_load(&mut brain.tasks, Self::now_ms()));
        }
        for task in abandoned {
            let _ = append_record(&dir, &StoreRecord::Task(Box::new(task)));
        }
        let live = self.live_ids();
        let (sessions, changed) =
            merge_live_identity(&self.sessions_snapshot(), &brain.sessions, &live);
        *self.dir.lock().unwrap() = dir.clone();
        *self.entries.lock().unwrap() = brain.entries;
        *self.sessions.lock().unwrap() = sessions;
        *self.tasks.lock().unwrap() = brain.tasks;
        // Same semantics as `note_session`: append one record per session that
        // actually changed, to the dir just loaded, so the correction is not
        // lost the next time this project's journal is read.
        for session in &changed {
            let _ = append_record(&dir, &StoreRecord::Session(session.clone()));
        }
        drop(store_gate);
        self.app.emit("context-changed");
        self.app.emit("conductor-changed");
        // The tasks just loaded may hold a queued brief on a pane that is
        // already connected, or an undelivered review request or rework
        // notice for one, left over from before the project switched.
        // Nothing else sweeps for that, so this is the moment to. Swept by
        // `connected`, not `live`: a live pane can still be mid-boot with no
        // engine handle yet, which `drain_pane` would refuse anyway (see
        // `is_connected`), so sweeping `live` here would mostly cost a
        // lock-and-no-op per pane for no benefit.
        let connected: Vec<String> = self.connected.lock().unwrap().iter().cloned().collect();
        for id in &connected {
            self.drain_pane(id);
        }
    }

    /// The brain a given agent name is currently in. Defaults to "main".
    pub fn room_for(&self, name: &str) -> String {
        self.name_to_room
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .unwrap_or_else(|| "main".to_string())
    }

    /// Assign an agent name to a brain. Called by the app on spawn and on drag,
    /// so re-homing a running agent takes effect on its next tool call.
    fn try_set_room(&self, name: &str, room: &str) -> Result<(), String> {
        validate_path_component("room", room)?;
        {
            // Under the gate, and counted per pane. A request captures the
            // requester's brain *and* how many times it had been assigned, so
            // a conductor that leaves `main` cannot have its pending request
            // approved afterwards, including when it comes back and the brain
            // name alone reads unchanged.
            let _gate = self.gate().write().unwrap();
            *self
                .pane_room_generation
                .lock()
                .unwrap()
                .entry(name.to_string())
                .or_insert(0) += 1;
            self.name_to_room
                .lock()
                .unwrap()
                .insert(name.to_string(), room.to_string());
        }
        self.app.emit("context-changed");
        Ok(())
    }

    /// How many times this pane's brain has been assigned.
    fn room_generation_of(&self, pane: &str) -> u64 {
        self.pane_room_generation
            .lock()
            .unwrap()
            .get(pane)
            .copied()
            .unwrap_or(0)
    }

    pub fn set_room(&self, name: &str, room: &str) {
        let _ = self.try_set_room(name, room);
    }

    /// Append an entry (tagged with the author's current brain) to memory + its
    /// human-readable markdown file, then notify the UI.
    fn add(&self, kind: &str, author: &str, topic: &str, body: &str) {
        let room = self.room_for(author);
        let entry = Entry {
            kind: kind.to_string(),
            author: author.to_string(),
            topic: topic.to_string(),
            body: body.to_string(),
            ts_ms: Self::now_ms(),
            room: room.clone(),
        };
        let dir = self.dir.lock().unwrap().clone();
        let _ = fs::create_dir_all(&dir);
        let file = dir.join(format!("{room}-{kind}s.md"));
        let _ = append_line(&file, &format!("- **{topic}** ({author}): {body}\n"));
        let _ = append_record(&dir, &StoreRecord::Entry(entry.clone()));
        self.entries.lock().unwrap().push(entry);
        self.app.emit("context-changed");
    }

    pub fn entries_snapshot(&self) -> Vec<Entry> {
        self.entries.lock().unwrap().clone()
    }

    pub fn sessions_snapshot(&self) -> Vec<AgentSession> {
        self.sessions.lock().unwrap().clone()
    }

    /// Record a session the app already knows about (dedicated endpoint), so it
    /// shows up in list_sessions without the agent announcing itself.
    ///
    /// Refreshes whichever of `kind` or `model` changed when a name
    /// reconnects, rather than recording it once and never looking again. A
    /// pane's id is stable across relaunches but the CLI in it is not, the
    /// same id can be closed as one agent and reopened as another, and its
    /// model can change on a relaunch with a different flag; a roster line
    /// that still named the old CLI or model was actively misleading a
    /// conductor about what it was dispatching to.
    ///
    /// Called at MCP-wiring time in `spawn_session`, before the PTY and its
    /// engine handle exist. An earlier version drained the pane from here;
    /// that meant every restart errored each restored pane's queue at spawn
    /// time, against a handle the engine did not have yet. This clears
    /// `connected` instead: whatever readiness the last incarnation of this
    /// pane earned is stale the moment a fresh one is about to start.
    pub fn note_session(&self, name: &str, kind: &str, model: &str) {
        // A respawn of the same pane id is a new generation, so a request the
        // previous incarnation made cannot be approved into this one. Under the
        // gate with the other world changes, so the whole set is ordered the
        // same way against capture and commitment rather than most of it being.
        // Scoped: everything below is journalling and must not hold the gate.
        {
            let _gate = self.gate().write().unwrap();
            self.bump_pane_generation(name);
        }
        let to_persist = {
            let mut s = self.sessions.lock().unwrap();
            match s.iter_mut().find(|a| a.name == name) {
                Some(existing) => {
                    let mut changed = false;
                    if existing.kind != kind {
                        existing.kind = kind.to_string();
                        changed = true;
                    }
                    if existing.model != model {
                        existing.model = model.to_string();
                        changed = true;
                    }
                    changed.then(|| existing.clone())
                }
                None => {
                    let session = AgentSession {
                        name: name.to_string(),
                        kind: kind.to_string(),
                        model: model.to_string(),
                    };
                    s.push(session.clone());
                    Some(session)
                }
            }
        };
        if let Some(session) = to_persist {
            let dir = self.dir.lock().unwrap().clone();
            let _ = append_record(&dir, &StoreRecord::Session(session));
            self.app.emit("context-changed");
        }
        // This runs before the PTY and its engine handle exist (see
        // spawn_session), so it is not proof the pane can be delivered to:
        // it is the opposite, a fresh incarnation about to start that must
        // not inherit whatever connected status the last one earned.
        // `mark_connected` is what actually notices the pane is back and
        // drains it, once its MCP endpoint hears from it again.
        self.connected.lock().unwrap().remove(name);
        self.pane_contact.lock().unwrap().remove(name);
        // Restart, not forget. `spawn_session_inner` calls this on the way to
        // creating the PTY, so it runs for the first spawn of a pane the claim
        // has just registered, not only for a respawn. Deleting the record
        // there left `admit_request_pane_dispatch` reading a pane a request
        // created as a manual one, which is admitted unchecked: the startup
        // gate was erased between the claim that installed it and the process
        // it was installed for.
        self.restart_request_pane(name);
    }

    // ---- conductor ----

    /// One line per live session: id, kind, brain, and role. Shared by
    /// `list_sessions` and the conductor briefing so an agent sees the same
    /// picture of the workspace however it asks.
    ///
    /// Sorted by (length, text) rather than plain lexical order, which keeps
    /// `sess-9` ahead of `sess-10`. Session ids come out of a HashMap, so
    /// without this the roster reshuffles between calls and an agent reading it
    /// twice cannot tell a reordering from a membership change.
    pub fn roster_lines(&self) -> Vec<String> {
        let identified = self.sessions_snapshot();
        let conductor = self.conductor();
        let now = Self::now_ms();
        // Settle dead panes before reading the task list, not after. A roster
        // that still counted an abandoned task as open would tell the conductor
        // a pane is busy on work nobody is doing, which is the exact wrong
        // answer at the exact moment it is choosing a target.
        let live = self.reconcile_abandoned();
        // Presence is not readiness. A pane that took a task and went quiet is
        // listed exactly like an idle one, so a conductor picks it again and
        // waits on a result that is not coming. The open task and its age are
        // the cheapest honest signal available here.
        let tasks = self.tasks_snapshot();
        let (open_for, in_review_for) = attribute_open_tasks(&tasks, now);
        let mut observations_by_actor: HashMap<String, Vec<String>> = HashMap::new();
        for activity in self.task_activity_snapshot(&tasks) {
            observations_by_actor
                .entry(activity.actor.clone())
                .or_default()
                .push(crate::fleet::describe(&activity));
        }
        // Held sessions, not live ones: a pane whose process has died is still
        // worth a line, marked dead, because a conductor that simply stops
        // seeing it cannot tell a pane that died from one that was never there,
        // and will not understand why its task was abandoned.
        let mut ids = self.engine.ids();
        ids.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        ids.iter()
            .map(|id| {
                let kind = identified
                    .iter()
                    .find(|a| &a.name == id)
                    .map(|a| a.kind.clone())
                    .unwrap_or_else(|| "unidentified".to_string());
                let room = self.room_for(id);
                let role = if conductor.as_deref() == Some(id.as_str()) {
                    " [conductor]"
                } else {
                    ""
                };
                // The oldest open task, because that is the one most likely to
                // be stuck and the one worth warning about.
                let busy = open_for
                    .iter()
                    .filter(|(target, _)| target == id)
                    .map(|(_, age_ms)| *age_ms)
                    .max();
                let reviewing = in_review_for
                    .iter()
                    .filter(|(reviewer, _)| reviewer == id)
                    .map(|(_, age_ms)| *age_ms)
                    .max();
                // A dead pane says so instead of reporting how busy it is. Its
                // tasks have just been abandoned, so any busy label would be
                // describing work that no longer exists.
                if !live.iter().any(|l| l == id) {
                    return format!(
                        "- {id} ({kind}) brain={room}{role} [DEAD, process exited, \
                         do not dispatch]"
                    );
                }
                let model_display = identified
                    .iter()
                    .find(|a| &a.name == id)
                    .map(|a| a.model.as_str())
                    .unwrap_or("model unknown");
                let depth = queued_ids_for(&tasks, id).len();
                // Folded into whichever label already exists (busy, since a
                // queue only ever holds tasks queued behind the pane's own
                // work, never behind a review it is doing); a standalone
                // bracket only when the pane has neither.
                let (busy_str, reviewing_str) = if busy.is_some() {
                    (
                        append_queued(busy_label(busy), depth),
                        reviewing_label(reviewing),
                    )
                } else {
                    (
                        busy_label(busy),
                        append_queued(reviewing_label(reviewing), depth),
                    )
                };
                let headless = if tasks.iter().any(|t| t.target == *id && t.mode == "headless" && is_open(&t.status)) { " [headless]" } else { "" };
                let observations = observations_by_actor.get(id)
                    .map(|entries| entries.join("; ")).unwrap_or_default();
                let observations = if observations.is_empty() { String::new() }
                    else { format!(" [{observations}]") };
                format!(
                    "- {id} ({kind}, {model_display}) brain={room}{role}{busy_str}{reviewing_str}{headless}{observations}"
                )
            })
            .collect()
    }

    /// Promote (or, with `None`, demote) a pane.
    ///
    /// Promotion also briefs the agent in its own terminal. That injection is
    /// the whole point rather than a nicety: MCP hands a server's instructions
    /// to a client once, at connect time, but which pane is the conductor is
    /// decided by the user long afterwards and can change during a run. An agent
    /// promoted at minute ten has therefore never been told it now commands
    /// every other pane, and the observed result is that it just keeps working
    /// alone. The terminal is the only channel that reaches a *running* agent,
    /// so the role change is delivered the moment it becomes true.
    ///
    /// The briefing is typed into the composer but deliberately NOT submitted.
    /// Auto-sending it made promotion silently spend a turn on a prompt the user
    /// never wrote, and left them no way to say what they actually wanted done.
    /// The pane just started talking. Leaving it unsent turns a hijacked turn
    /// into a prefilled one: the user appends their real first instruction and
    /// sends both together, so the agent learns its role and its task at once.
    /// Dispatch still submits, because there no human is at the keyboard.
    pub fn set_conductor(&self, name: Option<String>) {
        {
            // Identity and epoch move together, so admission cannot read one
            // conductor and stamp the other's epoch. The briefing write below
            // is a PTY write and stays outside the gate.
            let _gate = self.gate().write().unwrap();
            self.bump_conductor_epoch();
            *self.conductor.lock().unwrap() = name.clone();
        }
        self.app.emit("conductor-changed");

        let Some(target) = name else { return };
        // A Shell pane has no MCP connection, so it cannot dispatch and the
        // briefing would land in PowerShell as a command.
        let is_agent = self
            .sessions_snapshot()
            .iter()
            .any(|s| s.name == target && crate::is_agent_cli(&s.kind));
        if !is_agent {
            return;
        }
        let peers: Vec<String> = self
            .roster_lines()
            .into_iter()
            .filter(|l| !l.starts_with(&format!("- {target} ")))
            .collect();
        // write_to rather than submit_to: no Enter is sent, which also means no
        // sleep, so this no longer needs a thread of its own.
        let _ = self.engine.write_to(&target, &conductor_briefing(&peers));
    }

    pub fn conductor(&self) -> Option<String> {
        self.conductor.lock().unwrap().clone()
    }

    /// Every write to a task's persisted state goes through here: `f` gets
    /// the locked task list to mutate in place, and the `tasks` lock stays
    /// held until every record `f` hands back has been journaled. Nothing
    /// else can observe this batch of tasks as mid-flight between the
    /// mutation and the append, because nothing else can even see the
    /// mutation until this whole call releases the lock. This is the only
    /// place in the file that constructs `StoreRecord::Task` for a write;
    /// every task mutator below routes through it (directly, or through
    /// `mutate_task_and_journal`) rather than locking `tasks` itself, so a
    /// future mutator that skips it is a review question, not a silent gap.
    fn mutate_and_journal<R>(&self, f: impl FnOnce(&mut Vec<Task>) -> (R, Vec<Task>)) -> R {
        let mut tasks = self.tasks.lock().unwrap();
        let (result, changed) = f(&mut tasks);
        if !changed.is_empty() {
            let dir = self.dir.lock().unwrap().clone();
            for task in &changed {
                let _ = append_record(&dir, &StoreRecord::Task(Box::new(task.clone())));
            }
        }
        result
    }

    /// The shape `review_task`, `finish_task`, and `ask_task_question` all
    /// share: run a `..._pending`-style mutator, then journal the one task
    /// it touched. Written once here instead of three times with the same
    /// lock-mutate-refetch dance, which is exactly the shape that left the
    /// refetch reading through a second, separate lock acquisition in the
    /// finding this round.
    fn mutate_task_and_journal<E: From<TaskAccessError>>(
        &self,
        id: &str,
        f: impl FnOnce(&mut Vec<Task>) -> Result<(), E>,
    ) -> Result<Task, E> {
        self.mutate_and_journal(|tasks| match f(tasks) {
            Ok(()) => match tasks.iter().find(|t| t.id == id).cloned() {
                Some(t) => (Ok(t.clone()), vec![t]),
                None => (Err(TaskAccessError::NotFound.into()), Vec::new()),
            },
            Err(e) => (Err(e), Vec::new()),
        })
    }

    /// The mutex that serializes "decide what `pane` gets next, then send
    /// it" against every other delivery path for that same pane. See
    /// `pane_delivery` for why this exists alongside `delivery`. Entries
    /// are created on first use and never removed.
    fn pane_delivery_lock(&self, pane: &str) -> Arc<Mutex<()>> {
        self.pane_delivery
            .lock()
            .unwrap()
            .entry(pane.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Install a test-only pause hook; see `test_seam`. `hook` runs on
    /// whichever thread reaches the boundary, synchronously, so a hook that
    /// blocks (a channel receive) pauses that thread there until the test
    /// releases it.
    #[cfg(test)]
    fn set_test_seam(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
        *self.test_seam.lock().unwrap() = Some(Arc::new(hook));
    }

    /// Call the test hook, if one is set, with `label` naming which
    /// boundary this is. A no-op with nothing installed, which is every
    /// call outside a test that opts in with `set_test_seam`.
    #[cfg(test)]
    fn hit_test_seam(&self, label: &str) {
        let hook = self.test_seam.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(label);
        }
    }

    /// The production twin of the `#[cfg(test)]` version above: the field
    /// it would read does not exist in this build, so this inlines to
    /// nothing.
    #[cfg(not(test))]
    #[inline(always)]
    fn hit_test_seam(&self, _label: &str) {}

    /// Check `target`'s queued depth against `QUEUE_CAP` and the project's
    /// open count against `MAX_IN_FLIGHT`, then push the new task, all in
    /// the same `tasks`-lock hold: a separate check-then-act let two
    /// concurrent dispatches each observe the same depth one below a cap,
    /// each pass, and together push it two over. A refusal from either
    /// check costs nothing and journals nothing, matching every other
    /// dispatch precheck; the per-target check comes first because it names
    /// the more specific move (pick another pane). `build`
    /// gets whether `target` is occupied, since that decides the new
    /// task's status (`pending` vs queued) and can only be answered
    /// honestly from inside this same lock hold too, for the same reason.
    /// Returns the task as created, whether it landed occupied, and its
    /// target's queued depth afterward (position in line, when occupied).
    ///
    /// Called directly by tests as well as by `dispatch_task`: the method
    /// itself needs a live target, which `shared_for_test`'s engine can
    /// never report (see `a_refused_dispatch_charges_nothing_and_records_nothing`),
    /// so this is the only way the cap's atomicity is exercised here.
    fn enqueue_within_cap(
        &self,
        target: &str,
        build: impl FnOnce(bool) -> Task,
    ) -> Result<(Task, bool, usize), String> {
        self.mutate_and_journal(|tasks| {
            let queued_ids = queued_ids_for(tasks, target);
            if let Some(refusal) = queue_cap_refusal(&queued_ids) {
                return (Err(refusal), Vec::new());
            }
            // Test-only pause point, between the cap check just passed and
            // the push below, both still under this same `tasks` lock hold;
            // see `test_seam`.
            self.hit_test_seam("enqueue_within_cap");
            let in_flight = in_flight_count(tasks);
            if in_flight >= MAX_IN_FLIGHT {
                return (Err(in_flight_refusal(in_flight)), Vec::new());
            }
            let occupied = is_occupied(tasks, target) || self.headless_busy(target);
            let t = build(occupied);
            tasks.push(t.clone());
            let queue_len = queued_ids_for(tasks, target).len();
            (Ok((t.clone(), occupied, queue_len)), vec![t])
        })
    }

    /// Stop halts all dispatch immediately; clearing it resumes delivery,
    /// since a pane could have been freed while halted with nothing able to
    /// act on it (`drain_pane` refuses to type while halted). Stop needs no
    /// separate step to give capacity back: cancelling pending and queued
    /// work is what frees `MAX_IN_FLIGHT` slots.
    pub fn set_halted(&self, v: bool) {
        {
            // Outside `delivery`, so there is one global order: lifecycle
            // first, then the state locks. Stop is not a hot path, and holding
            // the gate across it is the point: nothing may reach commitment
            // while Stop is landing.
            let _gate = self.gate().write().unwrap();
            {
                // Exclusive: a delivery path holding `delivery` as a reader is
                // between its own eligibility check and its `submit_to` call, and
                // must not have this land in between. Taking this here, not
                // `tasks`, is what keeps that guarantee without ever holding
                // `tasks` across a PTY write. Scoped so the guard is dropped
                // before the resume sweep below, which takes its own read lock.
                let _delivery = self.delivery.write().unwrap();
                *self.halted.lock().unwrap() = v;
                if v {
                    let now = Self::now_ms();
                    self.mutate_and_journal(|tasks| {
                        let mut changed = Vec::new();
                        for t in tasks.iter_mut() {
                            // A queued task is exactly as stopped by Stop as a
                            // pending one: neither has been typed anywhere yet.
                            if t.status == "pending"
                                || t.status == STATUS_QUEUED
                                || (t.mode == "headless"
                                    && matches!(t.status.as_str(), "overdue" | "blocked"))
                            {
                                t.status = "cancelled".to_string();
                                t.done_ms = Some(now);
                                changed.push(t.clone());
                            }
                        }
                        ((), changed)
                    });
                    let panes: HashSet<String> = self
                        .headless_running
                        .lock()
                        .unwrap()
                        .values()
                        .cloned()
                        .collect();
                    for pane in panes {
                        let _ = self.engine.kill_headless_for_pane(&pane);
                    }
                }
            }
            if v {
                // Stop has to be *recorded* on the queue, not merely consulted
                // by it. Refusing a claim while `halted` is true left every
                // pending request launchable again the moment Resume flipped
                // the flag back, so a Stop the human pressed specifically to
                // prevent a session could be undone by resuming for an
                // unrelated reason. A request that was pending when Stop
                // landed was made in a world that no longer exists.
                self.invalidate_pending_requests_for_stop();
            }
        }
        self.app.emit("conductor-changed");
        if !v {
            for id in self.live_ids() {
                self.drain_pane(&id);
            }
        }
    }

    /// Settle every still-pending request as stale, because Stop was pressed.
    ///
    /// Launching records are left alone: a process for one has already been
    /// authorized and may already exist, and rewriting that to `Stale` would
    /// claim nothing was started when something was. Stop kills running work
    /// through its own path.
    fn invalidate_pending_requests_for_stop(&self) {
        let mut changed = false;
        {
            let mut store = self.requests.lock().unwrap();
            let now = Self::now_ms();
            for request in store.requests.iter_mut() {
                if request.state == RequestState::Pending {
                    request.state = RequestState::Stale;
                    request.detail = Some(
                        "Stop was pressed while this request was awaiting a decision".to_string(),
                    );
                    request.updated_ms = now;
                    changed = true;
                }
            }
            Self::evict_terminal_requests(&mut store);
        }
        if changed {
            self.app.emit("session-requests-changed");
        }
    }

    pub fn is_halted(&self) -> bool {
        *self.halted.lock().unwrap()
    }

    pub fn tasks_snapshot(&self) -> Vec<Task> {
        self.tasks.lock().unwrap().clone()
    }

    /// UI reads use the same liveness and age reconciliation as agent reads.
    pub fn observed_tasks_snapshot(&self) -> Vec<Task> {
        self.reconcile_abandoned();
        self.mutate_and_journal(|tasks| {
            let mut changed = Vec::new();
            for task in tasks.iter_mut() {
                let previous = task.status.clone();
                age(task, Self::now_ms());
                if task.status != previous {
                    changed.push(task.clone());
                }
            }
            (tasks.to_vec(), changed)
        })
    }

    fn note_pane_contact(&self, pane: &str) {
        if pane != "unknown" {
            self.pane_contact
                .lock()
                .unwrap()
                .insert(pane.into(), Instant::now());
        }
    }

    pub fn task_activity_snapshot(&self, tasks: &[Task]) -> Vec<crate::fleet::TaskActivity> {
        let now = Self::now_ms();
        let contacts = self.pane_contact.lock().unwrap().clone();
        tasks
            .iter()
            .filter(|task| is_open(&task.status))
            .map(|task| {
                let actor = crate::fleet::actor(task);
                crate::fleet::observe(
                    task,
                    self.engine.output_age_ms(actor),
                    contacts
                        .get(actor)
                        .map(|last| last.elapsed().as_millis() as u64),
                    now,
                )
            })
            .collect()
    }

    /// The capacity as the task list stands right now. A plain read: it does
    /// not settle tasks on dead panes first, so a caller that wants that
    /// reflected reconciles before calling (the roster and `conductor_state`
    /// both already do).
    pub fn dispatch_capacity(&self) -> DispatchCapacity {
        DispatchCapacity::of(&self.tasks.lock().unwrap())
    }

    // --- conductor-requested sessions (jz8nsh) --------------------------------
    //
    // Lock order, established here and depended on by every method below:
    // `requests` may take `allocator`, `halted` and `pane_generation` while
    // held, because each of those is a leaf that acquires nothing. None of
    // them ever takes `requests`. Neither `requests` nor `allocator` is held
    // across a spawn, a catalogue probe or an event emission.
    //
    // `request_panes` is a leaf on the same terms, but it is deliberately
    // never entered from under `requests` at all: `session_request_list` reads
    // it first and `settle_session_launch` writes it after dropping the store.
    // One fewer edge in the order is one fewer thing a later change can break.

    /// Note that the project moved. Called by `set_dir` unconditionally, so a
    /// change away and back still invalidates anything captured before it.
    fn bump_project_epoch(&self) {
        self.project_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn current_project_epoch(&self) -> u64 {
        self.project_epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Note that the conductor role moved.
    fn bump_conductor_epoch(&self) {
        self.conductor_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn current_conductor_epoch(&self) -> u64 {
        self.conductor_epoch
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Note that a pane connected. A respawn of the same id is a new
    /// generation, so a request the previous incarnation made cannot be
    /// approved into the new one.
    fn bump_pane_generation(&self, pane: &str) {
        *self
            .pane_generation
            .lock()
            .unwrap()
            .entry(pane.to_string())
            .or_insert(0) += 1;
    }

    fn generation_of(&self, pane: &str) -> u64 {
        self.pane_generation
            .lock()
            .unwrap()
            .get(pane)
            .copied()
            .unwrap_or(0)
    }

    /// Drop the oldest terminal records once there are more than the cap.
    /// Pending and launching records are never evicted, however old.
    fn evict_terminal_requests(store: &mut RequestStore) {
        let terminal = store
            .requests
            .iter()
            .filter(|r| r.state.is_terminal())
            .count();
        if terminal <= MAX_TERMINAL_REQUESTS {
            return;
        }
        let mut to_drop = terminal - MAX_TERMINAL_REQUESTS;
        store.requests.retain(|r| {
            if to_drop > 0 && r.state.is_terminal() {
                to_drop -= 1;
                false
            } else {
                true
            }
        });
    }

    /// Admit a bounded request from the conductor, or say why not.
    ///
    /// Validation runs before anything is charged, so a malformed request does
    /// not consume the run's allowance. The cap check and the charge happen
    /// under one lock, so two concurrent requests cannot both pass a check for
    /// the last slot.
    #[allow(clippy::too_many_arguments)]
    pub fn admit_session_request(
        &self,
        requester: &str,
        kind: &str,
        model: &str,
        reason: &str,
        isolate: bool,
        model_verified: bool,
    ) -> Result<SessionRequest, String> {
        if !REQUESTABLE_KINDS.contains(&kind) {
            return Err(format!(
                "unknown host '{kind}'; this increment supports {}",
                REQUESTABLE_KINDS.join(", ")
            ));
        }
        check_request_field("model", model, MAX_MODEL_BYTES)?;
        check_request_field("reason", reason, MAX_REASON_BYTES)?;
        // The existing paid-OpenRouter rejection applies at admission as well
        // as at launch. It is a rejection rule, not a model allowlist.
        if kind == "opencode" {
            crate::opencode_model_guard(Some(model))?;
        }
        // Everything this request captures is read under one gate, together
        // with the rechecks that the requester may still make it. The tool
        // layer proves conductor authority *before* a catalogue probe that can
        // take seconds; a demotion during that probe used to leave admission
        // stamping the new conductor's epoch onto the old conductor's request,
        // and approval then found every epoch matching and launched it.
        //
        // Taken before `requests`, and `name_to_room`, `conductor`,
        // `pane_generation` and `pane_room_generation` are all leaves that
        // nothing acquires `requests` from under, so this order is the only
        // one in play.
        let _gate = self.gate().read().unwrap();

        let brain = self.room_for(requester);
        if brain != "main" {
            return Err(format!(
                "this increment supports the 'main' brain only; pane {requester} is in '{brain}'"
            ));
        }
        if self.conductor.lock().unwrap().as_deref() != Some(requester) {
            return Err(format!(
                "only the conductor may request a session; pane {requester} does not hold the role"
            ));
        }
        if self.is_halted() {
            return Err("dispatch is halted by the user (Stop). Do not retry.".to_string());
        }
        if !self.live_request_panes().iter().any(|p| p == requester) {
            return Err(format!(
                "pane {requester} is not running, so it cannot make a request"
            ));
        }

        // The project the human picked, not the directory its journal lives
        // in, and `None` stays `None`. See `Shared::project`.
        let project = self
            .selected_project()
            .map(|p| p.to_string_lossy().to_string());
        // Between the project and the epoch that dates it: the exact window a
        // switch used to slip through, leaving a request holding A's path with
        // B's epoch.
        self.hit_test_seam("request-capture");
        let now = Self::now_ms();
        let mut store = self.requests.lock().unwrap();
        let outstanding = store
            .requests
            .iter()
            .filter(|r| !r.state.is_terminal())
            .count();
        if outstanding >= MAX_OUTSTANDING_REQUESTS {
            return Err(format!(
                "{outstanding} session requests are already awaiting a human decision (limit {MAX_OUTSTANDING_REQUESTS}). Wait for one to be approved or denied."
            ));
        }
        if store.admitted >= MAX_ADMITTED_REQUESTS {
            return Err(format!(
                "this app run has already admitted {MAX_ADMITTED_REQUESTS} session requests. A human can reset the allowance."
            ));
        }
        store.next_id += 1;
        store.admitted += 1;
        let request = SessionRequest {
            request_id: format!("sreq-{}", store.next_id),
            kind: kind.to_string(),
            model: model.to_string(),
            model_verified,
            reason: reason.to_string(),
            isolate,
            project,
            brain,
            requester: requester.to_string(),
            state: RequestState::Pending,
            session_id: None,
            detail: None,
            created_ms: now,
            updated_ms: now,
            project_epoch: self.current_project_epoch(),
            conductor_epoch: self.current_conductor_epoch(),
            requester_generation: self.generation_of(requester),
            requester_room_generation: self.room_generation_of(requester),
        };
        store.requests.push(request.clone());
        drop(store);
        drop(_gate);
        self.app.emit("session-requests-changed");
        Ok(request)
    }

    /// Read one request back for its own requester.
    ///
    /// Reading grants no authority: it cannot launch, deny or reset anything.
    /// An ID that was never issued and one evicted from the bounded history are
    /// answered the same way, because telling them apart would need a permanent
    /// record of every ID ever issued.
    pub fn session_request_status(
        &self,
        request_id: &str,
        requester: &str,
    ) -> Result<SessionRequest, String> {
        let store = self.requests.lock().unwrap();
        let Some(request) = store.requests.iter().find(|r| r.request_id == request_id) else {
            return Err(format!("{request_id}: NotFoundOrExpired"));
        };
        if request.requester != requester {
            return Err(format!(
                "{request_id} belongs to another pane; a request is readable only by the pane that made it"
            ));
        }
        let brain = self.room_for(requester);
        if brain != request.brain {
            return Err(format!(
                "{request_id} was made from brain '{}', and pane {requester} is now in '{brain}'",
                request.brain
            ));
        }
        if self.generation_of(requester) != request.requester_generation {
            return Err(format!(
                "{request_id} was made by an earlier incarnation of pane {requester}"
            ));
        }
        Ok(request.clone())
    }

    /// Everything the human UI renders.
    pub fn session_request_list(&self) -> SessionRequestList {
        // Read before `requests` is taken, so this needs no claim about
        // whether `request_panes` may be entered from under it.
        let startups = self.request_pane_startups();
        let store = self.requests.lock().unwrap();
        let outstanding = store
            .requests
            .iter()
            .filter(|r| !r.state.is_terminal())
            .count();
        SessionRequestList {
            requests: store.requests.clone(),
            startups,
            outstanding,
            admitted: store.admitted,
            outstanding_limit: MAX_OUTSTANDING_REQUESTS,
            admitted_limit: MAX_ADMITTED_REQUESTS,
            allocator_ready: self.allocator.lock().unwrap().ready,
        }
    }

    /// Resolve a pending request without starting anything.
    pub fn deny_session_request(&self, request_id: &str) -> Result<SessionRequest, String> {
        let mut store = self.requests.lock().unwrap();
        let Some(request) = store
            .requests
            .iter_mut()
            .find(|r| r.request_id == request_id)
        else {
            return Err(format!("{request_id}: NotFoundOrExpired"));
        };
        // Repeated or racing decisions read back the settled state rather than
        // changing it. Denying something already launching would claim a
        // process was never started when it was.
        if request.state != RequestState::Pending {
            return Ok(request.clone());
        }
        request.state = RequestState::Denied;
        request.updated_ms = Self::now_ms();
        let settled = request.clone();
        Self::evict_terminal_requests(&mut store);
        drop(store);
        self.app.emit("session-requests-changed");
        Ok(settled)
    }

    /// Claim a pending request for launch, or refuse and settle it.
    ///
    /// This is the one atomic transition, and `RequestClaim::launch_authorized`
    /// is what makes it one. Returning only the record was not enough: a repeat
    /// Approve read back `Launching` and the command could not tell that from
    /// having just won the claim, so it called the spawn helper a second time
    /// for the same reserved id. The duplicate check inside the helper then
    /// refused, and that observed failure settled a request whose first process
    /// was running as `Failed`. Exactly one caller now gets the capability, and
    /// only that caller may spawn or settle.
    ///
    /// The captured world is rechecked here, under the lifecycle gate, because
    /// everything about it can have moved since the request was admitted, and
    /// because a check that is not ordered against those moves can be overtaken
    /// by one between passing and committing.
    pub fn claim_session_request(
        &self,
        request_id: &str,
        edited_model: Option<&str>,
    ) -> Result<RequestClaim, String> {
        let (claim, changed) = {
            // Held across the recheck and the commit transition together, so a
            // project switch, a conductor change, a brain move or Stop either
            // lands entirely before this claim reads the world or entirely
            // after it has committed. Nothing slow happens under it.
            //
            // Those are the world changes that take the gate. Pane death does
            // not and cannot, so `live` below is the one captured input this
            // hold does not freeze; it is decided again after the commit. See
            // `abandon_claim_if_requester_is_gone`.
            let _gate = self.gate().read().unwrap();

            // Read before `requests`, as before: liveness reaches the engine.
            let live = self.live_request_panes();
            let halted = self.is_halted();
            let current_project = self.current_project_epoch();
            let current_conductor = self.current_conductor_epoch();
            let conductor = self.conductor.lock().unwrap().clone();

            let mut store = self.requests.lock().unwrap();
            let Some(index) = store
                .requests
                .iter()
                .position(|r| r.request_id == request_id)
            else {
                return Err(format!("{request_id}: NotFoundOrExpired"));
            };
            if store.requests[index].state != RequestState::Pending {
                // Already claimed, denied or settled. Hand back the truth, and
                // no authority: this caller starts nothing and settles nothing.
                return Ok(RequestClaim {
                    request: store.requests[index].clone(),
                    launch_authorized: false,
                });
            }

            // Recheck the captured world. Each of these settles the request as
            // `Stale` rather than launching into a world it was not made for.
            // `name_to_room`, `pane_generation` and `pane_room_generation` are
            // leaves, so reading them from under `requests` introduces no new
            // order.
            let request = &store.requests[index];
            let requester = request.requester.clone();
            let stale = request_staleness(
                request,
                halted,
                current_project,
                current_conductor,
                conductor.as_deref(),
                &self.room_for(&requester),
                self.room_generation_of(&requester),
                self.generation_of(&requester),
                live.contains(&requester),
            );
            let outcome = if let Some(detail) = stale {
                let request = &mut store.requests[index];
                request.state = RequestState::Stale;
                request.detail = Some(detail);
                request.updated_ms = Self::now_ms();
                let settled = request.clone();
                Self::evict_terminal_requests(&mut store);
                (
                    RequestClaim {
                        request: settled,
                        launch_authorized: false,
                    },
                    true,
                )
            } else {
                // Validation has passed and nothing is committed yet. A world
                // change landing here is what the gate exists to exclude.
                self.hit_test_seam("request-claim-validated");
                // `allocator` is a leaf, so taking it here cannot deadlock
                // against anything that might want `requests`.
                let session_id = self.allocator.lock().unwrap().reserve()?;
                let request = &mut store.requests[index];
                if let Some(model) = edited_model {
                    request.model = model.to_string();
                }
                request.state = RequestState::Launching;
                request.session_id = Some(session_id);
                request.updated_ms = Self::now_ms();
                let committed = request.clone();
                // After the final liveness snapshot and after the transition,
                // and still before any authority has left this function. A
                // removal attempted from here is attempting it while the gate
                // is held for read, which is the interleaving the ordering has
                // to decide rather than the one it can avoid.
                self.hit_test_seam("request-claim-committed");
                (
                    RequestClaim {
                        request: committed,
                        launch_authorized: true,
                    },
                    true,
                )
            };

            // `requests` goes before the recheck below, which reads the engine:
            // the engine is taken before `requests` and never under it.
            drop(store);
            self.withdraw_if_requester_vanished(outcome)
        };

        // Startup tracking begins at the claim, not at a successful spawn.
        // The pane id is reserved here and nothing else can be handed it, so
        // this is the earliest moment the record can exist -- and it has to
        // exist before the process does, because a CLI can reach its endpoint
        // and take a dispatch while the spawn call that started it has not
        // returned. A pane with no record is treated as a manual pane, which
        // skipped the first-dispatch gate and the connection accounting the
        // packet requires. Outside `requests`, which `request_panes` must
        // never be taken from under.
        if claim.launch_authorized {
            if let Some(pane) = claim.request.session_id.as_deref() {
                self.register_request_pane(pane);
            }
        }
        if changed {
            self.app.emit("session-requests-changed");
        }
        Ok(claim)
    }

    /// Withdraw a claim whose requester vanished without the gate noticing.
    ///
    /// The gate orders every *observed* removal against this claim: an explicit
    /// close and an agent exit both take it for write, so neither can complete
    /// between the liveness snapshot and the commit while this holds it for
    /// read. Those cases never reach here.
    ///
    /// What the gate cannot order is a process that simply died. Nothing takes
    /// a lock at the instant an OS reaps a child; the death is noticed lazily,
    /// the next time `liveness` reaches `try_wait`. So liveness is read once
    /// more, and because this still runs under the gate, the answer it acts on
    /// is one a gated removal could not have produced. A commitment that won
    /// the race is never retroactively invalidated by a close or an exit; only
    /// a death that was already true and merely unnoticed can withdraw it.
    ///
    /// Called with `requests` released and the gate held. Reads the engine and
    /// then retakes `requests`, which is the one order this file allows.
    ///
    /// Returns the outcome untouched when it carried no authority, or when the
    /// requester is still running. Otherwise the request settles `Stale` with
    /// the same sentence the first check would have written, and the caller
    /// gets no authority: it starts nothing and settles nothing.
    ///
    /// `Launching` existed briefly in the store. Nothing else could observe it
    /// as claimable, because only a `Pending` request can be claimed and this
    /// one had already left that state, and the caller's single
    /// `session-requests-changed` emit covers both transitions as one.
    ///
    /// The reserved id is not handed back to the allocator. Ids are never
    /// reused by design, so this skips a number, exactly as a request denied
    /// after reservation would.
    fn withdraw_if_requester_vanished(
        &self,
        outcome: (RequestClaim, bool),
    ) -> (RequestClaim, bool) {
        let (claim, changed) = outcome;
        if !claim.launch_authorized {
            return (claim, changed);
        }
        // `engine` before `requests`, never the other way.
        if self.live_request_panes().contains(&claim.request.requester) {
            return (claim, changed);
        }

        let mut store = self.requests.lock().unwrap();
        let Some(request) = store
            .requests
            .iter_mut()
            .find(|r| r.request_id == claim.request.request_id)
        else {
            // Evicted under us. No authority either way, and nothing to settle.
            return (
                RequestClaim {
                    request: claim.request,
                    launch_authorized: false,
                },
                changed,
            );
        };
        if request.state != RequestState::Launching {
            return (
                RequestClaim {
                    request: request.clone(),
                    launch_authorized: false,
                },
                changed,
            );
        }
        request.state = RequestState::Stale;
        request.detail = Some(requester_gone_detail(&request.requester));
        // A request that never launched must not name a pane, or the UI would
        // offer a session id nothing was ever started under.
        request.session_id = None;
        request.updated_ms = Self::now_ms();
        let settled = request.clone();
        Self::evict_terminal_requests(&mut store);
        (
            RequestClaim {
                request: settled,
                launch_authorized: false,
            },
            true,
        )
    }

    /// Record what a launch actually did.
    ///
    /// `Failed` is only ever written from an observed backend failure. A
    /// frontend RPC timeout is not a failure and must not come through here.
    pub fn settle_session_launch(&self, request_id: &str, outcome: Result<(), String>) {
        let mut failed_pane: Option<String> = None;
        let mut store = self.requests.lock().unwrap();
        if let Some(request) = store
            .requests
            .iter_mut()
            .find(|r| r.request_id == request_id)
        {
            if request.state == RequestState::Launching {
                match outcome {
                    Ok(()) => {
                        // The startup record was written at the claim, so
                        // there is nothing to register here. This now runs
                        // while the child is still alive rather than after it
                        // has exited; see `approve_session_request`.
                        request.state = RequestState::Started;
                    }
                    Err(detail) => {
                        request.state = RequestState::Failed;
                        request.detail = Some(detail);
                        // No process exists for this pane and none ever will,
                        // so the startup record the claim wrote has to go.
                        // Deferred until the loop ends because `request_panes`
                        // must not be taken while `requests` is held.
                        failed_pane = request.session_id.clone();
                    }
                }
                request.updated_ms = Self::now_ms();
            }
        }
        Self::evict_terminal_requests(&mut store);
        drop(store);
        if let Some(pane) = failed_pane {
            self.forget_request_pane(&pane);
        }
        self.app.emit("session-requests-changed");
    }

    /// Human allowance reset. Clears the admitted count and terminal history so
    /// requesting can continue, while leaving pending and launching work alone:
    /// a reset is a change of allowance, not a cancellation.
    pub fn reset_session_requests(&self) -> SessionRequestList {
        {
            let mut store = self.requests.lock().unwrap();
            store.requests.retain(|r| !r.state.is_terminal());
            store.admitted = 0;
            // `next_id` deliberately keeps counting: a reset must not let a new
            // request reuse an ID a poller still holds.
        }
        self.app.emit("session-requests-changed");
        self.session_request_list()
    }

    /// Complete the restore barrier: raise the id floor past every pane the
    /// frontend put on screen, then allow launches.
    pub fn initialize_sessions(&self, restored_ids: &[String]) -> SessionRequestList {
        self.allocator.lock().unwrap().initialize(restored_ids);
        self.app.emit("session-requests-changed");
        self.session_request_list()
    }

    /// Which panes count as running, for the commitment check.
    #[cfg(not(test))]
    fn live_request_panes(&self) -> Vec<String> {
        self.live_ids()
    }

    /// Test builds answer from an explicit set rather than a real process table.
    ///
    /// The set belongs to the engine, so `SessionManager::kill` and the
    /// observed-exit path remove from it under the lifecycle gate exactly as
    /// they remove a real handle. A test that closes a pane therefore travels
    /// the production removal path and is ordered against commitment by the
    /// production lock, rather than by a table only tests can reach.
    #[cfg(test)]
    fn live_request_panes(&self) -> Vec<String> {
        self.engine
            .test_live_panes
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect()
    }

    /// Mark a pane live for the commitment check. Test builds only.
    #[cfg(test)]
    pub fn mark_request_pane_live(&self, pane: &str) {
        self.engine
            .test_live_panes
            .lock()
            .unwrap()
            .insert(pane.to_string());
    }

    /// Drop a pane from the commitment check WITHOUT the gate. Test builds only.
    ///
    /// Deliberately ungated, and not the same thing as closing a pane. This
    /// stands for the death nothing can order: a process that exits on its own
    /// is noticed lazily, the next time `liveness` reaches `try_wait`, and no
    /// lock was held at the moment it happened. `SessionManager::kill` is the
    /// orderable half and takes the gate; use the engine directly to exercise
    /// it. Calling this from inside a claim's seam is also the only form that
    /// works there: the claim holds the gate for read on that thread, so a
    /// gated removal on the same thread would deadlock rather than race.
    #[cfg(test)]
    pub fn mark_request_pane_dead(&self, pane: &str) {
        self.engine.test_live_panes.lock().unwrap().remove(pane);
    }

    /// Start tracking a pane that a session request created.
    ///
    /// Called from the winning claim, as soon as the id is reserved, rather
    /// than after a successful spawn. Registering later left a real window in
    /// which the child was running and connected while `admit_request_pane_
    /// dispatch` still saw no record and waved it through as a manual pane.
    /// `launched_ms` therefore dates from the claim, which bounds the whole
    /// launch rather than only the part after it returned.
    pub fn register_request_pane(&self, pane: &str) {
        let now = Self::now_ms();
        // A CLI can reach its endpoint before the spawn call that started it
        // has returned, so `mark_connected` may already have fired for this
        // pane with no record to write to. Seeding from `connected` is what
        // stops that pane reading `Starting` forever. Taken before
        // `request_panes` and never the other way around.
        let already_connected = self.is_connected(pane);
        self.request_panes.lock().unwrap().insert(
            pane.to_string(),
            StartupRecord {
                pane: pane.to_string(),
                state: StartupState::Starting,
                admitted: false,
                launched_ms: now,
                connected_ms: already_connected.then_some(now),
            },
        );
    }

    /// Note that a request-created pane reached its endpoint. A no-op for a
    /// manual pane, which this increment leaves alone.
    fn note_request_pane_connected(&self, pane: &str) {
        let now = Self::now_ms();
        if let Some(record) = self.request_panes.lock().unwrap().get_mut(pane) {
            // Only the first connection sets the clock. A later reconnection
            // of the same incarnation should not restart the startup story.
            if record.connected_ms.is_none() {
                record.connected_ms = Some(now);
            }
        }
    }

    /// Forget a request-created pane's startup state.
    ///
    /// Called on respawn for the same reason `connected` is cleared there: the
    /// pane wearing this id is a different process, and it has not connected
    /// or taken a dispatch, whatever the last one did.
    fn forget_request_pane(&self, pane: &str) {
        self.request_panes.lock().unwrap().remove(pane);
    }

    /// Begin a request-created pane's startup story again, keeping the gate.
    ///
    /// The reasoning `forget_request_pane` states is right and the deletion was
    /// the wrong way to act on it: a new incarnation has not connected and has
    /// not taken a dispatch, whatever the last one did, and that is a reset of
    /// the record rather than its removal. Removing it also removes the pane
    /// from the set `admit_request_pane_dispatch` checks at all, so the first
    /// dispatch is waved through as a manual pane's would be. A pane no request
    /// created still has no record here and is still left alone.
    ///
    /// `launched_ms` restarts too, so for a requested pane the deadline dates
    /// from this call rather than from the claim that registered it. That is
    /// the span between the claim and the spawn helper reaching this line,
    /// before the PTY exists and before anything slow, so it still bounds the
    /// whole launch in the sense `register_request_pane` means. Keeping the old
    /// value instead would hand a respawn its predecessor's clock, which can
    /// read as timed out the moment it starts.
    fn restart_request_pane(&self, pane: &str) {
        let now = Self::now_ms();
        // `connected` before `request_panes`, the order `register_request_pane`
        // documents, and seeded the same way: a CLI that reached its endpoint
        // between the caller clearing `connected` and this line is connected,
        // and reading it here is what keeps that pane off the timeout path.
        let already_connected = self.is_connected(pane);
        if let Some(record) = self.request_panes.lock().unwrap().get_mut(pane) {
            record.state = StartupState::Starting;
            record.admitted = false;
            record.launched_ms = now;
            record.connected_ms = already_connected.then_some(now);
        }
    }

    /// The current startup record for a pane, label included, or `None` for a
    /// pane no request created.
    pub fn request_pane_startup(&self, pane: &str) -> Option<StartupRecord> {
        let now = Self::now_ms();
        let mut panes = self.request_panes.lock().unwrap();
        let record = panes.get_mut(pane)?;
        record.state = startup_label(record.connected_ms, record.launched_ms, now);
        Some(record.clone())
    }

    /// Every request-created pane's startup record, for the human UI.
    pub fn request_pane_startups(&self) -> Vec<StartupRecord> {
        let now = Self::now_ms();
        let mut panes = self.request_panes.lock().unwrap();
        let mut out: Vec<StartupRecord> = panes
            .values_mut()
            .map(|record| {
                record.state = startup_label(record.connected_ms, record.launched_ms, now);
                record.clone()
            })
            .collect();
        out.sort_by(|a, b| a.pane.cmp(&b.pane));
        out
    }

    /// The first-dispatch admission check for request-created panes.
    ///
    /// A pane no request created is admitted unchanged: manual panes keep
    /// their existing behavior in this increment.
    fn admit_request_pane_dispatch(&self, pane: &str) -> Result<(), String> {
        let Some(record) = self.request_pane_startup(pane) else {
            return Ok(());
        };
        startup_admission(
            pane,
            record.state,
            record.admitted,
            self.engine.output_age_ms(pane),
        )
    }

    /// Record that a request-created pane has taken a dispatch, so the startup
    /// check stops applying to it.
    fn mark_request_pane_admitted(&self, pane: &str) {
        if let Some(record) = self.request_panes.lock().unwrap().get_mut(pane) {
            record.admitted = true;
        }
    }

    /// The one lifecycle gate the packet requires, ordered before every state
    /// lock below it.
    ///
    /// Owned by `SessionManager` rather than by this type, because ordering a
    /// request's commitment against a session's disappearance needs both sides
    /// to take the same lock, and only one of them can hold the other: this
    /// type holds an `Arc<SessionManager>`, never the reverse. Borrowing it
    /// here is what makes it one boundary rather than two that agree by
    /// convention.
    ///
    /// Taken for **write** by each mutation that changes the world a request
    /// was made in (project, conductor, brain assignment, pane generation,
    /// Stop) and by the two observed session removals, explicit close and
    /// agent exit. Taken for **read** across a request's coherent capture at
    /// admission and its short commitment transition at claim. Nothing slow
    /// runs under it: catalogue validation, spawning and event emission all
    /// stay outside.
    ///
    /// Independently atomic epochs are not this property, which is the defect
    /// this replaces. A claim could read `halted == false` and matching
    /// epochs, then Stop or a project switch could complete, and the claim
    /// would still reserve an id and write `Launching`: the change won the
    /// race and a process was authorized anyway. Admission had the mirror
    /// problem, copying project A, letting a complete switch to B land, and
    /// then capturing B's epoch, producing a request whose path and epoch
    /// disagree and which approval would happily accept.
    ///
    /// A read guard rather than a mutex for the request paths because two
    /// concurrent claims exclude each other through `requests` already; what
    /// they must not interleave with is a world change, and that is a writer.
    fn gate(&self) -> &RwLock<()> {
        &self.engine.lifecycle
    }

    /// Reserve an id for a manual launch, through the same allocator the
    /// approved path uses, so the two cannot collide.
    pub fn reserve_session_id(&self) -> Result<String, String> {
        self.allocator.lock().unwrap().reserve()
    }

    /// Ids of panes whose agent process is still running.
    ///
    /// Everything that has to decide "is anyone there" goes through this rather
    /// than `engine.ids()`, so the dead-pane answer is the same whether it is
    /// reached from the roster, a dispatch, or a task collection.
    fn live_ids(&self) -> Vec<String> {
        self.engine
            .liveness()
            .into_iter()
            .filter(|(_, alive)| *alive)
            .map(|(id, _)| id)
            .collect()
    }

    /// Settle any task whose pane has died, then report which panes are live.
    ///
    /// Called from the three places that ask about task state or pick a target:
    /// the roster, task collection, and dispatch. Reconciling at the read rather
    /// than on a timer means there is no background sweep to keep alive and no
    /// window in which a caller sees a task the roster has already written off.
    /// The cost is one non-blocking `try_wait` per pane per call, which is
    /// cheaper than the poll it replaces.
    fn reconcile_abandoned(&self) -> Vec<String> {
        let live = self.live_ids();
        let now = Self::now_ms();
        let changed = self.mutate_and_journal(|tasks| {
            let changed = abandon_lost(tasks, &live, now);
            (changed.clone(), changed)
        });
        if !changed.is_empty() {
            for task in &changed {
                if task.status == STATUS_ABANDONED {
                    eprintln!(
                        "[pantheon] task {} abandoned: target '{}' is gone",
                        task.id, task.target
                    );
                } else if task.reviewer_gone {
                    eprintln!(
                        "[pantheon] task {} flagged: reviewer '{}' is gone",
                        task.id, task.reviewer
                    );
                } else {
                    eprintln!(
                        "[pantheon] task {} unflagged: reviewer '{}' is live again",
                        task.id, task.reviewer
                    );
                }
            }
            self.app.emit("conductor-changed");
        }
        live
    }

    /// Approving or rejecting both end `caller`'s occupancy as this task's
    /// reviewer, so its pane is drained either way; a rejection also owes
    /// the target a rework notice, drained on its pane too.
    fn review_task(
        &self,
        caller: &str,
        id: &str,
        approved: bool,
        findings: &str,
    ) -> Result<Task, TaskAccessError> {
        let task = self.mutate_task_and_journal(id, |tasks| {
            review_pending(tasks, caller, id, approved, findings, Self::now_ms())
        })?;
        self.app.emit("context-changed");
        self.drain_pane(caller);
        if task.status == "rework" {
            self.drain_pane(&task.target);
        }
        Ok(task)
    }

    /// Block a task on a question for its conductor.
    fn ask_task_question(&self, caller: &str, id: &str, question: &str) -> Result<(), AskError> {
        self.mutate_task_and_journal(id, |tasks| {
            ask_pending(tasks, caller, id, question, Self::now_ms())
        })?;
        self.app.emit("conductor-changed");
        Ok(())
    }

    /// Answer a blocked task's open question and set it working again.
    fn answer_task_question(
        &self,
        caller: &str,
        id: &str,
        answer: &str,
    ) -> Result<String, AskError> {
        let conductor = self.conductor();
        let question = self.mutate_and_journal(|tasks| {
            match answer_pending(tasks, caller, conductor.as_deref(), id, answer) {
                Ok(question) => match tasks.iter().find(|t| t.id == id).cloned() {
                    Some(t) => (Ok(question), vec![t]),
                    None => (Err(AskError::Access(TaskAccessError::NotFound)), Vec::new()),
                },
                Err(e) => (Err(e), Vec::new()),
            }
        })?;
        self.app.emit("conductor-changed");
        Ok(question)
    }

    /// The open question on a task, for the agent that is waiting on it.
    fn task_answer(&self, id: &str) -> Option<Exchange> {
        self.tasks
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.exchanges.last().cloned())
    }

    /// Returns the task, so the caller can tell the agent what actually
    /// happened to it. "Result recorded" is the wrong thing to say when the
    /// work has gone to a reviewer and is not finished.
    ///
    /// Finishing always ends `caller`'s own occupancy as this task's target,
    /// so its pane is drained; when the work went to a reviewer, that
    /// reviewer's pane is drained too, to try delivering the review request
    /// immediately rather than leaving it for the next unrelated event.
    fn finish_task(&self, caller: &str, id: &str, result: &str) -> Result<Task, TaskAccessError> {
        let _store = self.store_gate.read().unwrap();
        self.finish_task_inner(caller, id, result, false)
    }

    fn finish_task_inner(
        &self,
        caller: &str,
        id: &str,
        result: &str,
        from_exit: bool,
    ) -> Result<Task, TaskAccessError> {
        // Held only across the ledger write, and released before the drains
        // below take it. A headless exit never races a pane write.
        let pane_lock = (!from_exit).then(|| self.pane_delivery_lock(caller));
        let pane_gate = pane_lock.as_ref().map(|lock| lock.lock().unwrap());
        let task = self.mutate_task_and_journal(id, |tasks| {
            if from_exit && self.headless_reported.lock().unwrap().contains(id) {
                return Err(TaskAccessError::NotPending);
            }
            let result = finish_pending(tasks, caller, id, result, Self::now_ms());
            if result.is_ok()
                && !from_exit
                && self.headless_running.lock().unwrap().contains_key(id)
            {
                self.headless_reported.lock().unwrap().insert(id.into());
            }
            result
        })?;
        drop(pane_gate);
        self.app.emit("conductor-changed");
        self.drain_pane(caller);
        if task.status == "in_review" {
            self.drain_pane(&task.reviewer);
        }
        Ok(task)
    }

    /// Mark a recorded task as errored when terminal delivery fails. A task
    /// that completed or was cancelled concurrently is never overwritten.
    fn mark_delivery_failed(&self, id: &str) {
        let now = Self::now_ms();
        let changed = self.mutate_and_journal(|tasks| {
            if !mark_pending_error(tasks, id, now) {
                return (false, Vec::new());
            }
            match tasks.iter().find(|t| t.id == id).cloned() {
                Some(t) => (true, vec![t]),
                None => (false, Vec::new()),
            }
        });
        if changed {
            self.app.emit("conductor-changed");
        }
    }

    /// Look a task up, flipping it to "overdue" if it has aged out.
    fn task_status(&self, caller: &str, id: &str) -> Result<Task, TaskAccessError> {
        // Same reason as `tasks_from`: asking after one task must be able to
        // answer "its pane is gone", not just "still pending".
        self.reconcile_abandoned();
        let now = Self::now_ms();
        self.mutate_and_journal(|tasks| {
            let t = match task_for_reader(tasks, caller, id) {
                Ok(t) => t,
                Err(e) => return (Err(e), Vec::new()),
            };
            let previous = t.status.clone();
            age(t, now);
            let changed = if t.status != previous {
                vec![t.clone()]
            } else {
                Vec::new()
            };
            (Ok(t.clone()), changed)
        })
    }

    /// Every task a given agent dispatched, aged out the same way `task_status`
    /// ages a single one. This is what makes a parallel fan-out cheap to
    /// collect: without it a conductor holding six task ids has to make six
    /// round trips to find out that five are still running.
    fn tasks_from(&self, from: &str) -> Vec<Task> {
        // Settle dead panes first, so a collection reports "abandoned" on the
        // call where the pane is found gone rather than one call later. This is
        // the call a conductor makes while waiting, so it is the one that has to
        // stop it waiting. Done before the lock, because it takes the lock.
        self.reconcile_abandoned();
        let now = Self::now_ms();
        self.mutate_and_journal(|tasks| {
            let mut changed = Vec::new();
            let result = tasks
                .iter_mut()
                .filter(|t| t.from == from)
                .map(|t| {
                    let previous = t.status.clone();
                    age(t, now);
                    if t.status != previous {
                        changed.push(t.clone());
                    }
                    t.clone()
                })
                .collect();
            (result, changed)
        })
    }

    /// Validate and hand a task to a live session: the shared core of the
    /// agent-facing `dispatch` MCP tool and the human-facing `human_dispatch`
    /// Tauri command (lib.rs): one ledger and one set of rules regardless of
    /// who started the task. Conductor-only enforcement is deliberately NOT
    /// here: that's an MCP-specific policy the `dispatch` tool applies before
    /// calling this, and `human_dispatch` has no agent identity to check it
    /// to check it against: the human already decided who to promote.
    ///
    /// The task record is created in "pending" (or, when the target is
    /// occupied, "queued") status BEFORE `submit_to` is called. That closes
    /// the original race while still allowing an unusually fast target to
    /// complete the task as soon as it receives the prompt. The gap that
    /// left open, from before Phase 1, is between that creation and the
    /// write: the occupancy check, the task creation, and the delivery
    /// decision all happen while holding `delivery` as a reader, so
    /// `set_halted` cannot cancel this task in between without this call
    /// seeing it before it types anything.
    pub fn dispatch_task(
        &self,
        from: &str,
        target: &str,
        task: &str,
        reviewer: &str,
    ) -> Result<DispatchOutcome, String> {
        self.dispatch_task_mode(from, target, task, reviewer, false, None)
    }

    fn dispatch_task_mode(
        &self,
        from: &str,
        target: &str,
        task: &str,
        reviewer: &str,
        headless: bool,
        budget_usd: Option<f64>,
    ) -> Result<DispatchOutcome, String> {
        // Liveness, not membership, and it settles dead panes' tasks on the way
        // past. Dispatching into a pane whose process has exited was the way
        // this failure compounded: the work was never done, the task never
        // closed, and the conductor re-dispatched the same brief to the same
        // corpse. A reviewer is chosen from the same list for the same reason.
        let live = self.reconcile_abandoned();
        let target_is_live = live.iter().any(|i| i == target);

        // Before a slot is taken and before the task is recorded, like every other
        // refusal here: a dispatch naming an impossible reviewer should cost
        // nothing and leave nothing to collect.
        let reviewer = choose_reviewer(reviewer, from, target, &live, &self.sessions_snapshot())?;

        // Built before the gate because the size rule needs the finished
        // injection, and the id is part of what it measures. Nothing here
        // mutates: every refusal below still takes no slot and records no
        // task, which `a_refused_dispatch_charges_nothing_and_records_nothing`
        // holds us to.
        let id = uuid::Uuid::new_v4().simple().to_string();
        let injection = dispatch_prompt(from, &id, task);
        // Apply identity/liveness policy before the mode-specific size/host policy.
        dispatch_precheck(self.is_halted(), from, target, target_is_live, "")?;
        if !headless {
            if let Some(refusal) = oversize_refusal_at(&injection, self.engine.prompt_limit(target))
            {
                return Err(refusal);
            }
        }
        // Startup admission for panes a session request created, after the
        // identity and liveness rules and still before the cap check, so a pane
        // that is merely too early costs nothing and records no task.
        self.admit_request_pane_dispatch(target)?;
        let budget_usd = if headless {
            let launch = self
                .engine
                .launch_of(target)
                .ok_or_else(|| format!("no live session '{target}'"))?;
            dispatch_mode_precheck(target, task, Some(&launch))?;
            Some(effective_headless_budget(budget_usd)?)
        } else {
            None
        };

        // Held from here through the write (when there is one): `set_halted`
        // and `cancel_tasks` both take `delivery` exclusively before they
        // touch a task, so once this is held, neither can act until it
        // releases. `pane_delivery_lock(target)` is the second, narrower
        // exclusion this needs on top of that: `delivery` only ever keeps
        // Stop and cancel out, since any number of readers (this dispatch,
        // a concurrent one, drain_pane) can hold it at once, so without the
        // per-pane lock too, a dispatch landing while drain_pane had
        // already picked this target's queue head but not yet promoted it
        // would see the pane as free and deliver at the same time, out of
        // order. See `pane_delivery`.
        let delivery_gate = self.delivery.read().unwrap();
        let pane_lock = self.pane_delivery_lock(target);
        let pane_gate = pane_lock.lock().unwrap();

        // The queue cap and the in-flight cap are both checked inside
        // `enqueue_within_cap`, atomically with the task's creation; see
        // its doc comment for why a separate check beforehand (this
        // function's previous shape) let two concurrent dispatches both
        // pass the same stale depth.
        let now = Self::now_ms();
        let (_, occupied, queue_len) = match self.enqueue_within_cap(target, |occupied| Task {
            id: id.clone(),
            from: from.to_string(),
            target: target.to_string(),
            task: task.to_string(),
            status: if occupied { STATUS_QUEUED } else { "pending" }.to_string(),
            result: String::new(),
            ts_ms: now,
            reviewer: reviewer.clone(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            done_ms: None,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: if headless {
                "headless".into()
            } else {
                pane_mode()
            },
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd,
        }) {
            Err(refusal) => {
                drop(pane_gate);
                drop(delivery_gate);
                return Err(refusal);
            }
            Ok(v) => v,
        };
        self.app.emit("conductor-changed");

        if occupied {
            drop(pane_gate);
            drop(delivery_gate);
            return Ok(DispatchOutcome {
                task_id: id,
                delivered: false,
                reviewer,
                already_busy: queue_predecessor(&self.tasks.lock().unwrap(), target),
                queued: true,
                queue_position: Some(queue_len),
                quiet_age_secs: None,
            });
        }

        if headless {
            let quiet_age_secs = self
                .engine
                .headless_activity_age_ms(target)
                .filter(|age| *age < crate::headless::HEADLESS_QUIET_MS)
                .map(|age| age / 1000);
            return Ok(DispatchOutcome {
                task_id: id,
                delivered: false,
                reviewer,
                already_busy: None,
                queued: true,
                queue_position: None,
                quiet_age_secs,
            });
        }

        // Typed into the target's terminal, so the human sees every
        // instruction. Submit Enter separately: Codex and Claude Code treat
        // text+CR in one PTY write as a paste and can leave it waiting in
        // the input editor; see `SessionManager::submit_to`. `is_halted` is
        // re-read here, inside the gate, because the precheck above ran
        // before the gate was taken and before the task existed at all.
        let delivered = if self.is_halted() {
            false
        } else {
            self.engine.submit_to(target, &injection)
        };
        drop(pane_gate);
        drop(delivery_gate);
        if delivered {
            // The startup gate is a gate on the *first* dispatch, and only a
            // delivered one counts. A refused or undelivered attempt leaves
            // the pane where it was, still waiting to prove itself.
            self.note_pane_contact(target);
            self.mark_request_pane_admitted(target);
        } else {
            self.mark_delivery_failed(&id);
        }
        Ok(DispatchOutcome {
            task_id: id,
            delivered,
            reviewer,
            already_busy: None,
            queued: false,
            queue_position: None,
            quiet_age_secs: None,
        })
    }

    /// Cancel every id in `ids` that is still open, recording `reason` on
    /// each. Conductor-only enforcement lives in the `cancel_task` tool, the
    /// same as `dispatch_task`.
    ///
    /// Takes several ids in one call because the failure this exists for is a
    /// pile of stale tasks, not one: 38 open tasks aged 1 to 113 hours,
    /// measured 2026-09-03, with no way to close them at all. A conductor
    /// clearing that pile one id per call is a conductor that gives up before
    /// finishing.
    ///
    /// Takes `delivery` exclusively, the same way `set_halted` does: without
    /// it, a cancel could land between a delivery path's status check and
    /// its `submit_to` call, cancelling a task that gets typed into a
    /// terminal anyway a moment later.
    ///
    /// Cancelling a task can end its target's or its reviewer's occupancy
    /// (a queued task cancels out of the queue without occupying anyone, so
    /// draining it is a harmless no-op), so every distinct pane touched by a
    /// cancelled task is drained afterwards, once `delivery` is released.
    fn cancel_tasks(&self, ids: &[String], reason: &str) -> Vec<(String, CancelOutcome)> {
        let delivery_gate = self.delivery.write().unwrap();
        let now = Self::now_ms();
        let (results, changed) = self.mutate_and_journal(|tasks| {
            let results: Vec<(String, CancelOutcome)> = ids
                .iter()
                .map(|id| (id.clone(), cancel_pending(tasks, id, reason, now)))
                .collect();
            let changed: Vec<Task> = results
                .iter()
                .filter(|(_, outcome)| *outcome == CancelOutcome::Cancelled)
                .filter_map(|(id, _)| tasks.iter().find(|t| &t.id == id).cloned())
                .collect();
            ((results, changed.clone()), changed)
        });
        if !changed.is_empty() {
            self.app.emit("conductor-changed");
        }
        for task in &changed {
            if self.headless_running.lock().unwrap().contains_key(&task.id) {
                let _ = self.engine.kill_headless_for_pane(&task.target);
            }
        }
        drop(delivery_gate);
        let mut drained: Vec<&str> = Vec::new();
        for t in &changed {
            for pane in [t.target.as_str(), t.reviewer.as_str()] {
                if !pane.is_empty() && !drained.contains(&pane) {
                    drained.push(pane);
                    self.drain_pane(pane);
                }
            }
        }
        results
    }

    /// Retarget a pending/overdue/abandoned task to a new live session,
    /// redelivering the same brief, or hand an in_review/rework task to a new
    /// live reviewer. Conductor-only enforcement lives in the `reassign_task`
    /// tool, the same as `dispatch_task`; `caller` is that conductor, needed
    /// on retarget so the reassigned task's `from` follows the caller rather
    /// than staying pinned to whoever dispatched it first.
    ///
    /// Returns the task as it stands after the change, plus whether
    /// redelivery reached the new target's terminal. The second value is
    /// meaningless (`true`) when this call only changed the reviewer, because
    /// nothing is typed into a terminal for that: a reviewer's assignment is
    /// carried entirely by the `reviewer` field, the same way it is when
    /// `dispatch_task` first chooses one.
    ///
    /// Five rounds landed on this shape. Holding `tasks` across the
    /// mutation and its journal append is still what makes the record order
    /// agree with the mutation order (`mutate_and_journal`), but the third
    /// round found that holding `tasks` across `submit_to` too, on top of
    /// closing the halt race, stalled every other completion, review, and
    /// cancellation behind a PTY write. Delivery runs under `delivery`
    /// instead: a shared hold blocks `set_halted` and `cancel_tasks`'s
    /// exclusive one (and the reverse), so Stop or a cancel still cannot
    /// land mid-decision, without the task mutex ever being held across the
    /// write. The fourth round found the remaining gap: `delivery.read()`
    /// was taken only for the write itself, after the retarget mutation had
    /// already happened, so a Stop landing between the halted check above
    /// and the mutation could still turn an overdue or abandoned task
    /// pending after the halt, with nothing left to ever deliver it. The
    /// gate is now held from before the mutation through the write, so the
    /// halt check, the mutation, its journal, and the write are all one
    /// section nothing else can interleave with.
    ///
    /// A retarget that lands on an occupied pane is held the same way a
    /// fresh dispatch is: `reassign_pending` still moves it to `pending`
    /// (fresh delivery, fresh clock), but if the new target turns out to be
    /// occupied this flips it straight on to `queued` instead of typing over
    /// whatever that pane is doing, and `delivered` comes back `false`. The
    /// pane the task moved *off* of is drained afterwards, since retargeting
    /// away is one of the ways a pane stops being occupied.
    ///
    /// The fifth round found two more gaps in that occupied branch
    /// specifically. It used to drop `delivery_gate` before its own second
    /// mutation (the flip to `queued`), reopening the exact window the
    /// fourth round had just closed for the first one: a Stop or a cancel
    /// landing there could cancel the task, and the unconditional flip that
    /// followed would overwrite that, resurrecting it. The gate now spans
    /// both mutations, and the flip itself is conditional
    /// (`requeue_if_still_pending`) on nothing else having already decided
    /// the task's fate. And the occupancy read plus both branches now also
    /// hold `pane_delivery_lock(&task.target)`, the same lock `drain_pane`
    /// and `dispatch_task` hold for their own decide-then-send section:
    /// `delivery_gate` alone never excluded those from each other, since any
    /// number of readers can hold it at once. See `pane_delivery`.
    fn reassign_task(
        &self,
        caller: &str,
        id: &str,
        new_target: Option<&str>,
        new_reviewer: Option<&str>,
    ) -> Result<(Task, Delivery), ReassignError> {
        // Retargeting redelivers into the new target's terminal, the same as
        // dispatch, so it is gated by Stop the same way dispatch is. Handing
        // a task to a new reviewer types nothing into any terminal and is
        // not subject to it. This first check is cheap and early, but is not
        // itself what closes the race: the gate below is.
        if new_target.is_some() && self.is_halted() {
            return Err(ReassignError::Halted);
        }
        let live = self.reconcile_abandoned();
        let retargeting = new_target.is_some();
        if retargeting
            && self
                .tasks
                .lock()
                .unwrap()
                .iter()
                .any(|t| t.id == id && t.mode == "headless")
        {
            return Err(ReassignError::HeadlessRetarget);
        }
        if let Some(target) = new_target.filter(|_| new_reviewer.is_none()) {
            if live.iter().any(|id| id == target) {
                let limit = self.engine.prompt_limit(target);
                if let Some(task) = self.tasks.lock().unwrap().iter().find(|t| t.id == id) {
                    // `caller`, not `task.from`, on purpose: `reassign_pending`
                    // below overwrites `t.from` to `caller` in this exact
                    // branch (target reassignment) whenever they differ, so
                    // both delivery sites' `dispatch_prompt(&task.from, ...)`
                    // read the POST-mutation value, which by then already
                    // equals `caller`. Measuring `caller` here is measuring
                    // the same string delivery will use; measuring the
                    // pre-mutation `task.from` (the original dispatcher, about
                    // to be overwritten) would admit a brief that the actual
                    // write then silently refuses whenever the two ids differ
                    // in length. Confirmed empirically: reassigning
                    // `"small brief"` from `"sess-1"` to a new target as
                    // caller `"sess-10"` delivers with `sess-10` embedded, not
                    // `sess-1`, matching `t.from = caller.to_string()` above.
                    let prompt = dispatch_prompt(caller, &task.id, &task.task);
                    if let Some(reason) = oversize_refusal_at(&prompt, limit) {
                        return Err(ReassignError::Oversized(reason));
                    }
                }
            }
        }
        // Naming a pane task's own target again pastes its brief a second
        // time. What is on that screen is unknown, so this path sends no Enter
        // and never leaves the brief queued for a drain that would.
        let redelivery = new_reviewer.is_none()
            && new_target.is_some_and(|target| {
                let tasks = self.tasks.lock().unwrap();
                let Some(task) = tasks.iter().find(|t| t.id == id) else {
                    return false;
                };
                is_redelivery(task, target)
            });
        if redelivery {
            let target = new_target.unwrap_or_default();
            if !self
                .engine
                .program_of(target)
                .is_some_and(|program| crate::pane_input::is_codex(&program))
            {
                return Err(ReassignError::RedeliveryUnsupported);
            }
            // A notice the pane has not been shown is waiting behind this
            // task, the same rule `next_delivery_for` applies.
            let busy = self.tasks.lock().unwrap().iter().any(|t| {
                t.id != id && occupies_pane(t, target) && !undelivered_notice_for(t, target)
            }) || self.headless_busy(target);
            if busy {
                return Err(ReassignError::RedeliveryBusy);
            }
        }
        let now = Self::now_ms();

        // Captured before the mutation, so there is something to drain
        // afterwards if this retarget moves work off it. A reviewer
        // reassignment types nothing into any terminal, so it never frees a
        // pane and this stays `None` for that branch.
        let previous_target = if retargeting {
            self.tasks
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.id == id)
                .map(|t| t.target.clone())
        } else {
            None
        };

        // Held from here through the write: `set_halted` and `cancel_tasks`
        // both take `delivery` exclusively before they touch a task, so
        // once this is held, neither can act on this task, or flip
        // `halted`, until it releases.
        let delivery_gate = self.delivery.read().unwrap();
        if retargeting && self.is_halted() {
            return Err(ReassignError::Halted);
        }

        self.hit_test_seam("reassign_before_mutation");
        let task = self.mutate_and_journal(|tasks| {
            // `redelivery` was decided above. A task that only now looks like
            // one was promoted since, and its brief is already on the way.
            let promoted = !redelivery
                && new_reviewer.is_none()
                && new_target.is_some_and(|target| {
                    tasks.iter().any(|t| t.id == id && is_redelivery(t, target))
                });
            if promoted {
                return (Err(ReassignError::SameTarget), Vec::new());
            }
            match reassign_pending(tasks, id, caller, new_target, new_reviewer, &live, now) {
                Ok(t) => (Ok(t.clone()), vec![t]),
                Err(e) => (Err(e), Vec::new()),
            }
        })?;
        self.app.emit("conductor-changed");

        if !retargeting {
            // Recovered reviews owe the newly assigned process its brief.
            // Release the read guard before drain takes it: a waiting Stop
            // writer must not deadlock a recursive read on this thread.
            drop(delivery_gate);
            if task.status == "in_review" && !task.notice_delivered {
                self.drain_pane(&task.reviewer);
            }
            return Ok((task, Delivery::Submitted));
        }

        // Held from here alongside `delivery_gate`, for the new target:
        // `delivery_gate` only ever keeps Stop and cancel out, since any
        // number of readers (this call, a concurrent dispatch, drain_pane)
        // can hold it at once, so without this too, the occupancy read
        // below and whichever branch acts on it could interleave with one
        // of those on the same pane. See `pane_delivery`.
        self.hit_test_seam("reassign_before_pane_lock");
        let pane_lock = self.pane_delivery_lock(&task.target);
        let pane_gate = pane_lock.lock().unwrap();

        // The mutation above is a snapshot by now. A result can have been
        // stored while this waited for the pane; `finish_task` takes the same
        // lock, so whatever this reads holds until the write is done.
        let current = self
            .tasks
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == task.id)
            .cloned();
        if let Some(current) = current.filter(|t| t.status != "pending" || t.target != task.target)
        {
            drop(pane_gate);
            drop(delivery_gate);
            return Ok((current, Delivery::None));
        }
        if redelivery {
            self.hit_test_seam("reassign_before_write");
            let prompt = dispatch_prompt(&task.from, &task.id, &task.task);
            let pasted = self.engine.paste_to(&task.target, &prompt);
            drop(pane_gate);
            drop(delivery_gate);
            // A failed paste leaves the task as it was: still pending, on the
            // pane that may well be working on it.
            let delivery = if pasted {
                Delivery::Pasted
            } else {
                Delivery::None
            };
            return Ok((task, delivery));
        }

        // Occupancy of the NEW target, checked while still under both gates
        // so nothing else can change what "occupied" means between this
        // read and whichever branch below acts on it. `excluding` the
        // task's own id matters here: `reassign_pending` just set its
        // status to `pending` against this very target, which would
        // otherwise make `occupying_task` see the task as occupying the
        // pane it is about to be delivered to.
        let occupied = {
            let tasks = self.tasks.lock().unwrap();
            occupying_task(&tasks, &task.target, &task.id).is_some()
                || self.headless_busy(&task.target)
        };

        let (result, delivered) = if occupied {
            // `delivery_gate` stays held through this mutation, not dropped
            // before it: dropping early let Stop or cancel take the gate in
            // the gap and cancel this task, and the unconditional flip to
            // `queued` that used to run here would then overwrite that
            // cancellation, resurrecting the task after it was stopped. The
            // gate now spans both mutations, so nothing can land in that
            // gap at all; `requeue_if_still_pending`'s own condition is the
            // second half of the fix, for anything that could still have
            // changed the task's fate before this call ever reached here.
            let queued = self.mutate_and_journal(|tasks| {
                match requeue_if_still_pending(tasks, &task.id, &task.target) {
                    Some(t) => (t.clone(), vec![t.clone()]),
                    None => (
                        tasks
                            .iter()
                            .find(|t| t.id == task.id)
                            .cloned()
                            .unwrap_or_else(|| task.clone()),
                        Vec::new(),
                    ),
                }
            });
            drop(pane_gate);
            drop(delivery_gate);
            (queued, Delivery::None)
        } else {
            // Same delivery path `dispatch_task` uses, so a reassigned brief
            // looks to the new target exactly like a fresh dispatch: typed
            // into its terminal, Enter sent separately. Still under both
            // gates, so nothing can have cancelled this task, flipped
            // halted, or raced it onto the same pane since the mutation
            // just journaled it pending.
            let injection = dispatch_prompt(&task.from, &task.id, &task.task);
            let delivered = self.engine.submit_to(&task.target, &injection);
            if delivered {
                self.note_pane_contact(&task.target);
            }
            drop(pane_gate);
            drop(delivery_gate);
            let result = if delivered {
                task
            } else {
                self.mark_delivery_failed(&task.id);
                self.tasks
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|t| t.id == task.id)
                    .cloned()
                    .unwrap_or(task)
            };
            let delivery = if delivered {
                Delivery::Submitted
            } else {
                Delivery::None
            };
            (result, delivery)
        };

        if let Some(old_target) = previous_target {
            self.drain_pane(&old_target);
        }
        Ok((result, delivered))
    }

    /// Deliver the next thing waiting for `pane`'s terminal, if the pane is
    /// free to receive it: an undelivered review request or rework notice,
    /// or the head of its dispatch queue (see `next_delivery_for`). A no-op
    /// when the pane is occupied, halted, or has nothing pending, which is
    /// the overwhelmingly common case, since almost every call to this
    /// frees nothing up.
    ///
    /// Called after every mutation that can end a pane's occupancy: a task
    /// finishing, being reviewed either way, cancelled, or moved off the
    /// pane by a retarget. `delivery` is held across the read that decides
    /// what to send and the `submit_to` that sends it, same as `dispatch_task`
    /// and `reassign_task`, so a Stop cannot land in between; the tasks lock
    /// is taken twice, briefly, for the read and for the write, and never
    /// held across the PTY write itself. `pane_delivery_lock(pane)` is held
    /// across that same span too, so a second, concurrent drain of this
    /// pane (or a dispatch or reassign landing on it) cannot select the
    /// same candidate this call already picked, or act on the pane while
    /// this call still has one reserved; see `pane_delivery`.
    fn drain_pane(&self, pane: &str) {
        let delivery_gate = self.delivery.read().unwrap();
        if self.is_halted() {
            return;
        }
        // A pane that has not connected since its most recent spawn has no
        // engine handle yet, or has one but the CLI has not finished
        // booting and would lose the bytes either way. Neither is a failed
        // delivery: there was no delivery to fail, so nothing here may
        // become `error` or count a notice as attempted. Leave it queued
        // (or undelivered) for the next trigger, which fires once the pane
        // actually connects; see `mark_connected`.
        if self.headless_busy(pane) || !self.is_connected(pane) {
            return;
        }
        let pane_lock = self.pane_delivery_lock(pane);
        let pane_gate = pane_lock.lock().unwrap();
        let candidate = {
            let tasks = self.tasks.lock().unwrap();
            next_delivery_for(&tasks, pane).cloned()
        };
        let Some(task) = candidate else {
            return;
        };
        // Test-only pause point: past selection, still holding `pane_gate`,
        // before submit_to or the post-submit journal below; see
        // `test_seam`.
        self.hit_test_seam("drain_pane");

        // A queued brief reaching a request-created pane is that pane's first
        // dispatch just as much as an immediate one is. `drain_pane` already
        // refuses an unconnected pane above, so reaching here means the pane
        // connected; the queue is what waited out its startup.
        if let Err(refusal) = self.admit_request_pane_dispatch(pane) {
            // Not a failed delivery: nothing was written, and the next
            // trigger will try again. Same treatment as the unconnected case.
            let _ = refusal;
            return;
        }

        let is_dispatch = task.status == STATUS_QUEUED;
        if is_dispatch && task.mode == "headless" {
            // Promotion reserves the queue head as pending. The worker retries
            // it until quiet; a later queued task cannot pass this reservation.
            let promoted = self.mutate_and_journal(|tasks| {
                let Some(t) = tasks
                    .iter_mut()
                    .find(|t| t.id == task.id && t.target == pane && t.status == STATUS_QUEUED)
                else {
                    return (false, Vec::new());
                };
                t.status = "pending".into();
                (true, vec![t.clone()])
            });
            if !promoted {
                return;
            }
            self.app.emit("conductor-changed");
            return;
        }
        let text = if is_dispatch {
            dispatch_prompt(&task.from, &task.id, &task.task)
        } else if task.status == "rework" {
            rework_notice(&task.id, &task.reviewer, &task.findings)
        } else {
            review_request_notice(&task.id, &task.target, &task.task)
        };
        let delivered = self.engine.submit_to(pane, &text);
        if delivered {
            self.note_pane_contact(pane);
        }
        let now = Self::now_ms();

        self.mutate_and_journal(|tasks| {
            let Some(t) = tasks.iter_mut().find(|t| t.id == task.id) else {
                return ((), Vec::new());
            };
            if is_dispatch {
                if delivered {
                    t.status = "pending".to_string();
                    t.ts_ms = now;
                } else {
                    t.status = "error".to_string();
                    t.done_ms = Some(now);
                }
            } else if delivered {
                t.notice_delivered = true;
            }
            // A failed notice leaves `notice_delivered` false so the next
            // drain of this pane retries it; nothing else changes.
            ((), vec![t.clone()])
        });
        if delivered && is_dispatch {
            self.mark_request_pane_admitted(pane);
        }
        drop(pane_gate);
        drop(delivery_gate);
        self.app.emit("conductor-changed");
    }

    /// Whether `pane` has connected to its MCP endpoint since its most
    /// recent spawn. See the `connected` field doc for why this, and not
    /// liveness or a recorded identity, is what gates `drain_pane`.
    fn is_connected(&self, pane: &str) -> bool {
        self.connected.lock().unwrap().contains(pane)
    }

    /// Record that a pane's MCP endpoint just received a request from it,
    /// and drain whatever was waiting on that. Call this from the actual
    /// connection points: the dedicated endpoint's per-session handler
    /// factory (one call per new session on that port) and
    /// `set_session_identity` on the shared endpoint. Not from
    /// `note_session`, which runs at spawn time before the PTY or its
    /// engine handle exist and is not evidence of anything reachable.
    pub fn mark_connected(&self, pane: &str) {
        self.connected.lock().unwrap().insert(pane.to_string());
        self.note_pane_contact(pane);
        self.note_request_pane_connected(pane);
        self.drain_pane(pane);
    }
}

/// Carry a live pane's kind/model forward across a `set_dir` switch, letting
/// only a genuinely dead name fall back to whatever the new journal says.
///
/// `old` is the sessions held in memory right before the switch; `new` is
/// what `load_brain` just read from the dir being switched to. For every
/// name in `live`, `old` wins: it reflects `note_session` or
/// `set_session_identity` calls the app already made for the pane that is
/// actually running, while `new` may be stale (a different project's
/// journal, or this project's own journal from before the pane's current
/// CLI connected). A name not in `live` is left entirely to `new`, since
/// nothing contradicts the journal for a pane that is not there to be wrong
/// about.
///
/// Returns the merged roster plus exactly the entries that differ from
/// `new`, so the caller can persist only those, the same "refresh when
/// different" rule `note_session` already applies. Pure (no lock, no I/O),
/// so the merge itself is testable without a live `Shared` or a running
/// pane, which the test fixture's engine cannot provide (it reports nothing
/// live).
fn merge_live_identity(
    old: &[AgentSession],
    new: &[AgentSession],
    live: &[String],
) -> (Vec<AgentSession>, Vec<AgentSession>) {
    let mut merged = new.to_vec();
    let mut changed = Vec::new();
    for prior in old {
        if !live.iter().any(|id| id == &prior.name) {
            continue;
        }
        match merged.iter_mut().find(|s| s.name == prior.name) {
            Some(existing) => {
                if existing.kind != prior.kind || existing.model != prior.model {
                    existing.kind = prior.kind.clone();
                    existing.model = prior.model.clone();
                    changed.push(existing.clone());
                }
            }
            // Live per the engine, but the new journal has never heard of it
            // (a brand-new project). Carry the in-memory record forward
            // rather than dropping a pane the roster already knows.
            None => {
                merged.push(prior.clone());
                changed.push(prior.clone());
            }
        }
    }
    (merged, changed)
}

/// Age a single task in place: still-pending past the threshold becomes
/// "overdue". Shared by `task_status` (one id) and `tasks_from` (a whole
/// list), which used to duplicate this check inline.
///
/// "overdue" is deliberately not terminal. The agent is still running and its
/// result is still accepted, so this only marks the task as slow.
/// What to append to a roster line for a pane's oldest open task.
///
/// Past the overdue threshold the wording changes deliberately. "busy 45m" and
/// "busy 45m, OVERDUE, may be stuck" are the same fact, but only the second
/// tells a conductor to stop waiting and consider another target. A pane that
/// took a task and went silent was previously indistinguishable from an idle
/// one, and got picked again.
/// Every id queued for `pane`, oldest first. `ts_ms` is untouched while a
/// task sits queued (see `drain_pane`, which resets it only on delivery), so
/// it doubles as the position in line.
fn queued_ids_for(tasks: &[Task], pane: &str) -> Vec<String> {
    let mut queued: Vec<&Task> = tasks
        .iter()
        .filter(|t| t.target == pane && t.status == STATUS_QUEUED)
        .collect();
    queued.sort_by_key(|t| t.ts_ms);
    queued.into_iter().map(|t| t.id.clone()).collect()
}

/// Whichever task makes `pane` occupied right now: its own open work
/// (`pending`, `overdue`, `rework`, or `blocked`), or the `in_review` task it
/// is reviewing. `excluding` skips one id, so a task cannot be judged
/// occupied by itself the moment its own status is what would occupy the
/// pane (see `drain_pane` and `Shared::reassign_task`, which both check
/// occupancy of a pane a task is *about* to notify or move to).
fn occupying_task<'a>(tasks: &'a [Task], pane: &str, excluding: &str) -> Option<&'a Task> {
    tasks
        .iter()
        .find(|t| t.id != excluding && occupies_pane(t, pane))
}

/// Whether one task holds `pane`: its target running it, or its reviewer owing
/// a verdict on it. Extracted verbatim from `occupying_task` so
/// `next_delivery_for` can apply the same rule without restating it.
fn occupies_pane(t: &Task, pane: &str) -> bool {
    (t.target == pane
        && matches!(
            t.status.as_str(),
            "pending" | "overdue" | "rework" | STATUS_BLOCKED
        ))
        || (t.reviewer == pane && t.status == "in_review" && !review_assignment_interrupted(t))
}

fn is_occupied(tasks: &[Task], pane: &str) -> bool {
    occupying_task(tasks, pane, "").is_some()
}

/// The id of the task a fresh dispatch to `target` would be queued behind:
/// the last task already in its queue, or whatever currently occupies the
/// pane when the queue is still empty. `None` means the pane is free.
fn queue_predecessor(tasks: &[Task], target: &str) -> Option<String> {
    queued_ids_for(tasks, target)
        .last()
        .cloned()
        .or_else(|| occupying_task(tasks, target, "").map(|t| t.id.clone()))
}

/// The refusal for a dispatch that would push `target`'s queue past
/// `QUEUE_CAP`, or `None` to proceed. Pure over the ids already queued, for
/// the same reason `dispatch_precheck` is pure: testable without a live
/// `Shared`, and free to run before a slot is taken and before any task
/// is recorded, since refusing here costs nothing, same as any other
/// refused dispatch.
fn queue_cap_refusal(queued_ids: &[String]) -> Option<String> {
    if queued_ids.len() < QUEUE_CAP {
        return None;
    }
    Some(format!(
        "target's queue is full ({QUEUE_CAP} already queued: {}). cancel_task one of \
         those first, or wait for the pane to catch up.",
        queued_ids.join(", ")
    ))
}

/// What `pane`'s terminal should receive next, if it is free to receive
/// anything: an undelivered review request or rework notice ahead of a
/// freshly queued dispatch, since that work already exists and someone is
/// waiting on it, while a queued dispatch is new work that can wait one more
/// turn. `None` when the pane is occupied or has nothing pending. Pure over
/// the task list, so the ordering rule is testable without a live `Shared`
/// or `drain_pane`'s PTY write.
fn next_delivery_for<'a>(tasks: &'a [Task], pane: &str) -> Option<&'a Task> {
    // A rework task occupies its target and an in_review task occupies its
    // reviewer (see `occupying_task`), but that is exactly the task whose
    // notice this function exists to deliver: it must not disqualify
    // itself. Pick the candidate first, then check for occupancy by
    // anything else.
    let notice = tasks.iter().find(|t| undelivered_notice_for(t, pane));
    let candidate = notice.or_else(|| {
        queued_ids_for(tasks, pane)
            .first()
            .and_then(|id| tasks.iter().find(|t| &t.id == id))
    })?;
    // Excluding only the candidate was not enough. A second unseen notice for
    // the same pane satisfies `occupies_pane`, so each of two undelivered
    // notices cited the other as occupancy and neither was ever selected.
    // Nothing was sent, so nothing was marked delivered, and every later drain
    // repeated the same choice: a pane could hold two review requests it had
    // never been told about, permanently. A notice the agent has not received
    // is not work the pane is engaged in, so it cannot be what blocks another.
    // Only unseen notices are discounted; a live task still blocks.
    if tasks
        .iter()
        .any(|t| t.id != candidate.id && occupies_pane(t, pane) && !undelivered_notice_for(t, pane))
    {
        return None;
    }
    Some(candidate)
}

/// A notice this pane owes but has not been shown: a review request where it is
/// the reviewer, or a rework notice where it is the target. Shared by
/// `next_delivery_for`'s candidate search and its occupancy test so the two can
/// never disagree about what counts as unseen.
fn undelivered_notice_for(t: &Task, pane: &str) -> bool {
    !t.notice_delivered
        && !review_assignment_interrupted(t)
        && ((t.status == "rework" && t.target == pane)
            || (t.status == "in_review" && t.reviewer == pane))
}

/// Who holds an open task, and for how long: a session name paired with the
/// task's age. Named so `attribute_open_tasks`'s signature reads, rather than
/// repeating the pair inline twice.
type AgeBySession = Vec<(String, u64)>;

/// Who each open task counts against for the roster's busy/reviewing labels,
/// and for how long. Pure over a task list, so the attribution rule is
/// testable without a live `Shared` or a running pane.
///
/// Attribution differs by status: an `in_review` task is waiting on its
/// reviewer, not its target, who already submitted and is free to take more
/// work. Counting it against the target is the bug that left a pane reading
/// `[busy, OVERDUE]` forever after it had finished and handed the result off.
/// Every other open status still names the target, who is the one actually
/// holding the work.
///
/// `queued` is excluded from both buckets: nothing is running yet for it to
/// be slow at, so folding it into "busy" would misreport a fresh queue
/// entry's age as how long the pane has been working. `roster_lines` reports
/// queue depth separately, as a count rather than an age.
fn attribute_open_tasks(tasks: &[Task], now_ms: u64) -> (AgeBySession, AgeBySession) {
    let mut busy = Vec::new();
    let mut reviewing = Vec::new();
    for t in tasks
        .iter()
        .filter(|t| is_open(&t.status) && t.status != STATUS_QUEUED)
    {
        let age_ms = now_ms.saturating_sub(t.ts_ms);
        if t.status == "in_review" {
            if !review_assignment_interrupted(t) {
                reviewing.push((t.reviewer.clone(), age_ms));
            }
        } else {
            busy.push((t.target.clone(), age_ms));
        }
    }
    (busy, reviewing)
}

fn busy_label(oldest_open_ms: Option<u64>) -> String {
    match oldest_open_ms {
        None => String::new(),
        Some(ms) if ms > TASK_OVERDUE_MS => {
            format!(" [busy {}, OVERDUE, may be stuck]", human_ms(ms))
        }
        Some(ms) => format!(" [busy {}]", human_ms(ms)),
    }
}

/// What to append to a roster line for the oldest `in_review` task a pane is
/// reviewing. A separate label from `busy_label`, not a shared one with
/// different wording, because the two describe different roles: a pane can be
/// both a target holding its own work and a reviewer holding someone else's,
/// and a conductor needs to be able to tell which is which at a glance.
fn reviewing_label(oldest_review_ms: Option<u64>) -> String {
    match oldest_review_ms {
        None => String::new(),
        Some(ms) => format!(" [reviewing {}]", human_ms(ms)),
    }
}

/// Fold a queue-depth note into an existing bracketed label (", N queued"
/// before its closing `]`), or give it its own bracket when there is no
/// other label to fold into. `depth` of 0 leaves `label` untouched. Used to
/// turn "[busy 4m]" into "[busy 4m, 2 queued]" rather than adding a second,
/// separate bracket, which reads as two unrelated facts instead of one.
fn append_queued(label: String, depth: usize) -> String {
    if depth == 0 {
        return label;
    }
    let note = format!("{depth} queued");
    if label.is_empty() {
        return format!(" [{note}]");
    }
    let mut label = label;
    label.truncate(label.len() - 1); // drop the trailing ']'
    label.push_str(&format!(", {note}]"));
    label
}

/// A duration a human reads at a glance. Roster lines are scanned, not parsed.
fn human_ms(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m");
    }
    format!("{}h{:02}m", mins / 60, mins % 60)
}

fn age(t: &mut Task, now: u64) {
    // A quiet-window reservation has not started running. Aging it to overdue
    // would remove it from the worker's pending candidates and strand it.
    if t.mode == "headless" && t.cli_session.is_empty() {
        return;
    }
    if t.status == "pending" && now.saturating_sub(t.ts_ms) > TASK_OVERDUE_MS {
        t.status = "overdue".to_string();
    }
}

/// Flip every open task whose *actor* is gone to `abandoned`, and flag (or
/// clear) `reviewer_gone` on an `in_review`/`rework` task whose reviewer is
/// not live. Returns every task that changed, so the caller can persist and
/// announce them.
///
/// Pure over a task list and a roster, with no lock, no clock and no I/O, so
/// the transition can be tested directly. `live` is the set of panes whose
/// child process is still running, from `SessionManager::liveness`.
///
/// The rule is deliberately narrow. Only `is_open` tasks are touched, so a
/// finished or cancelled task is never rewritten by a pane closing later. And
/// only a target that is genuinely absent counts: a pane that is merely slow is
/// still in `live`, and slowness is what `overdue` is for.
///
/// This is the fix for the failure that made "overdue" permanent. Before it, a
/// task whose agent had died sat open forever, and the conductor could not tell
/// that from an agent still thinking. The absence of a result meant both, so it
/// meant nothing.
///
/// `in_review` is a second fix for a related bug: this used to check the
/// *target*'s liveness for every open status, including `in_review`, even
/// though the target has already submitted and is no longer the actor: the
/// reviewer is. That meant a target closing its pane after a clean submission
/// could erase a result the reviewer had not even looked at yet, while a task
/// stuck on a reviewer that no longer existed (the actual failure, see
/// BACKLOG.md) went completely undetected: the target was still live, so
/// nothing ever flagged it. `in_review` is therefore never abandoned by this
/// sweep, whatever the target is doing; a dead reviewer is surfaced instead,
/// because reassigning the reviewer is all it takes to recover, and abandoning
/// a result nobody asked to discard would be worse than leaving it stuck.
/// `rework` keeps the target-liveness check, because rework hands the
/// reviewer's findings back to the target to act on, so the target is the
/// actor again there.
fn abandon_lost(tasks: &mut [Task], live: &[String], now_ms: u64) -> Vec<Task> {
    let mut changed = Vec::new();
    for t in tasks.iter_mut() {
        if !is_open(&t.status) {
            continue;
        }

        // Tracks whether this task needs a record appended, so a rework task
        // that both flips reviewer_gone and then gets abandoned in the same
        // sweep (dead reviewer, dead target) appends once with its final
        // state, not once per check that touched it.
        let mut touched = false;

        if matches!(t.status.as_str(), "in_review" | "rework") {
            // An empty reviewer means review was waived, so there is no
            // reviewer to be gone; that combination should not occur for
            // these statuses in practice (see `finish_pending` and
            // `choose_reviewer`), but treating it as "not gone" is the safe
            // reading if it ever does.
            let reviewer_gone = review_assignment_interrupted(t)
                || (!t.reviewer.is_empty() && !live.iter().any(|id| id == &t.reviewer));
            if t.reviewer_gone != reviewer_gone {
                t.reviewer_gone = reviewer_gone;
                touched = true;
            }
            if t.status == "in_review" {
                if touched {
                    changed.push(t.clone());
                }
                continue;
            }
            // rework still falls through to the target-liveness check below:
            // the reviewer flag above is informational, not a substitute for
            // settling a rework task whose implementer is actually gone.
        }

        if live.iter().any(|id| id == &t.target) {
            if touched {
                changed.push(t.clone());
            }
            continue;
        }
        t.status = if t.mode == "headless" {
            "cancelled"
        } else {
            STATUS_ABANDONED
        }
        .to_string();
        // Terminal, so it takes a finish time like any other terminal state.
        // Without one the UI cannot tell an abandonment that just happened from
        // one already in the store at startup, and announces the whole history.
        t.done_ms = Some(now_ms);
        // A terminal task is not waiting on anyone, reviewer included: the
        // flag means something only for an open task.
        t.reviewer_gone = false;
        // The result field is where a conductor looks for what happened, and it
        // is empty precisely because nobody reported. Say so there rather than
        // leaving a blank that reads like a result of no content.
        if t.result.is_empty() {
            t.result = format!(
                "{}: session '{}' is no longer running, so this task can \
                 never report a result. Re-dispatch it to a live pane if the work \
                 is still wanted.",
                if t.mode == "headless" {
                    "Cancelled"
                } else {
                    "Abandoned"
                },
                t.target
            );
        }
        changed.push(t.clone());
    }
    changed
}

/// Record a question from a working agent and block its task on the answer.
///
/// Pure over a task list so the policy is testable without a live `Shared`.
/// Only the task's own target may ask, for the same reason only the target may
/// complete: a bystander posing questions against someone else's task would let
/// any pane spend the conductor's attention.
fn ask_pending(
    tasks: &mut [Task],
    caller: &str,
    id: &str,
    question: &str,
    now_ms: u64,
) -> Result<(), AskError> {
    match tasks.iter_mut().find(|t| t.id == id) {
        None => Err(AskError::Access(TaskAccessError::NotFound)),
        Some(t) if t.target != caller => Err(AskError::Access(TaskAccessError::Forbidden)),
        // Asking about work that is over is not a question, it is a leak. The
        // agent should have finished, and answering would imply the task is
        // live again when nothing will act on the answer.
        Some(t) if !is_open(&t.status) => Err(AskError::Access(TaskAccessError::NotPending)),
        Some(t) if t.status == STATUS_BLOCKED => Err(AskError::AlreadyAsking),
        Some(t) if t.exchanges.len() >= MAX_QUESTIONS_PER_TASK => Err(AskError::TooMany),
        Some(t) => {
            t.exchanges.push(Exchange {
                question: question.to_string(),
                answer: String::new(),
                asked_ms: now_ms,
            });
            t.status = STATUS_BLOCKED.to_string();
            Ok(())
        }
    }
}

/// Answer the open question on a task and set it working again.
///
/// Returns the question that was answered, so the conductor can be told what it
/// just resolved rather than only that something was resolved.
fn answer_pending(
    tasks: &mut [Task],
    caller: &str,
    conductor: Option<&str>,
    id: &str,
    answer: &str,
) -> Result<String, AskError> {
    // Only the conductor answers. The whole point is that questions stop going
    // to whoever happens to be nearest.
    if conductor != Some(caller) {
        return Err(AskError::Access(TaskAccessError::Forbidden));
    }
    match tasks.iter_mut().find(|t| t.id == id) {
        None => Err(AskError::Access(TaskAccessError::NotFound)),
        Some(t) if t.status != STATUS_BLOCKED => Err(AskError::NotAsking),
        Some(t) => match t.exchanges.iter_mut().rev().find(|e| e.answer.is_empty()) {
            None => Err(AskError::NotAsking),
            Some(open) => {
                open.answer = answer.to_string();
                let question = open.question.clone();
                // Back to pending, not overdue: the clock that matters for
                // "is this slow" is dispatch time, and `age` recomputes that on
                // the next read anyway.
                t.status = "pending".to_string();
                Ok(question)
            }
        },
    }
}

/// The open question on a task, if it has one.
fn open_question(t: &Task) -> Option<&Exchange> {
    t.exchanges.iter().rev().find(|e| e.answer.is_empty())
}

/// Whether `ask_conductor`'s wait loop should release the agent because its
/// task left `blocked` for some other reason (`cancel_task` is the common
/// case). Pure over the task's current status so the loop's early-return is
/// testable without a live handler. Without this, `answer_question` refuses
/// once the task is no longer blocked, and the agent would otherwise wait
/// out the full timeout for an answer that can never come.
fn blocked_wait_should_release(status: &str) -> bool {
    status != STATUS_BLOCKED
}

/// Why an ask or an answer was refused. Wraps `TaskAccessError` rather than
/// extending it, because the existing variants already carry meanings that
/// `complete_task` and `review_task` depend on.
#[derive(Debug, PartialEq)]
enum AskError {
    Access(TaskAccessError),
    /// A second question while the first is still open. Asking blocks, so this
    /// means the agent did not wait, and answering both would be ambiguous.
    AlreadyAsking,
    /// Answering a task that has no open question.
    NotAsking,
    /// The per-task ceiling. A pane in a question loop is bounded here.
    TooMany,
}

/// So `ask_task_question` can route through `mutate_task_and_journal`,
/// which needs to turn "the task this id names is gone" into whatever
/// error type the caller's mutator returns.
impl From<TaskAccessError> for AskError {
    fn from(e: TaskAccessError) -> Self {
        AskError::Access(e)
    }
}

/// States a dispatched agent may still report a result from.
///
/// "overdue" belongs here and its absence was a real bug: a task that aged out
/// could never be completed, so an agent that did the whole job came back to
/// report and was refused, and the work was discarded. Nothing ever cancelled
/// that agent, so the wall clock alone decided the result was worthless.
fn accepts_result(status: &str) -> bool {
    // "rework" is here because a rejected review has to be answerable. Without
    // it the implementer is told what is wrong and given no way to say it is
    // fixed, so the review round trip dead-ends on its first rejection.
    // "blocked" is here because an agent whose question timed out, or that
    // worked out the answer for itself while waiting, must be able to report
    // what it did. Refusing would discard finished work over an unanswered
    // question, which is the same mistake the overdue bug made.
    matches!(status, "pending" | "overdue" | "rework" | STATUS_BLOCKED)
}

/// The core of `finish_task`: flip a task to "done" if it is still awaiting a
/// result. Pure over a task list, with no lock or emit, so the state
/// transition can be tested directly.
#[derive(Debug, PartialEq)]
enum TaskAccessError {
    NotFound,
    Forbidden,
    NotPending,
}

fn finish_pending(
    tasks: &mut [Task],
    caller: &str,
    id: &str,
    result: &str,
    now_ms: u64,
) -> Result<(), TaskAccessError> {
    match tasks.iter_mut().find(|t| t.id == id) {
        Some(t) if t.target != caller => Err(TaskAccessError::Forbidden),
        // Genuinely terminal states still refuse: a cancelled task should not
        // resurrect, and a completed one should not be silently rewritten.
        Some(t) if !accepts_result(&t.status) => Err(TaskAccessError::NotPending),
        Some(t) => {
            t.result = result.to_string();
            // The gate. Work with a named reviewer is not finished when the
            // agent that did it says so, which was the previous contract and
            // the reason "done" meant "self-certified".
            t.status = if t.reviewer.is_empty() {
                "done".to_string()
            } else {
                "in_review".to_string()
            };
            // Only the ungated path finished here. Work that went to a reviewer
            // finishes when they sign off, so stamping it now would date it to
            // the submission instead.
            if is_terminal(&t.status) {
                t.done_ms = Some(now_ms);
                t.reviewer_gone = false;
            }
            // Reviewed work now owes its reviewer a notice; `Shared::finish_task`
            // drains the reviewer's pane afterwards to try delivering it.
            if t.status == "in_review" {
                t.notice_delivered = false;
            }
            Ok(())
        }
        None => Err(TaskAccessError::NotFound),
    }
}

/// Sign off on a task, or send it back. The other half of the gate.
///
/// Separate from `finish_pending` because the callers are different sessions
/// with different rights: the target may submit work, and only the named
/// reviewer may decide whether it counts.
fn review_pending(
    tasks: &mut [Task],
    caller: &str,
    id: &str,
    approved: bool,
    findings: &str,
    now_ms: u64,
) -> Result<(), TaskAccessError> {
    match tasks.iter_mut().find(|t| t.id == id) {
        // Only the named reviewer. Not the implementer, who would be
        // self-certifying by another route, and not a bystander.
        Some(t) if t.reviewer != caller => Err(TaskAccessError::Forbidden),
        Some(t) if t.status != "in_review" || review_assignment_interrupted(t) => {
            Err(TaskAccessError::NotPending)
        }
        Some(t) => {
            t.findings = findings.to_string();
            // Rejection returns it to the implementer rather than killing it.
            // The result stays: the reviewer is judging a specific submission
            // and discarding it would lose what they were judging.
            t.status = if approved { "done" } else { "rework" }.to_string();
            // Sign-off is where reviewed work actually finishes. A rejection
            // sends it back to "rework", which is live again, so it keeps its
            // empty finish time.
            if is_terminal(&t.status) {
                t.done_ms = Some(now_ms);
                t.reviewer_gone = false;
            }
            // A rejection now owes its target a rework notice;
            // `Shared::review_task` drains the target's pane afterwards to
            // try delivering it.
            if t.status == "rework" {
                t.notice_delivered = false;
            }
            Ok(())
        }
        None => Err(TaskAccessError::NotFound),
    }
}

/// What a conductor passes as `reviewer` to skip review deliberately.
///
/// A word rather than an empty string, because the two must not be the same
/// thing. Omitting the field is a conductor that did not think about review;
/// this is one that did and decided against it.
pub const REVIEW_WAIVED: &str = "none";

/// Who reviews this task: the empty string when nobody does.
///
/// **Omitting a reviewer requests one rather than skipping one.** That default
/// is the entire enforcement mechanism. An opt-in gate is skipped by the
/// conductor who forgets, which is precisely the failure being fixed, so
/// forgetting has to produce a review rather than the absence of one.
///
/// A third party is preferred over the dispatcher, on the grounds that whoever
/// wrote the brief is the reader least likely to notice it was misread. The
/// dispatcher is still a fine reviewer, and is the intended case for a
/// conductor checking work from a different model.
///
/// An unnamed reviewer also prefers a session whose CLI *kind* differs from
/// the target's, before falling back to any other live session. This is
/// `CONTRIBUTING.md`'s "Review before you commit" rule ("route to a
/// **different-model** reviewer") applied automatically: before this, a
/// conductor that omitted `reviewer` could get the target's own kind back,
/// which enforces the review gate without enforcing the reason it exists.
/// Naming a reviewer explicitly still bypasses this preference entirely,
/// same as it already bypasses the third-party-over-dispatcher tie-break:
/// an explicit choice is the conductor doing the job this defaults for.
fn choose_reviewer(
    requested: &str,
    from: &str,
    target: &str,
    live: &[String],
    sessions: &[AgentSession],
) -> Result<String, String> {
    if requested == REVIEW_WAIVED {
        return Ok(String::new());
    }

    if !requested.is_empty() {
        if requested == target {
            return Err(format!(
                "'{requested}' cannot review its own work. Name a different session, \
                 or pass reviewer '{REVIEW_WAIVED}' to skip review for this task."
            ));
        }
        if !live.iter().any(|s| s == requested) {
            return Err(format!(
                "no live session '{requested}' to review this. Call list_sessions for \
                 valid reviewers."
            ));
        }
        return Ok(requested.to_string());
    }

    // The existing third-party-over-dispatcher tie-break, applied first to
    // whichever candidates share the preference (a different kind than the
    // target), then, if that group is empty, to every live candidate. Kept
    // as one closure so the tie-break itself is written once rather than
    // twice.
    let pick = |candidates: &[String]| -> Option<String> {
        let third_party = candidates.iter().find(|s| *s != target && *s != from);
        let dispatcher = candidates.iter().find(|s| *s != target && *s == from);
        third_party.or(dispatcher).cloned()
    };

    let kind_of = |name: &str| -> &str {
        sessions
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.kind.as_str())
            .unwrap_or("")
    };
    // An empty kind means "unidentified", not "different". Treating it as a
    // real kind would make an unidentified session look preferable to a
    // same-kind one that has actually announced itself, which is backwards:
    // there is no evidence it differs at all.
    let target_kind = kind_of(target);
    let different_kind: Vec<String> = live
        .iter()
        .filter(|s| !target_kind.is_empty() && !kind_of(s).is_empty() && kind_of(s) != target_kind)
        .cloned()
        .collect();

    match pick(&different_kind).or_else(|| pick(live)) {
        Some(reviewer) => Ok(reviewer),
        // A workspace with nobody else in it. Refusing the dispatch would make
        // a solo pane unusable, so this waives and the caller says so out loud.
        None => Ok(String::new()),
    }
}

/// A single-id `get_task_result` lookup, open to the task's dispatcher,
/// target, and reviewer. The no-id listing (`tasks_from`) stays
/// dispatcher-only; this only widens who may read one task by its full id,
/// which Phase 2 needs so a review request or rework notice can point its
/// reader at `get_task_result` and have the call actually work.
fn task_for_reader<'a>(
    tasks: &'a mut [Task],
    caller: &str,
    id: &str,
) -> Result<&'a mut Task, TaskAccessError> {
    let task = tasks
        .iter_mut()
        .find(|task| task.id == id)
        .ok_or(TaskAccessError::NotFound)?;
    if task.from != caller && task.target != caller && task.reviewer != caller {
        return Err(TaskAccessError::Forbidden);
    }
    Ok(task)
}

/// Add a note to a task's result without losing what was already there. Used
/// by both `cancel_pending` and `reassign_pending`, whose refusals must never
/// look like the erasure of a real result: submitted work is exactly what a
/// conductor is trying to recover when it reaches for either tool.
fn append_note(t: &mut Task, note: &str) {
    t.result = if t.result.is_empty() {
        note.to_string()
    } else {
        format!("{}\n\n{note}", t.result)
    };
}

/// What happened to one id passed to `cancel_pending`.
#[derive(Debug, PartialEq)]
enum CancelOutcome {
    Cancelled,
    /// Already done, error, cancelled, or abandoned. Not a refusal: asking to
    /// cancel work that already finished is a stale request, not a mistake,
    /// and the 38-stale-task diagnosis this tool exists to clear out is
    /// exactly the situation where a conductor does not know which is which.
    AlreadyTerminal,
    NotFound,
}

/// Cancel one task if it is still open (pending, overdue, in_review, rework,
/// or blocked), recording why. Pure over a task list, so the transition is
/// testable without a live `Shared`.
///
/// Conductor-only enforcement lives in the `cancel_task` tool, the same way
/// it does for `dispatch`: this function has no notion of who may call it,
/// only of what cancelling means once the caller is already authorized.
fn cancel_pending(tasks: &mut [Task], id: &str, reason: &str, now_ms: u64) -> CancelOutcome {
    let Some(t) = tasks.iter_mut().find(|t| t.id == id) else {
        return CancelOutcome::NotFound;
    };
    if !is_open(&t.status) {
        return CancelOutcome::AlreadyTerminal;
    }
    let reason = reason.trim();
    append_note(
        t,
        &if reason.is_empty() {
            "Cancelled by the conductor.".to_string()
        } else {
            format!("Cancelled by the conductor: {reason}")
        },
    );
    t.status = "cancelled".to_string();
    t.done_ms = Some(now_ms);
    // Terminal, so nobody is waiting on a reviewer any more; the flag would
    // otherwise show "cancelled, reviewer gone" forever.
    t.reviewer_gone = false;
    CancelOutcome::Cancelled
}

/// What a successful `reassign_task` did with the brief or review notice.
#[derive(Debug, PartialEq)]
enum Delivery {
    /// Nothing reached a terminal here: queued, overtaken, or the write failed.
    None,
    /// Handed to the normal delivery path, which presses Enter.
    Submitted,
    /// Put in the pane's input for a person to submit.
    Pasted,
}

/// Why a reassignment was refused.
#[derive(Debug, PartialEq)]
enum ReassignError {
    Oversized(String),
    HeadlessRetarget,
    NotFound,
    /// `target` was given but the task is not pending or overdue, so there is
    /// nothing to redeliver.
    NotOpenForRetarget,
    /// `reviewer` was given but the task is not in_review or rework, so there
    /// is no reviewer to replace.
    NotOpenForReview,
    /// Neither field was given, or both were. A task's status decides which
    /// one field it accepts; naming both invites changing a status the caller
    /// did not ask for, and naming neither leaves nothing to do.
    AmbiguousChange,
    SameTarget,
    /// Same-target redelivery on a pane that is not Codex.
    RedeliveryUnsupported,
    /// Same-target redelivery while other work holds the pane.
    RedeliveryBusy,
    SameReviewer,
    /// `target` would revive an abandoned task while `MAX_IN_FLIGHT` tasks
    /// are already queued or running; carries that count. Retargeting a task
    /// that is still open moves a slot it already holds, so only a revival
    /// is refused.
    CapacityFull(usize),
    /// The named reviewer is also the target: the same self-certification
    /// `choose_reviewer` already refuses at dispatch time.
    ReviewerIsTarget,
    NotLive(String),
    /// `target` was given while dispatch is halted (Stop). Retargeting types
    /// a brief into a terminal the same way dispatch does, so it is gated
    /// the same way.
    Halted,
    /// The named target is also the task's current reviewer: retargeting
    /// there would let the reviewer submit and then sign off on its own
    /// work, the same self-certification `ReviewerIsTarget` already refuses
    /// from the other direction.
    TargetIsReviewer,
}

/// Whether naming `target` asks for this task's brief to be pasted into the
/// pane that already holds it, for a delivery that pane never read (#148).
/// Only the conductor asks for it; nothing retries on its own. A queued task
/// has not been typed yet, an abandoned one has no process left to read it,
/// and an interrupted assignment has its own recovery.
fn is_redelivery(t: &Task, target: &str) -> bool {
    target == t.target
        && matches!(t.status.as_str(), "pending" | "overdue")
        && t.recovery_reason.is_empty()
}

/// Retarget a pending, overdue, abandoned, or queued task, or hand an
/// in_review/rework task to a new reviewer. Exactly one of `new_target` /
/// `new_reviewer` may be set, because which field a task accepts depends on
/// its status.
///
/// Pure over the task list and the live roster, so the branching is testable
/// without a live `Shared`. Redelivering the brief to a new target happens in
/// `Shared::reassign_task`, which is the only place that can reach the
/// engine; this function only decides whether the change is allowed and
/// leaves the task ready for it.
fn reassign_pending(
    tasks: &mut [Task],
    id: &str,
    caller: &str,
    new_target: Option<&str>,
    new_reviewer: Option<&str>,
    live: &[String],
    now_ms: u64,
) -> Result<Task, ReassignError> {
    let (new_target, new_reviewer) = match (new_target, new_reviewer) {
        (Some(target), None) if !target.is_empty() => (Some(target), None),
        (None, Some(reviewer)) if !reviewer.is_empty() => (None, Some(reviewer)),
        _ => return Err(ReassignError::AmbiguousChange),
    };

    // Read before the mutable borrow below, and used only to decide whether
    // reviving an abandoned task would add a task past `MAX_IN_FLIGHT`.
    let in_flight = in_flight_count(tasks);
    let t = tasks
        .iter_mut()
        .find(|t| t.id == id)
        .ok_or(ReassignError::NotFound)?;

    if let Some(target) = new_target {
        if !matches!(
            t.status.as_str(),
            "pending" | "overdue" | STATUS_ABANDONED | STATUS_QUEUED
        ) {
            return Err(ReassignError::NotOpenForRetarget);
        }
        let redelivery = is_redelivery(t, target);
        if target == t.target && !redelivery && t.recovery_reason.is_empty() {
            return Err(ReassignError::SameTarget);
        }
        if target == t.reviewer {
            return Err(ReassignError::TargetIsReviewer);
        }
        if !live.iter().any(|s| s == target) {
            return Err(ReassignError::NotLive(target.to_string()));
        }
        if t.status == STATUS_ABANDONED && in_flight >= MAX_IN_FLIGHT {
            return Err(ReassignError::CapacityFull(in_flight));
        }
        let note = if redelivery {
            format!("[redelivered by conductor to {target}]")
        } else {
            format!("[reassigned by conductor: target {} -> {target}]", t.target)
        };
        append_note(t, &note);
        if caller != t.from {
            append_note(
                t,
                &format!(
                    "[reassigned by conductor: dispatcher {} -> {caller}]",
                    t.from
                ),
            );
            t.from = caller.to_string();
        }
        t.target = target.to_string();
        t.recovery_reason.clear();
        // Fresh delivery, fresh clock: the old dispatch time would otherwise
        // read as though the new target had already been sitting on it.
        t.status = "pending".to_string();
        t.ts_ms = now_ms;
        // A non-terminal status must not carry a finish stamp; an abandoned
        // task being revived needs this cleared same as any other reopen.
        t.done_ms = None;
        return Ok(t.clone());
    }

    let reviewer = new_reviewer.expect("checked above: exactly one of the two is Some");
    if !matches!(t.status.as_str(), "in_review" | "rework") {
        return Err(ReassignError::NotOpenForReview);
    }
    if reviewer == t.reviewer && !review_assignment_interrupted(t) {
        return Err(ReassignError::SameReviewer);
    }
    if reviewer == t.target {
        return Err(ReassignError::ReviewerIsTarget);
    }
    if !live.iter().any(|s| s == reviewer) {
        return Err(ReassignError::NotLive(reviewer.to_string()));
    }
    let previous = if t.reviewer.is_empty() {
        "(none)".to_string()
    } else {
        t.reviewer.clone()
    };
    append_note(
        t,
        &format!("[reassigned by conductor: reviewer {previous} -> {reviewer}]"),
    );
    if review_assignment_interrupted(t) {
        t.notice_delivered = false;
    }
    t.reviewer = reviewer.to_string();
    t.recovery_reason.clear();
    // The reviewer named here was just checked live, by the call above.
    t.reviewer_gone = false;
    Ok(t.clone())
}

/// Flip a task from `pending` back to `queued`, but only if it is still
/// exactly what `Shared::reassign_task` just delivered: `pending`, and
/// still aimed at `expected_target`. `None` for anything else, including
/// an id that no longer exists, and leaves `tasks` untouched: something
/// else (a cancel, a Stop) already decided this task's fate first, and
/// this must not overwrite that decision, which is the bug this guards.
/// See `Shared::reassign_task`'s occupied branch, the only caller.
///
/// Pure so the condition is testable directly: `reassign_task` itself
/// needs a live new target, which `shared_for_test`'s engine can never
/// report (see `reassign_pending_refuses_a_target_that_is_not_live`), so
/// this is the only way this specific fix is exercised here.
fn requeue_if_still_pending<'a>(
    tasks: &'a mut [Task],
    id: &str,
    expected_target: &str,
) -> Option<&'a Task> {
    let t = tasks.iter_mut().find(|t| t.id == id)?;
    if t.status == "pending" && t.target == expected_target {
        t.status = STATUS_QUEUED.to_string();
        Some(t)
    } else {
        None
    }
}

fn validate_path_component(label: &str, value: &str) -> Result<(), String> {
    let safe = !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if safe {
        Ok(())
    } else {
        Err(format!(
            "invalid {label}: use only ASCII letters, digits, '-' and '_'"
        ))
    }
}

/// Mark delivery failure only while the task is still pending. Completion or
/// cancellation that wins the race remains authoritative.
fn mark_pending_error(tasks: &mut [Task], id: &str, now_ms: u64) -> bool {
    match tasks
        .iter_mut()
        .find(|t| t.id == id && t.status == "pending")
    {
        Some(t) => {
            t.status = "error".to_string();
            t.done_ms = Some(now_ms);
            true
        }
        None => false,
    }
}

/// The status shown to an agent, with a dead reviewer folded in so it cannot
/// be rendered without it. Shared by `render_task` and `render_task_summary`
/// so the full view and the abbreviated one never disagree about it.
fn status_tag(t: &Task) -> String {
    if review_assignment_interrupted(t) {
        format!("{}, review assignment interrupted", t.status)
    } else if t.reviewer_gone {
        format!("{}, reviewer gone", t.status)
    } else {
        t.status.clone()
    }
}

/// One task rendered for an agent. Kept in one place so a single-id lookup and
/// the collect-everything listing never drift apart.
fn render_execution(t: &Task) -> String {
    let mut text = format!("mode: {}", t.mode);
    if let Some(code) = t.exit_code {
        text.push_str(&format!(", exit code: {code}"));
    }
    if !t.cli_session.is_empty() {
        text.push_str(&format!(", cli_session: {}", t.cli_session));
    }
    if let Some(budget) = t.budget_usd {
        text.push_str(&format!(", budget: ${budget:.2}"));
    }
    if let Some(usage) = &t.usage {
        text.push_str(&format!(
            ", usage: {}",
            serde_json::to_string(usage).unwrap()
        ));
    }
    text
}

fn render_task(t: &Task) -> String {
    // Who signed off is part of the answer, not a footnote. A conductor
    // reading "done" needs to know whether that means reviewed or waived,
    // because the two carry very different confidence.
    let sign_off = match (t.status.as_str(), t.reviewer.as_str()) {
        ("done", "") => " (no review was required)".to_string(),
        ("done", r) => format!(" (reviewed by {r})"),
        ("in_review", r) => format!(" (awaiting review by {r})"),
        ("rework", r) => format!(" (sent back by {r})"),
        _ => String::new(),
    };

    // Findings matter most on rejection and are still worth showing on
    // approval: an approval with caveats is not an unqualified one.
    let findings = if t.findings.is_empty() {
        String::new()
    } else {
        format!("\n--- review by {} ---\n{}", t.reviewer, t.findings)
    };

    // A blocked task is the one status where the reader is the one who has to
    // act, so the question goes in the line itself rather than behind another
    // call. A conductor that has to go looking for the question will not.
    let asked = match open_question(t) {
        Some(e) => format!(
            "\n--- waiting on conductor {} ---\n{}\nAnswer with answer_question(\"{}\", ...)",
            t.from, e.question, t.id
        ),
        None => String::new(),
    };

    // The other state where the reader is the one who has to act: nobody is
    // going to sign this off until the conductor does something about it.
    // Named explicitly rather than left to the status tag alone, because
    // "in_review, reviewer gone" reads as a fact and this is a call to act.
    let reviewer_gone = if review_assignment_interrupted(t) {
        format!("\n--- interrupted ---\n{}", t.recovery_reason)
    } else if t.reviewer_gone {
        format!(
            "\n--- reviewer gone ---\n'{}' is no longer live, so this cannot be signed off as \
             is. reassign_task to hand review to someone else, or review it yourself if that \
             makes sense here.",
            t.reviewer
        )
    } else {
        String::new()
    };

    let status = status_tag(t);
    let execution = render_execution(t);
    let recovery = if !t.recovery_reason.is_empty() && !review_assignment_interrupted(t) {
        format!("\n--- interrupted ---\n{}", t.recovery_reason)
    } else {
        String::new()
    };
    if t.result.is_empty() {
        format!(
            "[{status}]{sign_off} ({execution}) {} â†’ {}{findings}{asked}{reviewer_gone}{recovery}",
            t.target, t.task
        )
    } else {
        format!(
            "[{status}]{sign_off} ({execution}) {} â†’ {}\n{}{findings}{asked}{reviewer_gone}{recovery}",
            t.target, t.task, t.result
        )
    }
}

/// How much of the original brief to echo back in a multi-task listing.
const TASK_ECHO_CHARS: usize = 160;

/// Terminal tasks kept in the default listing, newest first.
const RECENT_FINISHED: usize = 10;

fn is_open(status: &str) -> bool {
    // "overdue" is explicitly still running, so it belongs with pending.
    // "in_review" and "rework" are open for a different reason: the work is
    // submitted but unsigned. Counting either as finished would hide exactly
    // the debt this gate exists to surface.
    // "blocked" is open in a third way: the agent is alive and waiting on an
    // answer, so the work is neither progressing nor finished. A conductor
    // collecting results needs to see the difference, because this is the one
    // open state where it is the conductor that has to act.
    // "queued" is open in a fourth way: recorded and real, but not yet typed
    // into any terminal, so it must survive `wait_for_tasks` and a listing
    // the same as any other unfinished task. `attribute_open_tasks`
    // deliberately excludes it from the "busy" bucket despite this, since
    // nothing is running yet for it to be slow at.
    matches!(
        status,
        "pending" | "overdue" | "in_review" | "rework" | STATUS_BLOCKED | STATUS_QUEUED
    )
}

fn truncate_chars(s: &str, limit: usize) -> String {
    let mut out: String = s.chars().take(limit).collect();
    if s.chars().nth(limit).is_some() {
        out.push_str("...");
    }
    out
}

/// Task ids however a conductor happened to separate them.
///
/// Commas, spaces, tabs and newlines all work, because a model asked for "the
/// ids" produces any of them and refusing the wrong separator turns a wait into
/// a syntax puzzle.
fn parse_task_ids(raw: &str) -> Vec<String> {
    raw.split([',', ' ', '\t', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// How long to wait: the caller's request, clamped.
///
/// Zero means "did not say" and takes the default rather than returning
/// instantly, because a wait that returns at once is a poll, and polling is the
/// thing this call exists to replace.
fn wait_timeout(requested_secs: u64) -> Duration {
    let secs = if requested_secs == 0 {
        WAIT_DEFAULT_SECS
    } else {
        requested_secs.min(WAIT_MAX_SECS)
    };
    Duration::from_secs(secs)
}

/// Which of the wanted ids are still running.
///
/// Anything `is_open` counts as still running, so a wait covers `in_review` and
/// `rework` too: work submitted but unsigned is not finished, and returning
/// then would hand the conductor a result the gate has not passed.
///
/// An id that matches no task is treated as finished rather than held open. A
/// task that vanished cannot complete, and waiting on it forever is the failure
/// this whole call exists to prevent. `abandoned` is not open, so a dead pane's
/// task ends the wait as soon as `reconcile_abandoned` settles it.
fn still_open(tasks: &[Task], wanted: &[String]) -> Vec<String> {
    wanted
        .iter()
        .filter(|id| tasks.iter().any(|t| &&t.id == id && is_open(&t.status)))
        .cloned()
        .collect()
}

/// One task in a listing.
///
/// Deliberately does NOT echo the whole brief. The conductor wrote it and
/// still has it; replaying every prompt back is what grew this response to
/// 111k characters over 39 tasks, past the tool response limit, so the
/// documented way to collect a fan-out failed exactly when a workspace had
/// been used enough to need it. The result is kept whole, because that is the
/// part the caller does not already have.
/// One summary line per task in `mine` whose id is in `open`, in `open`'s
/// order. Used by `wait_for_tasks`'s timeout message, which otherwise prints
/// bare ids and so never shows a `reviewer_gone` task for what it is: a task
/// that is not going to finish on its own.
fn render_open_task_summaries(mine: &[Task], open: &[String]) -> Vec<String> {
    open.iter()
        .filter_map(|id| mine.iter().find(|t| &t.id == id))
        .map(render_task_summary)
        .collect()
}

fn render_task_summary(t: &Task) -> String {
    let brief = format!(
        "{} ({})",
        truncate_chars(&t.task, TASK_ECHO_CHARS),
        render_execution(t)
    );
    if t.status == "done" {
        format!("[done] {} â†’ {}\n{}", t.target, brief, t.result)
    } else {
        format!("[{}] {} â†’ {}", status_tag(t), t.target, brief)
    }
}

/// The tasks a listing should show, and how many were held back.
///
/// Open tasks are never dropped: "what am I still waiting on" is the question
/// this tool exists to answer, and truncating that would be worse than the
/// size problem it fixes.
fn select_tasks(mine: Vec<Task>, include_all: bool, status: &str) -> (Vec<Task>, usize) {
    if !status.is_empty() {
        let filtered: Vec<Task> = mine.into_iter().filter(|t| t.status == status).collect();
        return (filtered, 0);
    }
    if include_all {
        return (mine, 0);
    }
    let total = mine.len();
    let (open, finished): (Vec<Task>, Vec<Task>) =
        mine.into_iter().partition(|t| is_open(&t.status));
    let kept_finished = finished.len().min(RECENT_FINISHED);
    let dropped = finished.len() - kept_finished;
    // Newest finished first, then re-joined after the open ones.
    let mut recent: Vec<Task> = finished;
    recent.sort_by_key(|t| std::cmp::Reverse(t.ts_ms));
    recent.truncate(kept_finished);
    let mut out = open;
    out.extend(recent);
    debug_assert!(out.len() + dropped == total);
    (out, dropped)
}

fn append_line(path: &PathBuf, s: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(s.as_bytes())
}

/// One agent's MCP handler. Shares the global store; holds its own declared identity.
#[derive(Clone)]
pub struct BrainHandler {
    shared: Arc<Shared>,
    identity: Arc<Mutex<Option<AgentSession>>>,
    /// Set when this handler serves ONE specific session on its own endpoint.
    /// Identity then comes from the connection: it can't be forgotten or
    /// spoofed, so the agent never has to declare a name.
    bound: Option<String>,
    // Used by the #[tool_handler]-generated code, which dead-code analysis can't see.
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
}

impl BrainHandler {
    pub fn new(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            identity: Arc::new(Mutex::new(None)),
            bound: None,
            tool_router: Self::tool_router(),
        }
    }

    /// A handler dedicated to one session, used by that session's own endpoint.
    pub fn bound_to(shared: Arc<Shared>, session: String) -> Self {
        Self {
            shared,
            identity: Arc::new(Mutex::new(None)),
            bound: Some(session),
            tool_router: Self::tool_router(),
        }
    }

    fn author(&self) -> String {
        let author = self.bound.clone().unwrap_or_else(|| {
            self.identity
                .lock()
                .unwrap()
                .as_ref()
                .map(|s| s.name.clone())
                .unwrap_or_else(|| "unknown".to_string())
        });
        self.shared.note_pane_contact(&author);
        author
    }

    /// The gate `dispatch`, `cancel_task`, and `reassign_task` all share:
    /// conductor-only, checked here rather than on `Shared`, because it is
    /// MCP-specific policy: `human_dispatch` (lib.rs) has no agent identity
    /// to check it against, since the human already decided who to promote.
    fn require_conductor(&self) -> Result<(), String> {
        let me = self.author();
        match self.shared.conductor() {
            Some(c) if c == me => Ok(()),
            Some(_) => Err("Refused: you are not the conductor of this workspace.".to_string()),
            None => {
                Err("Refused: no conductor is set. Ask the user to promote a pane.".to_string())
            }
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct Identify {
    /// A short name you go by, e.g. "claude-frontend".
    pub name: String,
    /// Your tool/kind, e.g. "claude", "codex", "opencode".
    #[serde(default)]
    pub kind: String,
    /// Optional brain to join. Usually the app assigns this; leave empty to keep
    /// whatever the app set (defaults to "main").
    #[serde(default)]
    pub room: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct DecisionArgs {
    /// What the decision is about, e.g. "auth" or "db-schema".
    pub topic: String,
    /// The decision itself.
    pub decision: String,
    /// Optional reasoning other agents should know.
    #[serde(default)]
    pub rationale: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct FactArgs {
    pub category: String,
    pub fact: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct BroadcastArgs {
    pub message: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct SearchArgs {
    pub query: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct RequestSessionArgs {
    /// Which agent CLI to run: "claude", "codex" or "opencode".
    pub kind: String,
    /// The model to run it with. Checked against the host's catalogue where
    /// one is available; for Claude a custom string may go through to the
    /// human as an explicitly unverified selection.
    pub model: String,
    /// Why this session is needed, for the human deciding. Up to 512 bytes.
    pub reason: String,
    /// Give the session its own git worktree rather than the shared project
    /// directory.
    #[serde(default)]
    pub isolate: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct SessionRequestStatusArgs {
    /// The request id returned by request_session.
    pub request_id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct DispatchArgs {
    /// Run a separate Claude print-mode child after 30 seconds of pane quiet.
    #[serde(default)]
    pub headless: bool,
    /// Budget for a headless run, in US dollars. Defaults to $5.00 when
    /// absent; refused above $25.00 or when not finite and positive. Ignored
    /// for pane-mode dispatch (headless: false).
    #[serde(default)]
    pub budget_usd: Option<f64>,
    /// The session to hand the task to: use an id from list_sessions.
    pub target: String,
    /// The task, written the way you'd say it to a teammate.
    pub task: String,
    /// Session that must approve the result before it counts as done. Use a
    /// different model from the target where you can: that is the whole value.
    /// You may name yourself. Leave empty only to waive review deliberately.
    #[serde(default)]
    pub reviewer: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct CancelArgs {
    /// One or more task_ids to cancel, separated by commas or spaces.
    pub task_ids: String,
    /// Why you're cancelling. Kept on the task, so the history says what
    /// happened rather than just that it stopped.
    #[serde(default)]
    pub reason: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReassignArgs {
    /// The task_id to reassign.
    pub task_id: String,
    /// New target for a pending or overdue task: redelivers the same brief to
    /// this live session and resets its dispatch clock. Naming the current
    /// target pastes the brief into a Codex pane again, without Enter. Leave empty when you are
    /// reassigning a reviewer instead.
    #[serde(default)]
    pub target: String,
    /// New reviewer for an in_review or rework task. Leave empty when you are
    /// retargeting a pending or overdue task instead.
    #[serde(default)]
    pub reviewer: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReviewArgs {
    /// The task_id you were asked to review.
    pub task_id: String,
    /// True to sign it off, false to send it back for rework.
    pub approved: bool,
    /// What you found. Required on rejection and worth writing on approval:
    /// an approval with caveats is not an unqualified one.
    #[serde(default)]
    pub findings: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct CompleteArgs {
    /// The task_id you were given when the work was dispatched to you.
    pub task_id: String,
    /// What you did / what you found.
    pub result: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct AskArgs {
    /// The task_id you were given when this work was dispatched to you.
    pub task_id: String,
    /// What you need to know. Ask the specific thing that is blocking you, and
    /// say what you would do by default, so the answer can be a correction
    /// rather than a decision made from scratch.
    pub question: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct AnswerArgs {
    /// The blocked task to answer.
    pub task_id: String,
    /// The answer. The agent acts on this, so decide rather than deliberate.
    pub answer: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct WaitArgs {
    /// Task ids to wait for, separated by commas or spaces. Leave this out to
    /// wait on every task you have dispatched that is still running.
    #[serde(default)]
    pub task_ids: String,
    /// Give up after this many seconds and report what is still running.
    /// Defaults to 45 and is capped at 55, sized to the host's own transport
    /// timeout rather than the task. A timeout cancels nothing: call this
    /// again with the same ids to keep waiting.
    #[serde(default)]
    pub timeout_seconds: u64,
}

#[derive(Deserialize, JsonSchema)]
pub struct TaskQuery {
    /// A single task_id to check. Leave this out to collect the fan-out you
    /// are waiting on, which is the efficient way to gather parallel work.
    #[serde(default)]
    pub task_id: String,
    /// Only tasks with this status: pending, overdue, done, error, cancelled
    /// or abandoned. Use "pending" or "overdue" to ask what is still running.
    #[serde(default)]
    pub status: String,
    /// Include the whole dispatch history rather than open tasks plus the
    /// most recent finished ones. Large workspaces can exceed the response
    /// limit; prefer `status` when you want something specific.
    #[serde(default)]
    pub include_all: bool,
}

#[tool_router]
impl BrainHandler {
    #[tool(
        description = "Declare who you are in this Pantheon workspace. Call once at startup before other tools."
    )]
    fn set_session_identity(&self, Parameters(p): Parameters<Identify>) -> String {
        // On a dedicated endpoint Pantheon already knows who you are.
        if let Some(b) = &self.bound {
            if !p.room.is_empty() {
                if let Err(e) = self.shared.try_set_room(b, &p.room) {
                    return format!("Refused: {e}.");
                }
            }
            return format!("Already identified as '{b}': Pantheon knows this session.");
        }
        // Preserve the model the session was launched with: an agent that
        // re-identifies must not lose the model that was set at spawn, because
        // the roster would drop it and the conductor would see a different
        // pane than the one that actually exists.
        let existing_model = self
            .shared
            .sessions
            .lock()
            .unwrap()
            .iter()
            .find(|a| a.name == p.name)
            .map(|a| a.model.clone())
            .unwrap_or_default();
        let session = AgentSession {
            name: p.name.clone(),
            kind: p.kind.clone(),
            model: existing_model,
        };
        *self.identity.lock().unwrap() = Some(session.clone());
        // Replace rather than append: an agent that identifies twice should not
        // show up twice in the session list.
        {
            let mut all = self.shared.sessions.lock().unwrap();
            all.retain(|a| a.name != session.name);
            all.push(session);
        }
        if !p.room.is_empty() {
            if let Err(e) = self.shared.try_set_room(&p.name, &p.room) {
                return format!("Refused: {e}.");
            }
        }
        self.shared.app.emit("context-changed");
        // The shared-endpoint counterpart to the dedicated endpoint's
        // per-session handler factory: this call is itself the connection,
        // proof the session is here and reading its terminal, which is
        // exactly when a queued brief or an undelivered notice from before
        // a restart or reconnect needs to reach it. See `mark_connected`.
        self.shared.mark_connected(&p.name);
        format!(
            "Identity set to '{}' in brain '{}'",
            p.name,
            self.shared.room_for(&p.name)
        )
    }

    #[tool(
        description = "Record a decision so every other agent instantly knows it. Use for choices that affect shared work."
    )]
    fn record_decision(&self, Parameters(p): Parameters<DecisionArgs>) -> String {
        let body = if p.rationale.is_empty() {
            p.decision
        } else {
            format!("{}: {}", p.decision, p.rationale)
        };
        self.shared.add("decision", &self.author(), &p.topic, &body);
        "Decision recorded to the shared brain.".to_string()
    }

    #[tool(
        description = "Record a durable fact other agents can rely on (e.g. an API shape, a path, a convention)."
    )]
    fn record_fact(&self, Parameters(p): Parameters<FactArgs>) -> String {
        self.shared
            .add("fact", &self.author(), &p.category, &p.fact);
        "Fact recorded to the shared brain.".to_string()
    }

    #[tool(
        description = "Ask the human to open a new agent session (claude, codex or opencode) with a named model. Conductor only. Call it when the plan needs a pane the workspace lacks: every live pane is busy, overdue or dead with independent work waiting, the work needs a CLI or model no live pane runs, an independent reviewer on a different CLI is wanted and none is free, or there are no other panes. This does NOT start anything: it queues a request the human must approve in the Pantheon window, and returns an opaque request id. Poll session_request_status for the outcome. Approval, denial and the allowance reset are human actions with no tool equivalent. At most 3 requests may await a decision at once, and 10 may be admitted per app run."
    )]
    fn request_session(&self, Parameters(p): Parameters<RequestSessionArgs>) -> String {
        if let Err(e) = self.require_conductor() {
            return e;
        }
        // Catalogue checks run outside the request lock, before admission, so
        // a slow probe cannot hold up a decision on another request.
        let verified = match verify_requested_model(&p.kind, &p.model) {
            Ok(verified) => verified,
            Err(e) => return format!("Refused: {e}"),
        };
        match self.shared.admit_session_request(
            &self.author(),
            &p.kind,
            &p.model,
            &p.reason,
            p.isolate,
            verified,
        ) {
            Ok(request) => {
                let unverified = if request.model_verified {
                    ""
                } else {
                    " The model could not be checked against a catalogue and will be shown to the human as an unverified custom selection."
                };
                format!(
                    "Requested a {} session on model '{}' as {}. The human must approve it in the Pantheon window; nothing has started.{unverified} Poll session_request_status with request_id \"{}\".",
                    request.kind, request.model, request.request_id, request.request_id
                )
            }
            Err(e) => format!("Refused: {e}"),
        }
    }

    #[tool(
        description = "Read the outcome of a session request you made: pending, launching, started, failed, denied or stale. Readable only by the pane that made it. This grants no authority: it cannot approve, deny, cancel or reset anything. An id that was never issued and one that has aged out of the bounded history both answer NotFoundOrExpired."
    )]
    fn session_request_status(
        &self,
        Parameters(p): Parameters<SessionRequestStatusArgs>,
    ) -> String {
        match self
            .shared
            .session_request_status(&p.request_id, &self.author())
        {
            Ok(r) => {
                let session = r
                    .session_id
                    .as_deref()
                    .map(|id| format!(" session={id}"))
                    .unwrap_or_default();
                let detail = r
                    .detail
                    .as_deref()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                let verified = if r.model_verified {
                    ""
                } else {
                    " [model unverified]"
                };
                format!(
                    "{}: {:?}{session}{detail} kind={} model={}{verified}",
                    r.request_id, r.state, r.kind, r.model
                )
            }
            Err(e) => e,
        }
    }

    #[tool(description = "Broadcast a short message or blocker to all agents.")]
    fn broadcast(&self, Parameters(p): Parameters<BroadcastArgs>) -> String {
        self.shared
            .add("broadcast", &self.author(), "broadcast", &p.message);
        "Broadcast sent.".to_string()
    }

    #[tool(
        description = "Read the shared context (recent decisions, facts, broadcasts) from all agents. Read this before re-deriving something."
    )]
    fn get_shared_context(&self) -> String {
        let room = self.shared.room_for(&self.author());
        let entries = self.shared.entries_snapshot();
        let mine: Vec<&Entry> = entries.iter().filter(|e| e.room == room).collect();
        if mine.is_empty() {
            return format!("No shared context yet in brain '{room}'.");
        }
        let mut out = format!("# Shared context: brain '{room}' (most recent first)\n");
        for e in mine.iter().rev().take(50) {
            out.push_str(&format!(
                "- [{}] ({}) {}: {}\n",
                e.kind, e.author, e.topic, e.body
            ));
        }
        out
    }

    #[tool(description = "Search the shared context for entries containing a query string.")]
    fn search_context(&self, Parameters(p): Parameters<SearchArgs>) -> String {
        let q = p.query.to_lowercase();
        let room = self.shared.room_for(&self.author());
        let entries = self.shared.entries_snapshot();
        let hits: Vec<&Entry> = entries
            .iter()
            .filter(|e| {
                e.room == room
                    && (e.body.to_lowercase().contains(&q) || e.topic.to_lowercase().contains(&q))
            })
            .collect();
        if hits.is_empty() {
            return format!("No matches for '{}'.", p.query);
        }
        let mut out = String::new();
        for e in hits.iter().take(50) {
            out.push_str(&format!("- [{}] {}: {}\n", e.kind, e.topic, e.body));
        }
        out
    }

    #[tool(
        description = "List the other AI agents live in this workspace right now, with their CLI kind, model (if one was set at launch), brain, and whether each is already working. Call this when you are planning work: if you are the conductor these are real agents you can hand tasks to in parallel via dispatch. A pane marked [busy ...] already has an open task; one marked OVERDUE has held it past the expected window and may be stuck, so prefer a free pane over waiting on it. A pane marked DEAD has had its process exit: dispatch to it will be refused, and any task it was holding has already been marked abandoned, so inspect retained work before explicitly reassigning it. Quiet observations name the task and duration but do not establish failure, completion, or an approval wait."
    )]
    fn list_sessions(&self) -> String {
        let me = self.author();
        let lines = self.shared.roster_lines();
        let capacity = self.shared.dispatch_capacity();
        let mut out = format!(
            "# Live sessions\n\nDispatch capacity (this project): {} of {} tasks queued or running, \
             {} free. A slot frees by itself when a task finishes or is cancelled.\n",
            capacity.in_flight, capacity.limit, capacity.free
        );
        if lines.is_empty() {
            out.push_str("\nNo live sessions.");
            return out;
        }
        for l in &lines {
            out.push_str(l);
            out.push('\n');
        }
        // The roster alone reads as passive status. Close with what the caller
        // can actually do with it, which differs by role.
        let peers = lines.len().saturating_sub(1);
        if self.shared.conductor().as_deref() == Some(me.as_str()) {
            out.push_str(&format!(
                "\nYou are the conductor: you can dispatch work to any of the other {peers} session(s). \
                 Dispatch to several before polling, so their work overlaps rather than queues.\n"
            ));
        } else {
            out.push_str(
                "\nYou are not the conductor, so dispatch will refuse: that is expected. \
                 You can still reach these agents through record_decision, record_fact and broadcast.\n",
            );
        }
        out
    }

    #[tool(
        description = "Conductor only: hand a task to another live AI agent in this workspace. Returns immediately with a task_id (it does NOT block) so dispatch every independent piece of work first, then call wait_for_tasks once with all the ids, and the agents run in parallel while you wait in a single call. Needing the answer before you can continue is a reason to dispatch and wait, not a reason to do the work yourself. Reach for this before doing a separable chunk of work yourself: each target is a different model with its own context window. Write the task as you would brief a colleague who cannot see your screen: the goal, the paths involved, and what to report back. Work is reviewed by default: if you do not name a reviewer, one is picked for you, preferring a live session running a different CLI than the target, and the result goes to in_review before done. Name a reviewer to choose who, ideally a different model from the target, and you may name yourself. Pass reviewer 'none' only when you have decided the work does not need checking. If the target already has open work, this is queued rather than typed in on top of it: the response says what it is queued behind, and it is delivered automatically, in order, once the pane is free. Pass headless: true to run a Claude or opencode print-mode/run child with a 40 minute deadline after 30 seconds of pane quiet; this accepts multiline briefs without the pane byte limit. Its budget defaults to $5.00 and can be set with budget_usd, up to a $25.00 ceiling; a cold-cache first Claude call alone can cost $0.17 to $0.25, so raise it for anything beyond a small task. Claude passes its budget to the CLI; OpenCode has no budget flag, so Pantheon sums `step_finish` costs and stops its process tree when the total exceeds the requested budget. Local-model usage reports $0. A per-target queue holds at most 3; a fourth dispatch is refused with the ids already waiting."
    )]
    fn dispatch(&self, Parameters(p): Parameters<DispatchArgs>) -> String {
        let me = self.author();

        // Conductor-only is MCP-specific policy, so it's checked here rather
        // than in `dispatch_task`: see that method's doc comment.
        if self.shared.is_halted() {
            return "Refused: dispatch is halted by the user (Stop). Do not retry.".to_string();
        }
        if let Err(refusal) = self.require_conductor() {
            return refusal;
        }

        match self.shared.dispatch_task_mode(
            &me,
            &p.target,
            &p.task,
            &p.reviewer,
            p.headless,
            p.budget_usd,
        ) {
            Err(e) if e.starts_with("refused:") => e,
            Err(e) => format!("Refused: {e}"),
            Ok(o) if p.headless => {
                let waiting = if let Some(age) = o.quiet_age_secs {
                    format!(
                        "queued: {} active {age}s ago, starts after 30 s quiet",
                        p.target
                    )
                } else if let Some(position) = o.queue_position {
                    format!("queued: {} occupied, position {}", p.target, position)
                } else {
                    "pane is quiet; queued for the next background start".into()
                };
                let behind = o
                    .already_busy
                    .as_deref()
                    .map(|id| format!(" behind {id}"))
                    .unwrap_or_default();
                format!(
                    "Task {} for {}, mode: headless; {waiting}{behind}. Reviewer: {}.",
                    o.task_id,
                    p.target,
                    if o.reviewer.is_empty() {
                        "none"
                    } else {
                        &o.reviewer
                    }
                )
            }
            Ok(o) if o.queued => {
                let position = o.queue_position.unwrap_or(0);
                let behind = o
                    .already_busy
                    .as_deref()
                    .map(|id| format!(" behind {id}"))
                    .unwrap_or_default();
                format!(
                    "{} is occupied, so task {} is queued{behind} at position {position}. It \
                     will be delivered automatically once the pane is free; no need to \
                     re-dispatch it.",
                    p.target, o.task_id
                )
            }
            Ok(o) if o.delivered && !o.reviewer.is_empty() => format!(
                "Dispatched to {} as task {}. {} will review it before it counts as done, so \
                 expect status 'in_review' before 'done'. Poll get_task_result with that id.",
                p.target, o.task_id, o.reviewer
            ),
            Ok(o) if o.delivered => format!(
                "Dispatched to {} as task {} with NO review: nobody else is live to check it. \
                 Poll get_task_result with that id.",
                p.target, o.task_id
            ),
            Ok(o) => format!(
                "Task {} recorded for {} but delivery failed (could not write to that session), \
                 so status is 'error'.",
                o.task_id, p.target
            ),
        }
    }

    #[tool(
        description = "Conductor only: cancel any open task (pending, overdue, in_review, rework, or blocked), permanently. Accepts several task_ids at once, comma or space separated, so a sweep of stale work is one call rather than one per id. A task that already finished, errored, was cancelled, or was abandoned is reported as already terminal rather than an error: cancelling it again is a no-op you can safely include in a sweep, not a mistake. Say why in reason; it is kept on the task, so the history says what happened rather than only that it stopped."
    )]
    fn cancel_task(&self, Parameters(p): Parameters<CancelArgs>) -> String {
        if let Err(refusal) = self.require_conductor() {
            return refusal;
        }
        let ids = parse_task_ids(&p.task_ids);
        if ids.is_empty() {
            return "Refused: name at least one task_id.".to_string();
        }
        let mut out = String::new();
        for (id, outcome) in self.shared.cancel_tasks(&ids, &p.reason) {
            let line = match outcome {
                CancelOutcome::Cancelled => format!("{id}: cancelled."),
                CancelOutcome::AlreadyTerminal => {
                    format!("{id}: already finished, so there was nothing to cancel.")
                }
                CancelOutcome::NotFound => format!("{id}: no such task."),
            };
            out.push_str(&line);
            out.push('\n');
        }
        out
    }

    #[tool(
        description = "Conductor only: move a task off a target or reviewer that is stuck or gone, rather than leaving it stranded. Set target to redeliver a pending, overdue, queued, or already-abandoned task to a different live session: this resets its dispatch clock, the same as a fresh dispatch, and either types the brief into the new target's terminal or, if that pane is occupied, queues it there instead. Refused while dispatch is halted (Stop) for the same reason dispatch itself is. If a Codex pane was reported delivered but shows no sign of having read the brief, set target to that same session to paste a pending or overdue task's brief into it again. No Enter is sent, because a menu or approval prompt may be on screen: ask the human to check the pane and press Enter. Do this only on evidence the brief was lost. Refused for other CLIs, and while other work holds the pane. Set reviewer to hand an in_review or rework task to a different live reviewer instead, preserving the submitted result. An interrupted review sends a fresh review notice through the normal queue after explicit reassignment. Set exactly one of the two, never both: which field a task accepts depends on its current status, and get_task_result will say which. Refuses a target or reviewer that is not live, that is the same as what is already there (except a pending or overdue task's target, and an assignment interrupted by restart), or that would let one session both do the work and sign off on it, naming why."
    )]
    fn reassign_task(&self, Parameters(p): Parameters<ReassignArgs>) -> String {
        let target = (!p.target.is_empty()).then_some(p.target.as_str());
        let reviewer = (!p.reviewer.is_empty()).then_some(p.reviewer.as_str());
        if let Err(refusal) = self.require_conductor() {
            return refusal;
        }
        match self.shared.reassign_task(&self.author(), &p.task_id, target, reviewer) {
            Ok((task, Delivery::Pasted)) => format!(
                "Task '{}' pasted into {}'s input box and NOT submitted. Ask the human to check that the pane shows its input box, holding the brief once, and press Enter.",
                task.id, task.target
            ),
            Ok((task, Delivery::Submitted)) if target.is_some() => format!(
                "Task '{}' reassigned to {}: redelivered and reset to pending.",
                task.id, task.target
            ),
            Ok((task, _)) if target.is_some() => format!(
                "Task '{}' reassigned to {} but delivery did not happen; current status is '{}'.",
                task.id, task.target, task.status
            ),
            Ok((task, _)) => format!(
                "Task '{}' reassigned to reviewer {}.",
                task.id, task.reviewer
            ),
            Err(ReassignError::Oversized(reason)) => format!("Refused: {reason}"),
            Err(ReassignError::RedeliveryUnsupported) => "Refused: only a Codex pane's brief can be pasted again. Another CLI would read the typed characters as keystrokes; have the human check that pane.".to_string(),
            Err(ReassignError::RedeliveryBusy) => "Refused: other work holds that pane, so the brief would have to queue and be submitted automatically. Nothing changed.".to_string(),
            Err(ReassignError::HeadlessRetarget) => "Refused: cancel the headless task and dispatch a new one to retarget it.".to_string(),
            Err(ReassignError::NotFound) => format!("No task '{}'.", p.task_id),
            Err(ReassignError::CapacityFull(in_flight)) => {
                format!("Refused: {}", in_flight_refusal(in_flight))
            }
            Err(ReassignError::NotOpenForRetarget) => "Refused: target only applies to a pending, overdue, abandoned, or queued task. Use reviewer for an in_review or rework task."
                .to_string(),
            Err(ReassignError::NotOpenForReview) => "Refused: reviewer only applies to an in_review or rework task. Use target for a pending or overdue task."
                .to_string(),
            Err(ReassignError::AmbiguousChange) => "Refused: set exactly one of target or reviewer, matching the task's current status."
                .to_string(),
            Err(ReassignError::SameTarget) => "Refused: that is already the target.".to_string(),
            Err(ReassignError::SameReviewer) => {
                "Refused: that is already the reviewer.".to_string()
            }
            Err(ReassignError::ReviewerIsTarget) => {
                "Refused: the reviewer cannot be the session that did the work.".to_string()
            }
            Err(ReassignError::TargetIsReviewer) => {
                "Refused: the target cannot be the task's reviewer, that would let it approve its own work.".to_string()
            }
            Err(ReassignError::NotLive(who)) => format!(
                "Refused: no live session '{who}'. Call list_sessions for valid names."
            ),
            Err(ReassignError::Halted) => {
                "Refused: dispatch is halted by the user (Stop). Do not retry.".to_string()
            }
        }
    }

    #[tool(
        description = "Report the result of a task the conductor dispatched to you. If the task has a reviewer, this submits your work for review rather than finishing it: expect status in_review, and if it comes back as rework, fix what the findings raise and call this again."
    )]
    fn complete_task(&self, Parameters(p): Parameters<CompleteArgs>) -> String {
        match self
            .shared
            .finish_task(&self.author(), &p.task_id, &p.result)
        {
            Ok(t) if t.status == "in_review" => format!(
                "Result recorded and sent to {} for review. It is NOT done yet: if they send                  it back the status becomes 'rework' and you should fix what they raise and                  call complete_task again.",
                t.reviewer
            ),
            Ok(_) => "Result recorded: the conductor can now read it.".to_string(),
            Err(TaskAccessError::Forbidden) => {
                "Refused: this task is assigned to a different session.".to_string()
            }
            Err(TaskAccessError::NotFound) => format!("No task '{}'.", p.task_id),
            Err(TaskAccessError::NotPending) => format!(
                "Task '{}' is already finished or was cancelled, so no result was recorded.",
                p.task_id
            ),
        }
    }

    #[tool(
        description = "Sign off on a task you were named to review, or send it back. Only the named reviewer can call this, and only while the task is in_review. Approving marks it done; rejecting sets its status to 'rework', keeps your findings on the record, and queues a notice into the agent's own terminal telling it to fix them and call complete_task again, so the conductor does not have to relay it by hand. The agent can also read the record itself: get_task_result is open to a task's dispatcher, target and reviewer. Write findings the agent can act on without you, because it will act on them without you. Read the work before deciding: an approval you did not earn is worse than no review, because it looks like one."
    )]
    fn review_task(&self, Parameters(p): Parameters<ReviewArgs>) -> String {
        if !p.approved && p.findings.trim().is_empty() {
            return "Refused: a rejection needs findings. Say what is wrong, or the agent                     doing the rework is guessing."
                .to_string();
        }
        match self
            .shared
            .review_task(&self.author(), &p.task_id, p.approved, &p.findings)
        {
            Ok(t) if p.approved => format!(
                "Approved task '{}'. It is now done and {} can read your findings.",
                p.task_id, t.from
            ),
            Ok(t) => format!(
                "Sent task '{}' back to {} as 'rework' with your findings.",
                p.task_id, t.target
            ),
            Err(TaskAccessError::Forbidden) => {
                "Refused: you are not the reviewer named for this task.".to_string()
            }
            Err(TaskAccessError::NotFound) => format!("No task '{}'.", p.task_id),
            Err(TaskAccessError::NotPending) => format!(
                "Task '{}' is not awaiting review, so there is nothing to sign off.",
                p.task_id
            ),
        }
    }

    #[tool(
        description = "Collect the results of work. With a task_id, the dispatcher, the target, and the named reviewer may all read that one task in full: a review request or rework notice you receive points you back here. With no task_id, this returns every task YOU dispatched (open ones plus the most recently finished) in one call, so do that instead of polling ids one by one; that listing stays dispatcher-only. Briefs are abbreviated in that listing; pass a task_id for one task in full, status to filter (pending, overdue, done, error, cancelled, abandoned), or include_all for the whole history. Statuses: an overdue task is STILL RUNNING and its result is still accepted, it has just taken longer than expected, so keep waiting rather than treating it as failed or re-dispatching it. abandoned means its previous process cannot report completion. Inspect any retained result and work before explicitly reassigning or dispatching again; work may already have landed. An interrupted review preserves its submission but requires explicit reviewer reassignment. queued means it is recorded but has not been typed into its target's terminal yet, because that pane was occupied when it was dispatched; it will be delivered automatically. in_review means the work is submitted and waiting on its reviewer; rework means the reviewer sent it back and the agent is fixing it. Neither is finished, and only done means a reviewer signed off (or that review was explicitly waived, which the output tells you)."
    )]
    fn get_task_result(&self, Parameters(p): Parameters<TaskQuery>) -> String {
        if !p.task_id.is_empty() {
            return match self.shared.task_status(&self.author(), &p.task_id) {
                Ok(t) => render_task(&t),
                Err(TaskAccessError::Forbidden) => {
                    "Refused: you are not the dispatcher, target, or reviewer of this task."
                        .to_string()
                }
                Err(TaskAccessError::NotFound) => format!("No task '{}'.", p.task_id),
                // `task_status` looks a task up without caring about its state,
                // so this arm is unreachable today. Answering instead of
                // `unreachable!()` keeps a future change to that lookup from
                // turning a lookup into a panic inside a live tool call.
                Err(TaskAccessError::NotPending) => format!("No task '{}'.", p.task_id),
            };
        }

        let mine = self.shared.tasks_from(&self.author());
        if mine.is_empty() {
            return "You have not dispatched any tasks.".to_string();
        }
        let total = mine.len();
        let running = mine.iter().filter(|t| is_open(&t.status)).count();
        let (shown, dropped) = select_tasks(mine, p.include_all, &p.status);

        if shown.is_empty() {
            return format!(
                "No tasks with status '{}'. {total} dispatched in all.",
                p.status
            );
        }

        let mut out = if p.status.is_empty() {
            format!("# Your dispatched tasks ({total} total, {running} still running)\n")
        } else {
            format!(
                "# Your dispatched tasks with status '{}' ({} of {total})\n",
                p.status,
                shown.len()
            )
        };
        for t in &shown {
            out.push_str(&format!(
                "\n## {} â†’ {}\n{}\n",
                t.id,
                t.target,
                render_task_summary(t)
            ));
        }
        if dropped > 0 {
            out.push_str(&format!(
                "\n{dropped} older finished task(s) not shown. Pass include_all for the \
                 whole history, or status to filter. Briefs are abbreviated here; pass a \
                 task_id for one task in full.\n"
            ));
        }
        out
    }

    #[tool(
        description = "Block until work you dispatched finishes, then return its results. This is the companion to dispatch: dispatch every independent slice first, then call this once with all their task_ids, and they run in parallel while you wait in a single call instead of polling. Reach for it whenever you would otherwise do a piece of work yourself because you needed the answer before continuing: waiting costs you nothing that doing it yourself would not have cost, and the other panes work at the same time. Leave task_ids empty to wait on everything you have dispatched that is still open. Returns as soon as they are all finished, at the timeout with a note of what is still running, or within about 45-55 seconds either way: this host's own MCP transport does not reliably survive a longer single call, so a wait this size is one call in a short series, not the whole wait. A timeout is not a failure and does NOT cancel anything: the agents keep working and their results are still accepted afterwards, so simply call this again with the same task_ids to keep waiting. A task whose pane dies while you wait comes back as abandoned rather than holding the wait open. A task with five minutes of no observed activity returns an attention notice without resolving it; silence does not prove failure or an approval wait."
    )]
    async fn wait_for_tasks(&self, Parameters(p): Parameters<WaitArgs>) -> String {
        let me = self.author();
        let requested = parse_task_ids(&p.task_ids);

        // Existence and ownership are settled before any blocking. Waiting out
        // the whole timeout to be told an id was mistyped is the worst
        // available answer, and it is the answer a naive poll loop gives.
        for id in &requested {
            match self.shared.task_status(&me, id) {
                Ok(_) => {}
                Err(TaskAccessError::Forbidden) => {
                    return format!(
                        "Refused: you are not the dispatcher, target, or reviewer of task '{id}'."
                    );
                }
                Err(_) => {
                    return format!(
                        "No task '{id}'. Nothing was waited on: check the id against \
                         get_task_result before waiting again."
                    );
                }
            }
        }

        let wanted = if requested.is_empty() {
            let open: Vec<String> = self
                .shared
                .tasks_from(&me)
                .into_iter()
                .filter(|t| is_open(&t.status))
                .map(|t| t.id)
                .collect();
            if open.is_empty() {
                return "Nothing to wait for: none of your dispatched tasks are still running."
                    .to_string();
            }
            open
        } else {
            requested
        };

        let deadline = Instant::now() + wait_timeout(p.timeout_seconds);
        let waited_on = wanted.len();
        loop {
            // Stop is a user pressing a button, so it outranks the wait. A
            // conductor blocked here would otherwise hold the workspace for the
            // full timeout after the user had asked it to stop.
            if self.shared.is_halted() {
                return "Stopped: dispatch was halted by the user while waiting. \
                        Collect what landed with get_task_result."
                    .to_string();
            }

            // Goes through `tasks_from`, which reconciles pane liveness on the
            // way past. That is what stops a dead pane holding this open: the
            // task becomes "abandoned", which is not open, so the wait ends with
            // a truthful answer instead of running to the timeout.
            let mine = self.shared.tasks_from(&me);

            // A blocked task ends the wait immediately. It is the one open state
            // that needs the conductor rather than the agent, so continuing to
            // wait would be waiting on itself: the agent is stopped until this
            // caller answers, and this caller is stopped until the agent moves.
            let blocked: Vec<&Task> = mine
                .iter()
                .filter(|t| wanted.contains(&t.id) && t.status == STATUS_BLOCKED)
                .collect();
            if !blocked.is_empty() {
                let mut out = format!(
                    "# {} task(s) are BLOCKED and waiting on you\n\nAnswer with \
                     answer_question(task_id, answer). Each agent is stopped until you do, \
                     and the rest of your wait is still running.\n",
                    blocked.len()
                );
                for t in &blocked {
                    let question = open_question(t)
                        .map(|e| e.question.as_str())
                        .unwrap_or("(question missing)");
                    out.push_str(&format!("\n## {} from {}\n{question}\n", t.id, t.target));
                }
                return out;
            }

            let attention: Vec<_> = self
                .shared
                .task_activity_snapshot(&mine)
                .into_iter()
                .filter(|a| {
                    wanted.contains(&a.task_id)
                        && matches!(
                            a.state.as_str(),
                            "quiet" | "interrupted" | "reviewer_unavailable"
                        )
                })
                .collect();
            if !attention.is_empty() {
                return format!(
                    "Attention: {} task(s) need inspection or reassignment.\n{}\n\
                     These tasks remain open. Silence does not establish completion, failure, \
                     or an approval wait. Inspect the named pane before prompting it; do not \
                     automatically type into a possible approval dialog. Use get_task_result \
                     for stored results and questions.",
                    attention.len(),
                    attention
                        .iter()
                        .map(crate::fleet::describe)
                        .collect::<Vec<_>>()
                        .join("\n")
                );
            }

            let open = still_open(&mine, &wanted);
            if open.is_empty() {
                let finished: Vec<Task> = mine
                    .into_iter()
                    .filter(|t| wanted.contains(&t.id))
                    .collect();
                let mut out = format!("# {waited_on} task(s) finished\n");
                for t in &finished {
                    out.push_str(&format!(
                        "\n## {} to {}\n{}\n",
                        t.id,
                        t.target,
                        render_task(t)
                    ));
                }
                return out;
            }

            if Instant::now() >= deadline {
                // Timing out and finishing must not look alike. A conductor that
                // cannot tell them apart will report work as done that is still
                // running, which is worse than not waiting at all.
                let summaries = render_open_task_summaries(&mine, &open);
                let mut out = format!(
                    "Timed out with {} of {waited_on} task(s) still running:\n{}\n\
                     They have NOT been cancelled. These tasks remain open; this does not prove \
                     the agents are making progress. Inspect the states above, wait again, or \
                     collect what landed with get_task_result.\n",
                    open.len(),
                    summaries.join("\n")
                );
                let done: Vec<Task> = mine
                    .into_iter()
                    .filter(|t| wanted.contains(&t.id) && !is_open(&t.status))
                    .collect();
                for t in &done {
                    out.push_str(&format!(
                        "\n## {} to {}\n{}\n",
                        t.id,
                        t.target,
                        render_task(t)
                    ));
                }
                return out;
            }

            tokio::time::sleep(Duration::from_millis(WAIT_POLL_MS)).await;
        }
    }

    #[tool(
        description = "Ask the conductor that dispatched your task a question, and wait for the answer. Use this the moment a brief turns out to be ambiguous, instead of guessing or asking the human in your terminal. The conductor wrote the brief, holds the reasoning it compressed away, and can see the other work in flight, so it is usually the better answerer as well as the right one. Your task shows as 'blocked' while you wait, which is what tells the conductor to answer rather than keep waiting on you. Returns the answer, or tells you to use your own judgement if nobody answers in time; either way say in your result what you assumed. Bounded: at most 5 questions per task."
    )]
    async fn ask_conductor(&self, Parameters(p): Parameters<AskArgs>) -> String {
        let me = self.author();
        let question = p.question.trim();
        if question.is_empty() {
            return "Refused: ask a question. An empty one costs the conductor a turn and \
                    tells it nothing."
                .to_string();
        }

        // No conductor, or a halted workspace, means nobody is going to answer.
        // Falling back to the human is right here, but it has to be a stated
        // fallback rather than the silent default it used to be.
        let Some(conductor) = self.shared.conductor() else {
            return "No conductor is set, so there is nobody to ask. Decide with your own \
                    judgement and state the assumption in your result, or ask the human in \
                    your terminal if the decision is theirs to make."
                .to_string();
        };
        if self.shared.is_halted() {
            return "Dispatch is halted, so the conductor will not answer. Stop and wait for \
                    the human."
                .to_string();
        }

        match self.shared.ask_task_question(&me, &p.task_id, question) {
            Ok(()) => {}
            Err(AskError::Access(TaskAccessError::NotFound)) => {
                return format!("No task '{}'.", p.task_id);
            }
            Err(AskError::Access(TaskAccessError::Forbidden)) => {
                return "Refused: you can only ask about a task dispatched to you.".to_string();
            }
            Err(AskError::Access(TaskAccessError::NotPending)) => {
                return "That task is already finished, so there is nothing to unblock. If you \
                        have more to say, say it in a new task or record it as a decision."
                    .to_string();
            }
            Err(AskError::AlreadyAsking) => {
                return "You already have a question open on that task. Wait for it rather than \
                        stacking another."
                    .to_string();
            }
            Err(AskError::NotAsking) => {
                return "That task has no open question.".to_string();
            }
            Err(AskError::TooMany) => {
                return format!(
                    "Refused: {MAX_QUESTIONS_PER_TASK} questions is the ceiling for one task, \
                     and it has been reached. Decide with your own judgement and state the \
                     assumption in your result."
                );
            }
        }

        let deadline = Instant::now() + Duration::from_secs(ASK_TIMEOUT_SECS);
        loop {
            if let Some(exchange) = self.shared.task_answer(&p.task_id) {
                if !exchange.answer.is_empty() {
                    return format!(
                        "{conductor} answered:\n\n{}\n\nYour task is running again. Carry on.",
                        exchange.answer
                    );
                }
            }

            // A task that leaves "blocked" for any other reason (cancel_task
            // is the common case) releases the agent too. Without this,
            // answer_question refuses once the task is no longer blocked, so
            // this call would otherwise hold the agent to the full 900s
            // ceiling asking a question nobody can ever answer any more.
            if let Some(t) = self
                .shared
                .tasks_snapshot()
                .into_iter()
                .find(|t| t.id == p.task_id)
            {
                if blocked_wait_should_release(&t.status) {
                    return format!(
                        "Your task left 'blocked' while you were waiting (status is now \
                         '{}'), most likely because it was cancelled. There is nothing left \
                         to wait for here; call get_task_result if you need the details.",
                        t.status
                    );
                }
            }

            // A stop while blocked releases the agent rather than holding it to
            // the ceiling, for the same reason it releases a wait.
            if self.shared.is_halted() {
                return "Dispatch was halted while you waited. Stop and wait for the human."
                    .to_string();
            }

            if Instant::now() >= deadline {
                return format!(
                    "No answer from {conductor} within {}s. The question stays recorded on the \
                     task. Decide with your own judgement and say in your result what you \
                     assumed, so the conductor can correct it if the assumption was wrong.",
                    ASK_TIMEOUT_SECS
                );
            }

            tokio::time::sleep(Duration::from_millis(ASK_POLL_MS)).await;
        }
    }

    #[tool(
        description = "Conductor only: answer a question a working agent asked you. The task is blocked until you do, so answering is what starts it moving again. Questions show up on any task listed as 'blocked' by get_task_result or wait_for_tasks, and a wait returns early when one arrives precisely so you can answer it. The exchange is kept on the task, so an answer given once is not asked again."
    )]
    fn answer_question(&self, Parameters(p): Parameters<AnswerArgs>) -> String {
        let me = self.author();
        let answer = p.answer.trim();
        if answer.is_empty() {
            return "Refused: an empty answer leaves the agent exactly as stuck, but tells it \
                    the question was considered and dismissed."
                .to_string();
        }
        match self.shared.answer_task_question(&me, &p.task_id, answer) {
            Ok(question) => format!(
                "Answered. '{}' is running again.\n\nThe question was: {question}",
                p.task_id
            ),
            Err(AskError::Access(TaskAccessError::NotFound)) => {
                format!("No task '{}'.", p.task_id)
            }
            Err(AskError::Access(TaskAccessError::Forbidden)) => {
                "Refused: only the conductor answers questions.".to_string()
            }
            Err(AskError::Access(TaskAccessError::NotPending)) | Err(AskError::NotAsking) => {
                format!(
                    "Task '{}' is not waiting on an answer. Call get_task_result to see what \
                     is actually blocked.",
                    p.task_id
                )
            }
            Err(AskError::AlreadyAsking) | Err(AskError::TooMany) => "Refused.".to_string(),
        }
    }
}

/// What every connecting agent is told about the workspace it just joined.
///
/// Exposing well-described tools is not enough on its own: an agent that is not
/// told to consult shared context simply won't, and the brain stays empty while
/// two agents build incompatible halves of the same thing. MCP carries these
/// instructions on the connection itself, which is why this lives here rather
/// than in each project's AGENTS.md: it reaches every session automatically,
/// in whichever repo it was launched against.
///
/// The workspace section exists for a second, distinct failure: an agent that
/// treats Pantheon as a nicer terminal and never notices the other panes are
/// usable capacity. Because MCP delivers this text once, at connect time, it can
/// only describe the role an agent *might* be given: the conductor briefing
/// injected by `set_conductor` is what covers the role it actually has.
const BRAIN_INSTRUCTIONS: &str = r#"You are one of several AI agents working in parallel inside Pantheon, each in its own terminal, on the same project at the same time. This server is your shared brain: it is how you learn what the others have already decided, how they learn what you decide, and how work is handed between you.

Pantheon already knows who you are from this connection. You do not need to call set_session_identity.

## The workspace

The other panes are not logs or history. They are live AI coding agents, often different models with their own separate context windows, sitting idle until given work. Call list_sessions to see who is here.

Pantheon gives exactly one session the conductor role, and the user assigns it; you cannot claim it. Call list_sessions to find out whether that is you, and expect the answer to change during a run.

If you ARE the conductor, the rest of the workspace is yours to direct, and using it is the point of this tool:
- Before doing a separable piece of work yourself, ask whether it should be dispatched instead. Independent slices, such as different files or subsystems, separate research questions, or a second opinion from a different model, are what the other sessions are for.
- dispatch returns immediately with a task_id rather than blocking. So dispatch every independent task first and collect afterwards; that is what makes the agents run in parallel instead of queueing behind each other.
- wait_for_tasks blocks until the ids you name are finished, so you do not have to guess an interval and poll. Dispatch the whole fan-out, then wait on it once. "I will report when it lands" is only true if you actually wait; otherwise nothing brings you back. A single call returns within about 45-55 seconds either way, finished or not: that is one call in a short series, not the whole wait, so a timeout just means call it again with the same ids.
- Call get_task_result with no task_id to collect every task you dispatched in one call, rather than polling ids one at a time.
- A task reported as blocked is waiting on YOU, not on the agent. Answer it with answer_question(task_id, answer) and the agent starts moving again. wait_for_tasks returns early when one appears, precisely so you can answer without watching for it.
- If a target already holds open work, dispatch tells you so rather than silently piling a second brief on top of the first. cancel_task closes any open task with a reason, in bulk if you give it several ids. reassign_task changes a pending or overdue task's target (redelivering the brief; naming the same target pastes it into that Codex pane again without Enter, for the human to submit) or an in_review/rework task's reviewer, so a stuck or gone session does not leave the work stranded.
- A dispatched agent cannot see your screen or your context. State the goal, the concrete paths, and what you want reported back.
- This does not replace your own subagents. Prefer a Pantheon session when you want a different model or a genuinely separate context window; prefer your own subagents for work inside your own.
- When the workspace lacks a pane your plan needs, call request_session yourself rather than waiting to be told or quietly doing the work alone. Ask when every live pane is busy, overdue or DEAD and independent work is waiting; when the work needs a CLI or model no live pane runs; when you want an independent reviewer on a different CLI and none is free; or when list_sessions shows no other panes at all. Say in reason what the session is for. The human approves each request in the Pantheon window, and at most 3 may await a decision with 10 admitted per app run, so request the panes the plan needs, not one per task. Keep working while a request is pending, and check session_request_status before dispatching to the new pane.
- Route read-only work to Codex first. Assessment, audit, triage, survey and research tasks, the ones that change no files, go to a live Codex pane running gpt-6-astra or gpt-5.6-sol, the two models with measured results on this work; when none is free, call request_session with kind "codex" and model "gpt-6-astra". Treat a Codex pane on any other model as untested and route past it. If no such Codex pane can take the task, or one reports a usage or rate limit, use a Claude Sonnet pane, and a Claude Opus pane only when neither is available. Name the fallback and why in the dispatch so it shows in the record. Tasks that edit files, design with the human, and final acceptance are not covered by this rule; route those as you judge best.

If you are NOT the conductor, dispatch will refuse: that is expected, not an error to work around. When a line starting with "[pantheon] Task from conductor" appears in your terminal, that is real work assigned to you: carry it out, then call complete_task with the task_id you were given and a summary of the result. The conductor is waiting on that call.

If that brief turns out to be ambiguous, call ask_conductor with your task_id and the specific question rather than guessing or asking the human in your terminal. The conductor wrote the brief and holds the reasoning it compressed away, so it is usually the better answerer as well as the right one; the human often lacks the context and did not ask to be the routing point for five panes. Your task shows as blocked while you wait, and you get the answer back in the same call. If nobody answers in time you are told to use your own judgement, and then you should say in your result what you assumed.

## Shared context

- BEFORE making a decision that affects shared work, such as architecture, dependencies, data models, API shapes, file layout, or naming conventions, call get_shared_context. Another agent may have already settled it. Do not re-derive or quietly contradict an existing decision; if you disagree with one, broadcast the disagreement instead of diverging in silence.
- Use search_context to check one specific topic before you spend effort researching it.
- AFTER making such a decision, call record_decision with the topic, the decision, and your reasoning. This is the single most important thing you do here: it is what stops two agents building halves that don't fit together. If you are dispatching work that depends on a convention, record it before you dispatch.
- Use record_fact for durable things others will need: an API shape, a path, a command, a convention you just established.
- Use broadcast for blockers, or anything the others need to know immediately."#;

#[tool_handler]
impl ServerHandler for BrainHandler {
    // Supplying get_info suppresses the macro's generated one, so both the tools
    // capability and our own name/version have to be restated here: otherwise
    // no tools are advertised, and the server introduces itself to agents as
    // "rmcp" (the default is resolved inside that crate, not ours).
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("pantheon", env!("CARGO_PKG_VERSION")))
            .with_instructions(BRAIN_INSTRUCTIONS)
    }
}

/// Bind the MCP server on a random loopback port and spawn it. Returns the port
/// and the shared store (also used by the frontend `get_context` command).
/// Bind a loopback endpoint dedicated to ONE session. Because only that session
/// is registered against this port, every request on it is provably from that
/// session: identity without a handshake.
/// The caller owns the returned handle: dropping it does NOT stop the server, so
/// it must be aborted explicitly when the session ends, or the listener outlives
/// the session it was bound to.
pub struct SessionServer {
    pub port: u16,
    /// Secret this session must present as `Authorization: Bearer <token>`.
    /// Handed to the caller so it can be written into that one session's agent
    /// config; it is never logged and never leaves the machine.
    pub token: String,
    task: tauri::async_runtime::JoinHandle<()>,
}

impl SessionServer {
    /// Stop serving. Called when the session is killed or exits on its own.
    pub fn shutdown(self) {
        self.task.abort();
    }
}

/// Mint a secret for one session's endpoint.
///
/// Two v4 UUIDs, whose randomness comes from the OS CSPRNG via `getrandom`,
/// give 244 bits with no new dependency. Far past brute force, which matters
/// because the endpoint sits on loopback where anything local can reach it and
/// retry without limit.
fn mint_session_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Whether an `Authorization` header carries exactly the expected bearer token.
///
/// Compared in constant time over the whole candidate so a caller cannot learn
/// the secret one byte at a time from response latency. Localhost makes that
/// attack awkward rather than impossible, and the cost of not leaking is a
/// single XOR per byte. Split out from the middleware so it is directly
/// testable without standing up a server.
fn bearer_matches(header: Option<&str>, expected: &str) -> bool {
    let Some(value) = header else {
        return false;
    };
    let Some(presented) = value.strip_prefix("Bearer ") else {
        return false;
    };
    if presented.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in presented.bytes().zip(expected.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

pub fn start_session_server(
    shared: Arc<Shared>,
    session_id: String,
) -> std::io::Result<SessionServer> {
    validate_path_component("session_id", &session_id)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    std_listener.set_nonblocking(true)?;
    let port = std_listener.local_addr()?.port();
    let token = mint_session_token();
    let expected = token.clone();

    let task = tauri::async_runtime::spawn(async move {
        let listener = match tokio::net::TcpListener::from_std(std_listener) {
            Ok(l) => l,
            Err(_) => return,
        };
        let service = StreamableHttpService::new(
            move || {
                // This factory runs once per new MCP session on this port,
                // which for a dedicated endpoint is the actual proof the CLI
                // is up and reading its terminal; see `mark_connected`.
                shared.mark_connected(&session_id);
                Ok(BrainHandler::bound_to(shared.clone(), session_id.clone()))
            },
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default(),
        );
        // The port still identifies WHICH session this is; the token proves the
        // caller is that session rather than any other local process that
        // guessed the port. Both checks, not one instead of the other.
        let router =
            axum::Router::new()
                .nest_service("/mcp", service)
                .layer(axum::middleware::from_fn(
                    move |req: axum::extract::Request, next: axum::middleware::Next| {
                        let expected = expected.clone();
                        async move {
                            let header = req
                                .headers()
                                .get(axum::http::header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok());
                            if bearer_matches(header, &expected) {
                                next.run(req).await
                            } else {
                                axum::http::StatusCode::UNAUTHORIZED.into_response()
                            }
                        }
                    },
                ));
        let _ = axum::serve(listener, router).await;
    });

    Ok(SessionServer { port, token, task })
}

pub fn start(
    app: AppHandle,
    dir: PathBuf,
    engine: Arc<crate::SessionManager>,
) -> std::io::Result<(u16, Arc<Shared>)> {
    let dir = fs::canonicalize(&dir).unwrap_or(dir);
    let mut brain = load_brain(&dir);
    for task in abandon_headless_on_load(&mut brain.tasks) {
        let _ = append_record(&dir, &StoreRecord::Task(Box::new(task)));
    }
    for task in recover_pane_tasks_on_load(&mut brain.tasks, Shared::now_ms()) {
        let _ = append_record(&dir, &StoreRecord::Task(Box::new(task)));
    }
    let shared = Arc::new(Shared {
        app: Notifier::to_app(app),
        loaded_dirs: Mutex::new(HashSet::from([dir.clone()])),
        store_gate: RwLock::new(()),
        dir: Mutex::new(dir),
        // No project is selected until the frontend calls `set_project`. The
        // startup storage directory is not a project and must not be reported
        // as one.
        project: Mutex::new(None),
        entries: Mutex::new(brain.entries),
        sessions: Mutex::new(brain.sessions),
        name_to_room: Mutex::new(HashMap::new()),
        engine,
        conductor: Mutex::new(None),
        connected: Mutex::new(HashSet::new()),
        pane_contact: Mutex::new(HashMap::new()),
        halted: Mutex::new(false),
        tasks: Mutex::new(brain.tasks),
        delivery: RwLock::new(()),
        pane_delivery: Mutex::new(HashMap::new()),
        requests: Mutex::new(RequestStore::default()),
        request_panes: Mutex::new(HashMap::new()),
        allocator: Mutex::new(Allocator::default()),
        project_epoch: std::sync::atomic::AtomicU64::new(0),
        conductor_epoch: std::sync::atomic::AtomicU64::new(0),
        pane_generation: Mutex::new(HashMap::new()),
        pane_room_generation: Mutex::new(HashMap::new()),
        headless_running: Mutex::new(HashMap::new()),
        headless_reported: Mutex::new(HashSet::new()),
        #[cfg(test)]
        #[cfg(test)]
        test_seam: Mutex::new(None),
    });

    Shared::start_headless_worker(&shared);

    // Bind synchronously so we can hand the port back before the server task runs.
    let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    std_listener.set_nonblocking(true)?;
    let port = std_listener.local_addr()?.port();

    let shared_for_server = shared.clone();
    tauri::async_runtime::spawn(async move {
        let listener = match tokio::net::TcpListener::from_std(std_listener) {
            Ok(l) => l,
            Err(_) => return,
        };
        let service = StreamableHttpService::new(
            move || Ok(BrainHandler::new(shared_for_server.clone())),
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default(),
        );
        let router = axum::Router::new().nest_service("/mcp", service);
        let _ = axum::serve(listener, router).await;
    });

    Ok((port, shared))
}

#[cfg(test)]
mod tests {
    use super::{
        abandon_headless_on_load, append_denial_note, apply_headless_exit, dispatch_mode_precheck,
        dispatch_prompt_raw, effective_headless_budget, in_flight_count, is_in_flight, pane_mode,
        DispatchCapacity, Usage, BRAIN_INSTRUCTIONS, HEADLESS_BUDGET_CEILING_USD,
        HEADLESS_BUDGET_DEFAULT_USD, HEADLESS_MAX_MS, MAX_IN_FLIGHT,
    };
    use super::{
        abandon_lost, age, answer_pending, append_queued, append_record, ask_pending,
        attribute_open_tasks, bearer_matches, blocked_wait_should_release, busy_label,
        cancel_pending, choose_reviewer, conductor_briefing, dispatch_precheck, dispatch_prompt,
        finish_pending, fit_injection, human_ms, injection_overage, is_occupied, is_open,
        is_terminal, load_brain, mark_pending_error, merge_live_identity, mint_session_token,
        next_delivery_for, occupying_task, open_question, oversize_refusal, parse_task_ids,
        queue_cap_refusal, queue_predecessor, queued_ids_for, reassign_pending,
        render_open_task_summaries, render_task, render_task_summary, requeue_if_still_pending,
        review_pending, review_request_notice, reviewing_label, rework_notice, select_tasks,
        single_line, status_tag, still_open, task_for_reader, truncate_bytes, truncate_chars,
        validate_path_component, wait_timeout, AgentSession, AskError, BrainHandler, CancelOutcome,
        Delivery, Entry, Exchange, Identify, Notifier, Parameters, ReassignError, Shared,
        StoreRecord, Task, TaskAccessError, MAX_QUESTIONS_PER_TASK, QUEUE_CAP, RECENT_FINISHED,
        REVIEW_WAIVED, STATUS_ABANDONED, STATUS_BLOCKED, STATUS_QUEUED, TASK_ECHO_CHARS,
        TASK_OVERDUE_MS, WAIT_DEFAULT_SECS, WAIT_MAX_SECS,
    };
    use super::{
        check_request_field, request_staleness, startup_admission, startup_label, RequestState,
        SessionRequest, StartupState, MAX_ADMITTED_REQUESTS, MAX_MODEL_BYTES,
        MAX_OUTSTANDING_REQUESTS, MAX_REASON_BYTES, MAX_TERMINAL_REQUESTS,
        REQUEST_PANE_READY_TIMEOUT_MS,
    };
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex, RwLock};
    use std::thread;
    use std::time::Duration;

    fn headless_task() -> Task {
        let mut t = task_at("headless-test", "pending", 1);
        t.mode = "headless".into();
        t
    }

    fn headless_outcome(
        code: i32,
    ) -> Result<crate::headless::HeadlessOutcome, crate::headless::HeadlessError> {
        Ok(crate::headless::HeadlessOutcome {
            result: "CLI result".into(),
            cli_session: "uuid".into(),
            exit_code: Some(code),
            stderr: "stderr tail".into(),
            usage: Some(crate::headless::HeadlessUsage {
                input_tokens: Some(12),
                cost_usd: Some(0.05),
                ..Default::default()
            }),
        })
    }

    #[test]
    fn restart_abandonment_preserves_a_submitted_result() {
        for status in ["in_review", "rework"] {
            let mut task = headless_task();
            task.status = status.into();
            task.result = "submitted findings".into();
            abandon_headless_on_load(std::slice::from_mut(&mut task));
            assert_eq!(task.status, "abandoned");
            assert_eq!(task.result, "submitted findings");
            assert!(task.done_ms.is_some());
        }
        // The brief explicitly requires all open headless states to become
        // abandoned at restart. Preserve the work even though review is closed.
    }

    #[test]
    fn headless_promotion_tolerates_a_task_removed_after_candidate_selection() {
        let (mut shared, _dir) = shared_for_test();
        let emitted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = emitted.clone();
        Arc::get_mut(&mut shared).unwrap().app = Notifier(Some(Box::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        })));
        let mut task = headless_task();
        task.status = STATUS_QUEUED.into();
        shared.tasks.lock().unwrap().push(task.clone());
        shared.connected.lock().unwrap().insert(task.target.clone());
        let weak = Arc::downgrade(&shared);
        shared.set_test_seam(move |label| {
            if label == "drain_pane" {
                // Same replacement boundary as a concurrent set_dir, after
                // selection but before queue promotion takes tasks again.
                weak.upgrade().unwrap().tasks.lock().unwrap().clear();
            }
        });
        shared.drain_pane(&task.target);
        assert!(shared.tasks_snapshot().is_empty());
        assert_eq!(
            emitted.load(Ordering::SeqCst),
            0,
            "a missed promotion must not announce delivery"
        );
        assert!(shared.headless_running.lock().unwrap().is_empty());
        assert!(shared.engine.headless.lock().unwrap().is_empty());
        assert!(shared.delivery.write().is_ok());
        assert!(shared.pane_delivery_lock(&task.target).lock().is_ok());
    }

    #[test]
    fn a_project_switch_waits_for_child_registration_to_finish() {
        let (shared, _dir) = shared_for_test();
        let other = tempfile::tempdir().unwrap();
        let registration = shared.store_gate.read().unwrap();
        let worker = shared.clone();
        let path = other.path().to_path_buf();
        let (arrived_tx, arrived_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let switch = thread::spawn(move || {
            arrived_tx.send(()).unwrap();
            worker.set_dir(path);
            done_tx.send(()).unwrap();
        });
        arrived_rx.recv().unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(100)).is_err());
        drop(registration);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        switch.join().unwrap();
        // The fixture has no live PTY. This is the exact gate held from the
        // source-dir check through run_headless_registered's callback.
    }

    #[test]
    fn headless_exit_is_persisted_to_its_original_brain_after_a_switch() {
        for reviewer in ["", "sess-3"] {
            let (shared, dir) = shared_for_test();
            let other = tempfile::tempdir().unwrap();
            let mut task = headless_task();
            task.reviewer = reviewer.into();
            task.cli_session = "uuid".into();
            super::append_record(
                dir.path(),
                &super::StoreRecord::Task(Box::new(task.clone())),
            )
            .unwrap();
            shared.tasks.lock().unwrap().push(task.clone());
            shared
                .headless_running
                .lock()
                .unwrap()
                .insert(task.id.clone(), task.target.clone());
            shared.set_dir(other.path().into());
            shared.headless_exited_at(dir.path(), &task, headless_outcome(0));
            assert!(shared.tasks_snapshot().is_empty());
            shared.headless_running.lock().unwrap().clear();
            shared.set_dir(dir.path().into());
            let saved = shared.tasks_snapshot().remove(0);
            assert_eq!(
                saved.status,
                if reviewer.is_empty() {
                    "done"
                } else {
                    "in_review"
                }
            );
            assert_eq!(saved.result, "CLI result");
            assert_eq!(saved.exit_code, Some(0));
            assert!(saved.usage.is_some());
        }
    }

    #[test]
    fn a_worker_selected_before_a_switch_cannot_spawn_in_the_new_brain() {
        let (shared, dir) = shared_for_test();
        let other = tempfile::tempdir().unwrap();
        let task = headless_task();
        super::append_record(
            dir.path(),
            &super::StoreRecord::Task(Box::new(task.clone())),
        )
        .unwrap();
        shared.set_dir(other.path().into());
        shared.run_headless_task(&task, dir.path());
        shared.set_dir(dir.path().into());
        let saved = shared.tasks_snapshot().remove(0);
        assert_eq!(saved.status, "pending");
        assert!(saved.cli_session.is_empty());
    }

    #[test]
    fn first_loading_a_project_abandons_unstarted_headless_work_from_previous_app() {
        let (shared, _dir) = shared_for_test();
        let project = tempfile::tempdir().unwrap();
        super::append_record(
            project.path(),
            &super::StoreRecord::Task(Box::new(headless_task())),
        )
        .unwrap();
        shared.set_dir(project.path().into());
        assert_eq!(shared.tasks_snapshot()[0].status, "abandoned");
        let journal = std::fs::read_to_string(project.path().join(super::STORE_FILE)).unwrap();
        shared.set_dir(project.path().into());
        assert_eq!(
            std::fs::read_to_string(project.path().join(super::STORE_FILE)).unwrap(),
            journal
        );
    }

    #[test]
    fn stop_preserves_headless_review_work_after_child_exit() {
        for status in ["in_review", "rework"] {
            let (shared, _dir) = shared_for_test();
            let mut task = headless_task();
            task.status = status.into();
            task.cli_session = "exited-child".into();
            task.result = "submitted work".into();
            shared.tasks.lock().unwrap().push(task);
            shared.set_halted(true);
            let saved = shared.tasks_snapshot().remove(0);
            assert_eq!(saved.status, status);
            assert_eq!(saved.result, "submitted work");
        }
    }

    #[test]
    fn restart_abandonment_is_journaled_only_once() {
        let mut tasks = vec![headless_task()];
        assert_eq!(abandon_headless_on_load(&mut tasks).len(), 1);
        assert!(abandon_headless_on_load(&mut tasks).is_empty());
    }

    #[test]
    fn switching_brains_preserves_a_headless_quiet_reservation() {
        let (shared, dir) = shared_for_test();
        let task = headless_task();
        super::append_record(dir.path(), &super::StoreRecord::Task(Box::new(task))).unwrap();
        shared.set_dir(dir.path().into());
        assert_eq!(shared.tasks_snapshot()[0].status, "pending");
    }

    #[test]
    fn a_headless_quiet_wait_does_not_age_out_of_start_eligibility() {
        let mut task = headless_task();
        age(&mut task, TASK_OVERDUE_MS + 100);
        assert_eq!(task.status, "pending");
        task.cli_session = "started".into();
        age(&mut task, TASK_OVERDUE_MS + 100);
        assert_eq!(task.status, "overdue");
    }

    #[test]
    fn dispatch_schema_defaults_to_pane_delivery() {
        let args: super::DispatchArgs =
            serde_json::from_str(r#"{"target":"sess-2","task":"brief"}"#).unwrap();
        assert!(!args.headless);
        assert_eq!(args.budget_usd, None);
    }

    // ---- effective_headless_budget: conductor-settable, bounded ----

    #[test]
    fn effective_headless_budget_defaults_when_the_conductor_names_none() {
        // $1 failed any real task (a cold-cache first call alone bills $0.17
        // to $0.25, per the headless-measurement fact); $5 leaves headroom.
        assert_eq!(
            effective_headless_budget(None),
            Ok(HEADLESS_BUDGET_DEFAULT_USD)
        );
    }

    #[test]
    fn effective_headless_budget_honours_a_conductor_override() {
        assert_eq!(effective_headless_budget(Some(12.5)), Ok(12.5));
    }

    #[test]
    fn effective_headless_budget_refuses_above_the_ceiling_rather_than_clamping() {
        let err = effective_headless_budget(Some(25.01)).unwrap_err();
        assert!(err.contains("25.00"), "{err}");
        // The ceiling itself is still allowed: refused is strictly above it.
        assert_eq!(
            effective_headless_budget(Some(HEADLESS_BUDGET_CEILING_USD)),
            Ok(HEADLESS_BUDGET_CEILING_USD)
        );
    }

    #[test]
    fn effective_headless_budget_refuses_non_finite_and_non_positive_values() {
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                effective_headless_budget(Some(bad)).is_err(),
                "{bad} should be refused, not defaulted or clamped"
            );
        }
    }

    #[test]
    fn task_renderers_include_execution_metadata() {
        let mut t = headless_task();
        t.budget_usd = Some(7.5);
        apply_headless_exit(&mut t, &headless_outcome(0), 42);
        for text in [render_task(&t), render_task_summary(&t)] {
            assert!(text.contains("mode: headless"));
            assert!(text.contains("exit code: 0"));
            assert!(text.contains("cli_session: uuid"));
            assert!(text.contains("budget: $7.50"));
            assert!(text.contains("input_tokens"));
            assert!(text.contains("cost_usd"));
        }
    }

    #[test]
    fn headless_precheck_accepts_large_multiline_briefs_and_refuses_unsupported_targets() {
        use crate::headless::{LaunchEndpoint, LaunchSpec};
        let mut spec = LaunchSpec::for_session(
            std::path::PathBuf::from("/tmp"),
            "claude".into(),
            vec![],
            None,
            None,
            vec![],
            vec![],
            "sess-2",
            LaunchEndpoint::Shared,
        );
        let long = "line\n".repeat(2000);
        assert!(dispatch_mode_precheck("sess-2", &long, None).is_err());
        assert_eq!(
            dispatch_mode_precheck("sess-2", &long, Some(&spec)).unwrap_err(),
            "refused: sess-2 has no per-session endpoint; restart the pane or send a pane brief"
        );
        spec.endpoint = LaunchEndpoint::Dedicated {
            url: "http://localhost".into(),
            token: "test".into(),
        };
        assert!(dispatch_mode_precheck("sess-2", &long, Some(&spec)).is_ok());
        spec.program = "opencode".into();
        assert!(dispatch_mode_precheck("sess-2", &long, Some(&spec)).is_ok());
        for program in ["codex", "bash"] {
            spec.program = program.into();
            assert!(dispatch_mode_precheck("sess-2", &long, Some(&spec))
                .unwrap_err()
                .contains(program));
        }
        let prompt = dispatch_prompt_raw("sess-1", "id", &long);
        assert!(prompt.contains(&long));
        assert!(prompt.contains("complete_task"));
        assert!(prompt.contains("task_id id"));
    }

    #[test]
    fn headless_quiet_window_requires_connection_and_thirty_seconds() {
        use super::headless_ready;
        assert!(!headless_ready(None, true));
        assert!(!headless_ready(Some(30_000), false));
        assert!(!headless_ready(Some(29_999), true));
        assert!(headless_ready(Some(30_000), true));
        assert!(headless_ready(Some(40_000), true));
        // shared_for_test has no PTY SessionHandle and therefore no last_output.
        // The start path reads that value from the engine and uses this predicate.
    }

    #[test]
    fn headless_success_finishes_through_the_review_contract() {
        for reviewer in ["", "sess-3"] {
            let (shared, _dir) = shared_for_test();
            let mut t = headless_task();
            t.reviewer = reviewer.into();
            shared.tasks.lock().unwrap().push(t.clone());
            shared.headless_exited(&t, headless_outcome(0));
            let saved = shared.tasks_snapshot().remove(0);
            assert_eq!(
                saved.status,
                if reviewer.is_empty() {
                    "done"
                } else {
                    "in_review"
                }
            );
            assert_eq!(saved.done_ms.is_some(), reviewer.is_empty());
            assert_eq!(saved.result, "CLI result");
            assert_eq!(saved.exit_code, Some(0));
            assert_eq!(saved.usage.unwrap().input_tokens, Some(12));
        }
    }

    #[test]
    fn headless_failures_stamp_done_and_preserve_the_reason() {
        use crate::headless::HeadlessError;
        let cases = [
            (headless_outcome(1), "error", "exited 1: stderr tail"),
            (
                Err(HeadlessError::Exited {
                    exit_code: Some(1),
                    message: "Reached maximum budget".into(),
                    stderr: "tail".into(),
                    usage: None,
                }),
                "error",
                "exited 1: Reached maximum budget",
            ),
            (
                Err(HeadlessError::InvalidJson {
                    exit_code: Some(0),
                    error: "bad".into(),
                    stdout: "bad output".into(),
                    stderr: "tail".into(),
                }),
                "error",
                "exited 0: tail",
            ),
            (
                Err(HeadlessError::Timeout {
                    exit_code: None,
                    timeout: Duration::from_millis(HEADLESS_MAX_MS),
                    stderr: "tail".into(),
                }),
                "error",
                "wall-clock cap exceeded",
            ),
            (
                Err(HeadlessError::Cancelled {
                    exit_code: None,
                    usage: None,
                }),
                "cancelled",
                "headless child cancelled",
            ),
            (
                Err(HeadlessError::SessionNotFound("sess-2".into())),
                "cancelled",
                "no live session",
            ),
            (
                Err(HeadlessError::Spawn(std::io::Error::other("spawn failure"))),
                "error",
                "spawn failure",
            ),
        ];
        for (outcome, status, reason) in cases {
            let mut t = headless_task();
            apply_headless_exit(&mut t, &outcome, 42);
            assert_eq!(t.status, status);
            assert_eq!(t.done_ms, Some(42));
            assert!(t.result.contains(reason), "{}", t.result);
        }
    }

    // ---- design section 6's silent-denial mitigation ----

    #[test]
    fn append_denial_note_is_a_no_op_without_denials() {
        assert_eq!(
            append_denial_note("clean result".into(), None),
            "clean result"
        );
        let usage = Usage::default();
        assert_eq!(
            append_denial_note("clean result".into(), Some(&usage)),
            "clean result"
        );
    }

    #[test]
    fn append_denial_note_names_the_refused_tools() {
        let usage = Usage {
            permission_denials: vec!["Bash".into(), "WebFetch".into()],
            ..Default::default()
        };
        assert_eq!(
            append_denial_note("did the work".into(), Some(&usage)),
            "did the work\npermission denials: 2 (Bash, WebFetch)"
        );
        // No result text yet (e.g. building the failure line) still gets a
        // clean note, not a stray leading newline.
        assert_eq!(
            append_denial_note(String::new(), Some(&usage)),
            "permission denials: 2 (Bash, WebFetch)"
        );
    }

    #[test]
    fn a_failed_headless_run_surfaces_which_tools_were_denied() {
        use crate::headless::HeadlessError;
        let mut t = headless_task();
        apply_headless_exit(
            &mut t,
            &Err(HeadlessError::Exited {
                exit_code: Some(1),
                message: "Reached maximum budget".into(),
                stderr: "tail".into(),
                usage: Some(Box::new(Usage {
                    permission_denials: vec!["Bash".into()],
                    ..Default::default()
                })),
            }),
            42,
        );
        assert!(t.result.contains("exited 1: Reached maximum budget"));
        assert!(
            t.result.contains("permission denials: 1 (Bash)"),
            "{}",
            t.result
        );
    }

    #[test]
    fn an_opencode_budget_stop_is_not_reported_as_a_timeout() {
        use crate::headless::HeadlessError;
        let mut t = headless_task();
        apply_headless_exit(
            &mut t,
            &Err(HeadlessError::BudgetExceeded {
                budget_usd: 0.50,
                exit_code: None,
                stderr: String::new(),
                usage: Box::new(Usage {
                    input_tokens: Some(9),
                    output_tokens: Some(14),
                    cost_usd: Some(0.60),
                    events_read: Some(2),
                    ..Default::default()
                }),
            }),
            42,
        );
        assert_eq!(t.status, "error");
        assert_eq!(t.done_ms, Some(42));
        assert!(t.result.contains("opencode budget cap exceeded ($0.50)"));
        assert!(!t.result.contains("wall-clock cap exceeded"));
        let usage = t.usage.unwrap();
        assert_eq!(usage.cost_usd, Some(0.60));
        assert_eq!(usage.events_read, Some(2));
    }

    #[test]
    fn a_completed_headless_run_surfaces_which_tools_were_denied() {
        let (shared, _dir) = shared_for_test();
        let task = headless_task();
        shared.tasks.lock().unwrap().push(task.clone());
        // Go through the on-screen path: the raw temp path is not canonical on
        // Windows, and a mismatch would route the exit to the other-project branch.
        shared.headless_exited(
            &task,
            Ok(crate::headless::HeadlessOutcome {
                result: "did the work".into(),
                cli_session: "uuid".into(),
                exit_code: Some(0),
                stderr: String::new(),
                usage: Some(crate::headless::HeadlessUsage {
                    permission_denials: vec!["Bash".into()],
                    ..Default::default()
                }),
            }),
        );
        let saved = shared.tasks_snapshot().remove(0);
        assert_eq!(saved.status, "done");
        assert!(saved.result.contains("did the work"));
        assert!(
            saved.result.contains("permission denials: 1 (Bash)"),
            "{}",
            saved.result
        );
    }

    #[test]
    fn headless_exit_only_adds_metadata_after_a_child_completed_even_if_review_rejected() {
        for exit_code in [0, 1] {
            let (shared, _dir) = shared_for_test();
            let mut t = headless_task();
            t.reviewer = "sess-3".into();
            shared.tasks.lock().unwrap().push(t.clone());
            shared
                .headless_running
                .lock()
                .unwrap()
                .insert(t.id.clone(), t.target.clone());
            shared.finish_task(&t.target, &t.id, "tool result").unwrap();
            shared
                .review_task("sess-3", &t.id, false, "fix this")
                .unwrap();
            shared.headless_exited(&t, headless_outcome(exit_code));
            let saved = shared.tasks_snapshot().remove(0);
            assert_eq!(saved.status, "rework");
            assert_eq!(saved.result, "tool result");
            assert_eq!(saved.done_ms, None);
            assert_eq!(saved.exit_code, Some(exit_code));
            assert!(saved.usage.is_some());
        }
    }

    #[test]
    fn headless_exit_cannot_resurrect_cancelled_work() {
        let (shared, _dir) = shared_for_test();
        let t = headless_task();
        shared.tasks.lock().unwrap().push(t.clone());
        shared.cancel_tasks(std::slice::from_ref(&t.id), "cancel reason");
        shared.headless_exited(&t, headless_outcome(0));
        let saved = shared.tasks_snapshot().remove(0);
        assert_eq!(saved.status, "cancelled");
        assert_eq!(saved.result, "Cancelled by the conductor: cancel reason");
        assert_eq!(saved.exit_code, Some(0));
    }

    #[test]
    fn loading_abandons_only_open_headless_tasks() {
        let mut tasks = Vec::new();
        for state in [
            "pending",
            "queued",
            "blocked",
            "overdue",
            "in_review",
            "rework",
            "done",
            "error",
            "cancelled",
        ] {
            let mut t = headless_task();
            t.status = state.into();
            tasks.push(t);
        }
        tasks.push(task_at("pane", "pending", 1));
        abandon_headless_on_load(&mut tasks);
        for t in &tasks[..6] {
            assert_eq!(t.status, "abandoned");
            assert!(t.done_ms.is_some());
        }
        assert_eq!(tasks[6].status, "done");
        assert_eq!(tasks[7].status, "error");
        assert_eq!(tasks[8].status, "cancelled");
        assert_eq!(tasks[9].status, "pending");
    }

    #[test]
    fn headless_old_task_records_default_to_pane_mode() {
        let mut value = serde_json::to_value(headless_task()).unwrap();
        for field in ["mode", "exit_code", "cli_session", "usage"] {
            value.as_object_mut().unwrap().remove(field);
        }
        let t: Task = serde_json::from_value(value).unwrap();
        assert_eq!(t.mode, "pane");
        assert_eq!(t.exit_code, None);
        assert!(t.usage.is_none());
    }

    #[test]
    fn headless_queue_promotes_one_task_without_attempting_pty_delivery() {
        let (shared, _dir) = shared_for_test();
        let mut t = headless_task();
        t.status = STATUS_QUEUED.into();
        let mut next = t.clone();
        next.id = "next".into();
        next.ts_ms = 2;
        shared.tasks.lock().unwrap().extend([t.clone(), next]);
        shared.mark_connected(&t.target);
        shared.drain_pane(&t.target);
        let saved = shared.tasks_snapshot();
        assert_eq!(saved[0].status, "pending");
        assert_eq!(saved[1].status, STATUS_QUEUED);
        // No live engine exists here: a submit_to attempt would set error.
    }

    #[test]
    fn headless_child_keeps_occupancy_after_its_task_completes() {
        let (shared, _dir) = shared_for_test();
        let mut t = headless_task();
        t.status = STATUS_QUEUED.into();
        shared.tasks.lock().unwrap().push(t.clone());
        shared
            .headless_running
            .lock()
            .unwrap()
            .insert("older-child".into(), t.target.clone());
        shared.mark_connected(&t.target);
        assert_eq!(shared.tasks_snapshot()[0].status, STATUS_QUEUED);
        shared.headless_running.lock().unwrap().clear();
        shared.drain_pane(&t.target);
        assert_eq!(shared.tasks_snapshot()[0].status, "pending");
    }

    #[derive(Default)]
    struct HeadlessKillProbe {
        terminated: AtomicBool,
        killed: AtomicBool,
    }
    impl crate::headless::ProcessTree for HeadlessKillProbe {
        fn terminate(&self) -> std::io::Result<()> {
            self.terminated.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn kill(&self) -> std::io::Result<()> {
            self.killed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn cancel_and_halt_reach_registered_headless_process_trees() {
        for halt in [false, true] {
            let (shared, _dir) = shared_for_test();
            let mut t = headless_task();
            t.status = "blocked".into();
            shared.tasks.lock().unwrap().push(t.clone());
            shared
                .headless_running
                .lock()
                .unwrap()
                .insert(t.id.clone(), t.target.clone());
            let probe = Arc::new(HeadlessKillProbe::default());
            shared.engine.headless.lock().unwrap().insert(
                "uuid".into(),
                crate::ActiveHeadless {
                    pane_id: t.target.clone(),
                    tree: probe.clone(),
                    cancellation: Arc::new(crate::HeadlessCancellation::default()),
                },
            );
            let started = std::time::Instant::now();
            if halt {
                shared.set_halted(true);
            } else {
                shared.cancel_tasks(std::slice::from_ref(&t.id), "stop");
            }
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "cancel must not wait for the ten-second grace"
            );
            assert!(probe.terminated.load(Ordering::SeqCst));
            let deadline = std::time::Instant::now() + Duration::from_secs(11);
            while !probe.killed.load(Ordering::SeqCst) {
                assert!(std::time::Instant::now() < deadline);
                thread::sleep(Duration::from_millis(10));
            }
            // No actual wait thread exists in this fixture to remove the
            // completed registry entry, unlike run_headless_registered.
            assert!(shared
                .engine
                .headless
                .lock()
                .unwrap()
                .values()
                .all(|child| child.cancellation.requested.load(Ordering::Acquire)));
            assert_eq!(shared.tasks_snapshot()[0].status, "cancelled");
            // Real PTY close/Stop IPC cannot run in shared_for_test, but both
            // SessionManager close paths call this same process-tree terminator.
        }
    }

    #[test]
    fn a_free_pane_carries_no_busy_marker() {
        assert_eq!(busy_label(None), "");
    }

    // ---- done_ms: when a task actually finished ----
    //
    // These exist because the UI used `ts_ms` for this and `ts_ms` never moves
    // off the dispatch time. Reading it as a finish time made every task in the
    // store look like it had just completed, which is what made a restart
    // announce the entire history at once.

    /// Dispatch time and finish time must be able to disagree, because the
    /// whole bug was code that assumed they could not.
    const DISPATCHED_AT: u64 = 1_000;
    const FINISHED_AT: u64 = 9_000;

    fn dispatched_task(reviewer: &str) -> Vec<Task> {
        vec![Task {
            id: "abc123".into(),
            from: "sess-1".into(),
            target: "sess-2".into(),
            task: "audit the parser".into(),
            status: "pending".into(),
            result: String::new(),
            ts_ms: DISPATCHED_AT,
            reviewer: reviewer.into(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            done_ms: None,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        }]
    }

    #[test]
    fn a_live_task_has_no_finish_time() {
        let tasks = dispatched_task("");
        assert_eq!(
            tasks[0].done_ms, None,
            "a task that has not finished must not claim a finish time"
        );
    }

    #[test]
    fn an_unreviewed_task_is_stamped_when_its_result_lands() {
        let mut tasks = dispatched_task("");
        finish_pending(&mut tasks, "sess-2", "abc123", "the report", FINISHED_AT).unwrap();

        assert_eq!(tasks[0].status, "done");
        assert_eq!(tasks[0].done_ms, Some(FINISHED_AT));
        assert_eq!(
            tasks[0].ts_ms, DISPATCHED_AT,
            "stamping the finish must not disturb the dispatch time"
        );
    }

    #[test]
    fn submitting_for_review_is_not_finishing() {
        // The case that makes a separate field necessary rather than reusing
        // ts_ms: the work exists, but nobody has signed it off.
        let mut tasks = dispatched_task("sess-3");
        finish_pending(&mut tasks, "sess-2", "abc123", "the report", FINISHED_AT).unwrap();

        assert_eq!(tasks[0].status, "in_review");
        assert_eq!(
            tasks[0].done_ms, None,
            "in_review is not finished, so it must carry no finish time"
        );
    }

    #[test]
    fn sign_off_is_what_finishes_reviewed_work() {
        let mut tasks = dispatched_task("sess-3");
        finish_pending(&mut tasks, "sess-2", "abc123", "the report", FINISHED_AT).unwrap();
        review_pending(&mut tasks, "sess-3", "abc123", true, "correct", 12_000).unwrap();

        assert_eq!(tasks[0].status, "done");
        assert_eq!(
            tasks[0].done_ms,
            Some(12_000),
            "reviewed work finishes when the reviewer signs off, not when it was submitted"
        );
    }

    #[test]
    fn a_rejected_review_leaves_the_task_unfinished() {
        let mut tasks = dispatched_task("sess-3");
        finish_pending(&mut tasks, "sess-2", "abc123", "first attempt", FINISHED_AT).unwrap();
        review_pending(&mut tasks, "sess-3", "abc123", false, "untested", 12_000).unwrap();

        assert_eq!(tasks[0].status, "rework");
        assert_eq!(
            tasks[0].done_ms, None,
            "rework is live again, so it must not carry a finish time"
        );
    }

    #[test]
    fn a_delivery_failure_is_a_finish() {
        let mut tasks = dispatched_task("");
        assert!(mark_pending_error(&mut tasks, "abc123", FINISHED_AT));

        assert_eq!(tasks[0].status, "error");
        assert_eq!(
            tasks[0].done_ms,
            Some(FINISHED_AT),
            "an errored task is terminal, and the UI has to be able to date it"
        );
    }

    #[test]
    fn a_task_from_a_previous_run_loads_without_a_finish_time() {
        // Every task already in brain.jsonl predates this field. They must load
        // rather than break the store, and None is the honest answer for a
        // finish time that was never recorded.
        let stored = r#"{"id":"old1","from":"sess-1","target":"sess-2","task":"t","status":"done","result":"r","ts_ms":5}"#;
        let task: Task = serde_json::from_str(stored).expect("an older task must still load");

        assert_eq!(task.status, "done");
        assert_eq!(task.done_ms, None);
    }

    #[test]
    fn a_pane_past_the_overdue_window_is_called_out_not_just_timed() {
        // Both strings carry the same number. Only one tells a conductor to
        // stop waiting, which is the whole point: a silent pane used to look
        // exactly like an idle one and got dispatched to again.
        let working = busy_label(Some(TASK_OVERDUE_MS - 1));
        let stuck = busy_label(Some(TASK_OVERDUE_MS + 1));

        assert!(working.contains("busy"));
        assert!(!working.contains("OVERDUE"));
        assert!(stuck.contains("OVERDUE"));
        assert!(stuck.contains("may be stuck"));
    }

    #[test]
    fn durations_read_at_a_glance() {
        assert_eq!(human_ms(0), "0s");
        assert_eq!(human_ms(45 * 1000), "45s");
        assert_eq!(human_ms(90 * 1000), "1m");
        assert_eq!(human_ms(45 * 60 * 1000), "45m");
        assert_eq!(human_ms(3 * 60 * 60 * 1000 + 7 * 60 * 1000), "3h07m");
    }

    fn task_at(id: &str, status: &str, ts_ms: u64) -> Task {
        Task {
            id: id.into(),
            from: "sess-1".into(),
            target: "sess-2".into(),
            task: "audit the parser".into(),
            status: status.into(),
            result: String::new(),
            ts_ms,
            done_ms: None,
            reviewer: String::new(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        }
    }

    #[test]
    fn a_listing_never_drops_an_open_task() {
        // "What am I still waiting on" is the question this tool exists to
        // answer, so windowing must never cost an open task.
        let mut tasks: Vec<Task> = (0..RECENT_FINISHED as u64 * 3)
            .map(|i| task_at(&format!("done{i}"), "done", i))
            .collect();
        tasks.push(task_at("open1", "pending", 999));
        tasks.push(task_at("open2", "overdue", 1000));

        let (shown, dropped) = select_tasks(tasks, false, "");

        let ids: Vec<&str> = shown.iter().map(|t| t.id.as_str()).collect();
        assert!(ids.contains(&"open1"), "pending task was dropped");
        assert!(ids.contains(&"open2"), "overdue task was dropped");
        assert_eq!(shown.len(), 2 + RECENT_FINISHED);
        assert_eq!(dropped, RECENT_FINISHED * 3 - RECENT_FINISHED);
    }

    #[test]
    fn a_listing_keeps_the_newest_finished_tasks() {
        let tasks: Vec<Task> = (0..RECENT_FINISHED as u64 + 5)
            .map(|i| task_at(&format!("t{i}"), "done", i))
            .collect();

        let (shown, dropped) = select_tasks(tasks, false, "");

        assert_eq!(dropped, 5);
        let oldest_kept = shown.iter().map(|t| t.ts_ms).min().unwrap();
        assert_eq!(oldest_kept, 5, "kept the oldest instead of the newest");
    }

    #[test]
    fn include_all_and_status_bypass_the_window() {
        let tasks: Vec<Task> = (0..RECENT_FINISHED as u64 + 5)
            .map(|i| task_at(&format!("t{i}"), "done", i))
            .collect();
        let total = tasks.len();

        let (all, dropped) = select_tasks(tasks.clone(), true, "");
        assert_eq!(all.len(), total);
        assert_eq!(dropped, 0);

        let (none, _) = select_tasks(tasks, false, "pending");
        assert!(none.is_empty(), "status filter must not invent matches");
    }

    #[test]
    fn a_listing_abbreviates_the_brief_but_never_the_result() {
        // The conductor wrote the brief and still has it. Replaying every
        // prompt is what pushed this response past the tool's size limit.
        let long_brief = "b".repeat(TASK_ECHO_CHARS * 4);
        let long_result = "r".repeat(4000);
        let mut t = task_at("abc", "done", 0);
        t.task = long_brief.clone();
        t.result = long_result.clone();

        let summary = render_task_summary(&t);

        assert!(!summary.contains(&long_brief), "brief was echoed in full");
        assert!(summary.contains("..."), "truncation was not marked");
        assert!(summary.contains(&long_result), "result must survive whole");
        assert!(
            render_task(&t).contains(&long_brief),
            "single lookup stays full"
        );
    }

    #[test]
    fn dispatch_prompt_is_single_line_and_includes_completion_contract() {
        let prompt = dispatch_prompt("sess-1", "abc123", "audit this\r\nthen report");

        assert!(!prompt.contains(['\r', '\n']));
        assert!(prompt.contains("audit this then report"));
        assert!(prompt.contains("task_id \"abc123\""));
    }

    #[test]
    fn an_injection_within_the_limit_survives_the_observed_truncation() {
        // The property the limit buys, stated as the corruption itself:
        // replay the measured mechanism (every complete leading 1 KiB chunk is
        // dropped, only the trailing partial chunk lands) and require the whole
        // injection back. An earlier attempt put an integrity *footer* in the
        // prompt instead; this test is what killed it. The surviving tail is
        // `len % 1024` bytes, which can be a handful, so no footer of any
        // length is guaranteed to arrive. Only staying under a chunk is.
        let task = "x".repeat(800);
        let prompt = dispatch_prompt("sess-1", "abc123", &task);
        assert!(injection_overage(&prompt).is_none(), "fixture is too long");

        let bytes = prompt.as_bytes();
        let survived = &bytes[(bytes.len() / 1024) * 1024..];

        assert_eq!(
            String::from_utf8_lossy(survived),
            prompt,
            "an injection under one chunk must lose nothing"
        );
    }

    #[test]
    fn the_limit_bites_at_exactly_one_whole_chunk() {
        // At 1024 there is one complete leading chunk and it is the one that
        // gets dropped, so the boundary is `>=`. Asserted directly because an
        // off-by-one here is invisible until a brief silently loses its head.
        assert_eq!(injection_overage(&"x".repeat(1023)), None);
        assert_eq!(injection_overage(&"x".repeat(1024)), Some(1));
        assert_eq!(injection_overage(&"x".repeat(1030)), Some(7));
    }

    #[test]
    fn the_gate_refuses_an_oversized_brief_but_reports_the_target_first() {
        // Proves `dispatch_precheck`'s own refusal ordering and its flat
        // `MAX_INJECTION_BYTES` bound, not the live dispatch path: production
        // (`dispatch_task_mode`) always calls `dispatch_precheck` with
        // `injection = ""` and checks the real, per-target byte limit itself
        // right after via `oversize_refusal_at`. See `dispatch_precheck`'s
        // doc comment for why this parameter is still real rather than
        // hardcoded here.
        let long = dispatch_prompt("sess-1", "abc123", &"x".repeat(2000));

        let err = dispatch_precheck(false, "sess-1", "sess-2", true, &long).unwrap_err();
        assert!(err.contains("too long to deliver intact"), "{err}");

        // Both are wrong here. The target is the one the conductor can act on
        // without rewriting anything, so it wins.
        let err = dispatch_precheck(false, "sess-1", "sess-2", false, &long).unwrap_err();
        assert!(err.contains("no live session"), "{err}");
    }

    /// A `Shared` with no live sessions and a scratch store.
    ///
    /// Possible only because of the `Notifier` seam: `Shared` used to hold an
    /// `AppHandle`, which cannot exist outside a running app, so every policy
    /// on a `Shared` method could only be verified by reading it. The `TempDir`
    /// is returned because dropping it would delete the store mid-test.
    fn shared_for_test() -> (Arc<Shared>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let shared = Arc::new(Shared {
            app: Notifier::silent(),
            loaded_dirs: Mutex::new(HashSet::from([dir.path().canonicalize().unwrap()])),
            store_gate: RwLock::new(()),
            dir: Mutex::new(dir.path().canonicalize().unwrap()),
            // Storage, not a project. A fixture that used its temp directory
            // as both hid exactly the confusion this field exists to end, so
            // a test that wants a selected project calls
            // `set_selected_project` and says so.
            project: Mutex::new(None),
            entries: Mutex::new(Vec::new()),
            sessions: Mutex::new(Vec::new()),
            name_to_room: Mutex::new(HashMap::new()),
            engine: Arc::new(crate::SessionManager::default()),
            conductor: Mutex::new(Some("sess-1".to_string())),
            connected: Mutex::new(HashSet::new()),
            pane_contact: Mutex::new(HashMap::new()),
            halted: Mutex::new(false),
            tasks: Mutex::new(Vec::new()),
            delivery: RwLock::new(()),
            pane_delivery: Mutex::new(HashMap::new()),
            requests: Mutex::new(super::RequestStore::default()),
            request_panes: Mutex::new(HashMap::new()),
            allocator: Mutex::new(super::Allocator::default()),
            project_epoch: std::sync::atomic::AtomicU64::new(0),
            conductor_epoch: std::sync::atomic::AtomicU64::new(0),
            pane_generation: Mutex::new(HashMap::new()),
            pane_room_generation: Mutex::new(HashMap::new()),
            headless_running: Mutex::new(HashMap::new()),
            headless_reported: Mutex::new(HashSet::new()),
            test_seam: Mutex::new(None),
        });
        // `app` owns the runtime the handle points at, so it has to outlive the
        // handle. Leaking it is cheaper than threading it through every caller
        // and this is a test process that is about to exit.

        (shared, dir)
    }

    #[test]
    fn the_target_limit_counts_the_complete_utf8_dispatch_wrapper() {
        let wrapper = dispatch_prompt("sess-1", "a".repeat(32).as_str(), "");
        let room = crate::pane_input::CODEX_LINUX_MAX_BYTES - wrapper.len();
        let brief = "é".repeat(room / 2) + &"x".repeat(room % 2);
        let prompt = dispatch_prompt("sess-1", "a".repeat(32).as_str(), &brief);
        assert_eq!(prompt.len(), 8192);
        assert!(super::oversize_refusal_at(&prompt, 8192).is_none());
        assert!(super::oversize_refusal_at(&(prompt.clone() + "x"), 8192).is_some());
        assert!(super::oversize_refusal_at(&prompt, 1023).is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn production_dispatch_admits_only_the_current_targets_complete_byte_limit() {
        use crate::tests::RecordingPane;
        for program in ["codex", "opencode", "claude", "unknown"] {
            for unicode in [false, true] {
                let (shared, _dir) = shared_for_test();
                let pane = RecordingPane::new(&shared.engine, "sess-2", program);
                let cap = shared.engine.prompt_limit("sess-2");
                let room = cap - dispatch_prompt("sess-1", &"a".repeat(32), "").len();
                let brief = if unicode {
                    "é".repeat(room / 2) + &"x".repeat(room % 2)
                } else {
                    "x".repeat(room)
                };
                let error = shared
                    .dispatch_task("sess-1", "sess-2", &(brief.clone() + "x"), "none")
                    .unwrap_err();
                assert!(error.contains("1 bytes too long"), "{error}");
                assert_eq!(shared.dispatch_capacity().in_flight, 0);
                assert!(shared.tasks_from("sess-1").is_empty());
                assert!(pane.bytes.lock().unwrap().is_empty());

                let outcome = shared
                    .dispatch_task("sess-1", "sess-2", &brief, "none")
                    .unwrap();
                assert!(outcome.delivered);
                let prompt = dispatch_prompt("sess-1", &outcome.task_id, &brief);
                assert_eq!(prompt.len(), cap);
                let wire = crate::pane_input::frame(program, &prompt);
                let got = pane.bytes.lock().unwrap();
                assert!(got.starts_with(wire.as_bytes()));
                assert!(got[wire.len()..].is_empty() || &got[wire.len()..] == b"\r");
                assert_eq!(shared.dispatch_capacity().in_flight, 1);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn production_dispatch_is_refused_at_the_in_flight_cap_and_types_nothing() {
        // Through `dispatch_task` itself, not `enqueue_within_cap`: the live
        // target is what lets the call get past the liveness precheck and
        // the dead-pane sweep to the cap. The open tasks all sit on the one
        // live pane so that sweep leaves them alone; none is `queued`, so
        // the per-pane queue cap is not what refuses.
        use crate::tests::RecordingPane;
        let (shared, _dir) = shared_for_test();
        let pane = RecordingPane::new(&shared.engine, "sess-2", "claude");
        shared.mutate_and_journal(|tasks| {
            let records: Vec<_> = (0..MAX_IN_FLIGHT)
                .map(|i| task_at(&format!("open-{i}"), "pending", i as u64))
                .collect();
            tasks.extend(records.clone());
            ((), records)
        });

        let refusal = shared
            .dispatch_task("sess-1", "sess-2", "one more", "none")
            .unwrap_err();
        assert!(refusal.contains("capacity is full"), "{refusal}");
        assert_eq!(shared.tasks_from("sess-1").len(), MAX_IN_FLIGHT);
        assert!(pane.bytes.lock().unwrap().is_empty());

        // Cancelling one open task is enough for the next dispatch.
        shared.cancel_tasks(&["open-0".to_string()], "no longer needed");
        let outcome = shared
            .dispatch_task("sess-1", "sess-2", "one more", "none")
            .unwrap();
        assert!(
            !outcome.delivered,
            "the pane is still occupied, so it queues"
        );
        assert_eq!(shared.dispatch_capacity().in_flight, MAX_IN_FLIGHT);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn production_retarget_and_final_write_recheck_the_destination_limit() {
        use crate::tests::RecordingPane;
        let (shared, _dir) = shared_for_test();
        let codex = RecordingPane::new(&shared.engine, "sess-2", "codex");
        let other = RecordingPane::new(&shared.engine, "sess-3", "opencode");
        let outcome = shared
            .dispatch_task("sess-1", "sess-2", &"x".repeat(2000), "none")
            .unwrap();
        assert!(outcome.delivered);
        assert!(matches!(
            shared.reassign_task("sess-1", &outcome.task_id, Some("sess-3"), None),
            Err(ReassignError::Oversized(_))
        ));
        assert_eq!(shared.tasks_from("sess-1")[0].target, "sess-2");
        assert!(!shared.engine.submit_to("sess-3", &"x".repeat(2000)));
        assert!(!shared.engine.submit_to("sess-2", &"x".repeat(8193)));
        assert!(other.bytes.lock().unwrap().is_empty());
        assert!(!codex.bytes.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retarget_guard_measures_what_actually_gets_delivered_when_the_dispatcher_changes() {
        // A reviewer flagged this guard measuring `caller` while both
        // delivery sites read `task.from`, on the theory that `task.from`
        // stays the original dispatcher and the two could disagree when
        // `caller`'s id is a different length. That is not what happens:
        // `reassign_pending` overwrites `t.from = caller` in this exact
        // branch (target reassignment) whenever they differ, so by the time
        // either delivery site reads `task.from`, it already equals
        // `caller`. Confirmed empirically before writing this test: a small
        // reassigned brief embeds the *new* caller's id, not the original
        // dispatcher's.
        //
        // This test proves the guard is measuring the right thing precisely
        // by using ids of different lengths ("sess-1" dispatches, "sess-10"
        // retargets) sized so the *pre-mutation* `task.from`-built prompt
        // would land exactly at the destination's limit while the
        // `caller`-built one (== what actually gets typed) exceeds it by
        // one byte. A guard that measured `task.from` here, as the
        // now-reverted change did, would wrongly admit this and then have
        // the real write silently refuse it.
        use crate::tests::RecordingPane;
        let (shared, _dir) = shared_for_test();
        let _origin = RecordingPane::new(&shared.engine, "sess-2", "codex");
        let destination = RecordingPane::new(&shared.engine, "sess-3", "codex");

        let placeholder_id = "a".repeat(32); // matches the real uuid::simple() length
        let base_len = dispatch_prompt("sess-1", &placeholder_id, "").len();
        let task = "x".repeat(crate::pane_input::CODEX_LINUX_MAX_BYTES - base_len);

        let outcome = shared
            .dispatch_task("sess-1", "sess-2", &task, "none")
            .unwrap();
        assert!(outcome.delivered);
        assert_eq!(
            dispatch_prompt("sess-1", &outcome.task_id, &task).len(),
            crate::pane_input::CODEX_LINUX_MAX_BYTES,
            "fixture must land exactly at the limit when built from the original dispatcher"
        );
        assert_eq!(
            dispatch_prompt("sess-10", &outcome.task_id, &task).len(),
            crate::pane_input::CODEX_LINUX_MAX_BYTES + 1,
            "fixture must exceed the limit by exactly one byte when built from the new caller"
        );

        // "sess-10" retargets a task originally dispatched by "sess-1", to a
        // brief that only fits under "sess-1"'s (shorter) wrapper. Because
        // retargeting also hands the dispatcher role to "sess-10"
        // (`reassign_pending`), what is actually about to be typed is the
        // longer, over-limit wrapper, and the guard must refuse it.
        assert!(matches!(
            shared.reassign_task("sess-10", &outcome.task_id, Some("sess-3"), None),
            Err(ReassignError::Oversized(_))
        ));
        assert_eq!(
            shared.tasks_from("sess-1")[0].target,
            "sess-2",
            "refused retarget must not move the task"
        );
        assert!(
            destination.bytes.lock().unwrap().is_empty(),
            "a refused retarget must write nothing"
        );
    }

    #[test]
    fn a_refused_dispatch_charges_nothing_and_records_nothing() {
        // The property the whole gate rests on, and the one a reviewer caught
        // as untested: refusal happens before *any* mutation. Move
        // `dispatch_precheck` below `enqueue_within_cap` and this fails,
        // while every pure test above stays green.
        let (shared, _dir) = shared_for_test();

        let err = shared
            .dispatch_task("sess-1", "sess-2", "audit the parser", "")
            .expect_err("no session is live in this fixture");
        assert!(err.contains("no live session"), "{err}");

        assert!(
            shared.tasks_from("sess-1").is_empty(),
            "a refused dispatch left a task the conductor can never collect"
        );
        assert_eq!(
            shared.dispatch_capacity().in_flight,
            0,
            "a refused dispatch took a slot"
        );
    }

    /// Fill the app to `MAX_IN_FLIGHT` with one pending task per distinct
    /// target, so the separate per-pane queue cap is never what refuses.
    /// Written straight into the list: admission itself is what the tests
    /// using this are about to exercise.
    fn fill_in_flight(shared: &Shared) {
        shared.mutate_and_journal(|tasks| {
            let records: Vec<_> = (0..MAX_IN_FLIGHT)
                .map(|i| {
                    let mut task = task_at(&format!("open-{i}"), "pending", i as u64);
                    task.target = format!("sess-open-{i}");
                    task
                })
                .collect();
            tasks.extend(records.clone());
            ((), records)
        });
    }

    fn set_status(shared: &Shared, id: &str, status: &str) {
        shared.mutate_and_journal(|tasks| {
            let t = tasks.iter_mut().find(|t| t.id == id).unwrap();
            t.status = status.to_string();
            ((), vec![t.clone()])
        });
    }

    #[test]
    fn in_flight_counts_queued_and_running_work_and_nothing_else() {
        for status in [
            "pending",
            "overdue",
            "rework",
            STATUS_BLOCKED,
            STATUS_QUEUED,
        ] {
            assert!(is_in_flight(status), "{status} holds a slot");
        }
        // `in_review` is open but holds no slot; see `is_in_flight`.
        for status in ["in_review", "done", "cancelled", "error", STATUS_ABANDONED] {
            assert!(!is_in_flight(status), "{status} must not hold a slot");
        }
        // Every status that holds a slot is one `abandon_lost` settles when
        // its pane dies. If a new open status is added and counted here
        // without that, a dead pane could hold a slot forever.
        for status in [
            "pending",
            "overdue",
            "rework",
            STATUS_BLOCKED,
            STATUS_QUEUED,
        ] {
            let mut tasks = vec![task_at("t1", status, 0)];
            abandon_lost(&mut tasks, &[], 1);
            assert_eq!(in_flight_count(&tasks), 0, "{status} outlived its pane");
        }
    }

    #[test]
    fn in_flight_slots_are_settled_by_an_app_restart() {
        // The other half of "nothing to reset": no counted status survives
        // the load-time recovery, so a restart never starts with slots held
        // by a previous run's panes.
        let mut tasks: Vec<_> = [
            "pending",
            "overdue",
            "rework",
            STATUS_BLOCKED,
            STATUS_QUEUED,
        ]
        .into_iter()
        .enumerate()
        .flat_map(|(i, status)| {
            let pane = task_at(&format!("p{i}"), status, i as u64);
            let mut headless = task_at(&format!("h{i}"), status, i as u64);
            headless.mode = "headless".into();
            [pane, headless]
        })
        .collect();
        assert_eq!(in_flight_count(&tasks), 10);
        super::recover_pane_tasks_on_load(&mut tasks, 1);
        abandon_headless_on_load(&mut tasks);
        assert_eq!(in_flight_count(&tasks), 0);
    }

    #[test]
    fn dispatch_is_refused_at_the_in_flight_cap_and_admitted_again_once_a_task_finishes() {
        let (shared, dir) = shared_for_test();
        assert_eq!(shared.dispatch_capacity(), DispatchCapacity::of(&[]));
        fill_in_flight(&shared);
        assert_eq!(
            serde_json::to_value(shared.dispatch_capacity()).unwrap(),
            serde_json::json!({"in_flight": 40, "limit": 40, "free": 0})
        );
        let before = std::fs::read(dir.path().join("brain.jsonl")).unwrap();

        let refusal = shared
            .enqueue_within_cap("extra-target", |_| {
                panic!("a refusal must not build a task")
            })
            .unwrap_err();
        assert!(
            refusal.contains("40 tasks are queued or running and the limit is 40. A slot"),
            "{refusal}"
        );
        assert!(refusal.contains("frees by itself"), "{refusal}");
        for tool in ["wait_for_tasks", "answer_question", "cancel_task"] {
            assert!(refusal.contains(tool), "{tool} missing: {refusal}");
        }
        assert!(!refusal.contains("  "), "a run of spaces: {refusal:?}");
        assert!(
            !refusal.to_lowercase().contains("reset"),
            "nothing here is a human's to reset: {refusal}"
        );
        assert_eq!(shared.tasks.lock().unwrap().len(), MAX_IN_FLIGHT);
        assert_eq!(
            std::fs::read(dir.path().join("brain.jsonl")).unwrap(),
            before,
            "a refusal journalled something"
        );

        // One task finishing is the whole renewal: no reset, no Resume.
        set_status(&shared, "open-0", "done");
        assert_eq!(shared.dispatch_capacity().free, 1);
        shared
            .enqueue_within_cap("extra-target", |_| task_at("admitted", "pending", 100))
            .unwrap();
        assert_eq!(shared.dispatch_capacity().free, 0);
        assert!(shared
            .enqueue_within_cap("one-more", |_| panic!("the cap is full again"))
            .is_err());
    }

    #[test]
    fn more_than_the_cap_can_be_dispatched_over_a_run_as_long_as_tasks_finish() {
        // The complaint the lifetime allowance earned: the 41st dispatch of
        // an app run was refused however little was still open.
        let (shared, _dir) = shared_for_test();
        for i in 0..MAX_IN_FLIGHT * 3 {
            let id = format!("serial-{i}");
            shared
                .enqueue_within_cap("sess-2", |_| task_at(&id, "pending", i as u64))
                .unwrap_or_else(|refusal| panic!("dispatch {i} refused: {refusal}"));
            set_status(&shared, &id, "done");
        }
        assert_eq!(shared.tasks.lock().unwrap().len(), MAX_IN_FLIGHT * 3);
        assert_eq!(shared.dispatch_capacity().in_flight, 0);
    }

    #[test]
    fn submitted_work_awaiting_review_holds_no_in_flight_slot() {
        let (shared, _dir) = shared_for_test();
        fill_in_flight(&shared);
        set_status(&shared, "open-0", "in_review");
        assert_eq!(shared.dispatch_capacity().free, 1);
        shared
            .enqueue_within_cap("extra-target", |_| task_at("admitted", "pending", 100))
            .unwrap();

        // A rejection is not an admission, so it is never refused, and it
        // can leave more than the limit open. `free` must not underflow, and
        // new dispatch stays refused until the count falls back under.
        set_status(&shared, "open-0", "rework");
        assert_eq!(
            shared.dispatch_capacity(),
            DispatchCapacity {
                in_flight: MAX_IN_FLIGHT + 1,
                limit: MAX_IN_FLIGHT,
                free: 0
            }
        );
        let refusal = shared
            .enqueue_within_cap("one-more", |_| panic!("over the cap"))
            .unwrap_err();
        assert!(
            refusal.contains("41 tasks are queued or running"),
            "the refusal reports the real count: {refusal}"
        );
    }

    #[test]
    fn stop_frees_in_flight_slots_by_cancelling_and_resume_needs_no_renewal() {
        let (shared, _dir) = shared_for_test();
        fill_in_flight(&shared);
        assert_eq!(shared.dispatch_capacity().free, 0);

        shared.set_halted(true);
        assert_eq!(
            shared.dispatch_capacity().in_flight,
            0,
            "Stop cancels pending work, which is what frees its slots"
        );
        shared.set_halted(false);
        assert_eq!(shared.dispatch_capacity().free, MAX_IN_FLIGHT);
    }

    #[test]
    fn stop_leaves_a_running_pane_task_holding_its_slot() {
        // Stop does not cancel work a pane already holds past `pending`
        // (it cannot unsend it), so those slots stay taken across
        // Stop and Resume: Resume renews nothing by itself any more.
        let (shared, _dir) = shared_for_test();
        fill_in_flight(&shared);
        set_status(&shared, "open-0", "overdue");
        set_status(&shared, "open-1", STATUS_BLOCKED);
        shared.set_halted(true);
        shared.set_halted(false);
        assert_eq!(shared.dispatch_capacity().in_flight, 2);
    }

    #[test]
    fn concurrent_admissions_cannot_overrun_the_in_flight_cap() {
        // One slot free, two dispatches. The first is parked at the seam
        // inside `enqueue_within_cap`, which is after it took the `tasks`
        // lock and before it counted or pushed. The second is started only
        // then, so it has every chance to read the count while the first
        // has not yet pushed. If the cap were ever checked outside that
        // lock hold, the second would see a free slot here and both would
        // be admitted once the first is released.
        let (shared, _dir) = shared_for_test();
        fill_in_flight(&shared);
        set_status(&shared, "open-0", "done");

        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let first_hit = std::sync::atomic::AtomicBool::new(true);
        shared.set_test_seam(move |label| {
            if label == "enqueue_within_cap"
                && first_hit.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                let _ = arrived_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
        });

        let first = thread::spawn({
            let shared = shared.clone();
            move || shared.enqueue_within_cap("target-0", |_| task_at("race-0", "pending", 0))
        });
        arrived_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the first dispatch never reached the seam");

        let (second_done_tx, second_done_rx) = std::sync::mpsc::channel();
        let second = thread::spawn({
            let shared = shared.clone();
            move || {
                let outcome =
                    shared.enqueue_within_cap("target-1", |_| task_at("race-1", "pending", 1));
                let _ = second_done_tx.send(());
                outcome
            }
        });
        assert!(
            second_done_rx
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "the second dispatch was decided while the first still held the tasks lock"
        );

        release_tx.send(()).unwrap();
        let outcomes = [first.join().unwrap(), second.join().unwrap()];
        assert!(outcomes[0].is_ok(), "the first took the last slot");
        assert!(outcomes[1].is_err(), "the second found it taken");
        assert_eq!(shared.dispatch_capacity().in_flight, MAX_IN_FLIGHT);
    }

    #[test]
    fn reviving_an_abandoned_task_is_refused_at_the_in_flight_cap_but_retargeting_is_not() {
        let live = vec!["sess-2".to_string(), "sess-9".to_string()];
        let mut tasks: Vec<_> = (0..MAX_IN_FLIGHT)
            .map(|i| task_at(&format!("open-{i}"), "pending", i as u64))
            .collect();
        tasks.push(task_at("lost", STATUS_ABANDONED, 0));

        let refused =
            reassign_pending(&mut tasks, "lost", "sess-1", Some("sess-9"), None, &live, 5);
        assert!(matches!(refused, Err(ReassignError::CapacityFull(n)) if n == MAX_IN_FLIGHT));
        assert_eq!(tasks.last().unwrap().status, STATUS_ABANDONED);
        assert_eq!(tasks.last().unwrap().target, "sess-2");

        // An open task already holds its slot: moving it adds nothing.
        let moved = reassign_pending(
            &mut tasks,
            "open-0",
            "sess-1",
            Some("sess-9"),
            None,
            &live,
            5,
        )
        .unwrap();
        assert_eq!(moved.target, "sess-9");
        assert_eq!(in_flight_count(&tasks), MAX_IN_FLIGHT);

        // With a slot free, the same revival goes through.
        tasks[1].status = "done".into();
        let revived =
            reassign_pending(&mut tasks, "lost", "sess-1", Some("sess-9"), None, &live, 5).unwrap();
        assert_eq!(revived.status, "pending");
        assert_eq!(in_flight_count(&tasks), MAX_IN_FLIGHT);
    }

    #[test]
    fn the_roster_reports_capacity_even_without_sessions() {
        let (shared, _dir) = shared_for_test();
        let handler = BrainHandler::new(shared.clone());
        let roster = handler.list_sessions();
        assert!(
            roster.contains("0 of 40 tasks queued or running, 40 free"),
            "{roster}"
        );
        assert!(roster.contains("this project"), "{roster}");
        assert!(roster.contains("frees by itself"), "{roster}");
        assert!(!roster.to_lowercase().contains("reset"), "{roster}");
        assert!(roster.contains("No live sessions."), "{roster}");
    }

    #[test]
    fn a_realistic_brief_is_refused_with_a_move_the_conductor_can_make() {
        // Sized from the measurement that started this: the 2645-byte dispatch
        // that reached an opencode pane missing its first 2048 bytes. That one
        // now refuses instead of arriving half-eaten.
        let prompt = dispatch_prompt("sess-1", "abc123", &"x".repeat(2645));
        let refusal = oversize_refusal(&prompt).expect("2645 bytes cannot arrive whole");

        assert!(refusal.contains("too long to deliver intact"), "{refusal}");
        // A verdict without a next move invites retrying the same brief.
        assert!(
            refusal.contains("Split this into smaller tasks"),
            "{refusal}"
        );
        // The numbers have to be actionable, not decorative.
        assert!(
            refusal.contains(&format!("{} bytes;", prompt.len())),
            "{refusal}"
        );
        // "a 1024 byte limit" read as though 1024 were allowed.
        assert!(
            refusal.contains("the most that can be delivered is 1023"),
            "{refusal}"
        );

        assert_eq!(
            oversize_refusal(&dispatch_prompt("sess-1", "abc123", "audit the parser")),
            None,
            "an ordinary brief must still go through"
        );
    }

    // Both terminal injections share the same hard constraint: an embedded
    // newline submits the message to the target CLI in fragments, so the agent
    // acts on half a briefing. It matters more for the briefing than for a
    // dispatch, because the briefing is left unsent on purpose: a stray newline
    // would fire it off before the user has added anything.
    #[test]
    fn conductor_briefing_is_single_line_and_names_the_peers() {
        let peers = vec![
            "- sess-2 (codex) brain=main".to_string(),
            "- sess-3 (opencode) brain=main".to_string(),
        ];
        let msg = conductor_briefing(&peers);

        assert!(!msg.contains(['\r', '\n']));
        assert!(msg.contains("sess-2 (codex)"));
        assert!(msg.contains("sess-3 (opencode)"));
        assert!(msg.contains("dispatch"));
    }

    #[test]
    fn conductor_briefing_survives_an_empty_workspace() {
        let msg = conductor_briefing(&[]);

        assert!(!msg.contains(['\r', '\n']));
        assert!(msg.contains("No other sessions are open yet"));
        // An empty roster is the clearest case for asking: point the conductor
        // at the tool, not only at the human's shortcut. Plain Ctrl+K belongs
        // to the terminal; the launcher is Ctrl+Shift+K.
        assert!(msg.contains("request_session"));
        assert!(msg.contains("Ctrl+Shift+K"));
    }

    // A conductor only requests a session when told to unless something names
    // the tool and when to use it (issue 97). The briefing and the connect-time
    // instructions are the two places every conductor reads.
    #[test]
    fn conductor_briefing_names_request_session_with_peers() {
        let peers = vec!["- sess-2 (codex) brain=main".to_string()];
        assert!(conductor_briefing(&peers).contains("request_session"));
    }

    #[test]
    fn brain_instructions_tell_the_conductor_when_to_request_a_session() {
        assert!(BRAIN_INSTRUCTIONS.contains("call request_session yourself"));
        assert!(BRAIN_INSTRUCTIONS.contains("session_request_status"));
        assert!(BRAIN_INSTRUCTIONS.contains("human approves each request"));
        // The prose repeats the admission limits; bind it to the constants so a
        // change to either cannot drift silently.
        assert!(BRAIN_INSTRUCTIONS.contains(&format!(
            "at most {MAX_OUTSTANDING_REQUESTS} may await a decision with {MAX_ADMITTED_REQUESTS} admitted per app run"
        )));
    }

    // The rule's evidence is G-Hensley/projects docs/llm-practice/research/2026-09-21-b-routing.md,
    // recommendation 1 as corrected. Pin its order so a later edit cannot quietly drop the fallback.
    #[test]
    fn brain_instructions_route_read_only_work_to_codex_with_a_fallback() {
        let rule = BRAIN_INSTRUCTIONS
            .lines()
            .find(|l| l.starts_with("- Route read-only work to Codex first."))
            .expect("the read-only routing bullet is missing");
        let codex = rule.find("Codex pane").unwrap();
        let sonnet = rule.find("Claude Sonnet pane").unwrap();
        let opus = rule.find("Claude Opus pane").unwrap();
        assert!(
            codex < sonnet && sonnet < opus,
            "fallback order must be Codex, Sonnet, Opus"
        );
        // The measured models, and how to ask for one, not just "a Codex pane".
        assert!(rule.contains("gpt-6-astra or gpt-5.6-sol"));
        assert!(rule.contains(r#"request_session with kind "codex" and model "gpt-6-astra""#));
        assert!(rule.contains("any other model as untested"));
        // The fallback trigger, and that the choice is recorded with its reason.
        assert!(rule.contains("usage or rate limit"));
        assert!(rule.contains("Name the fallback and why"));
        // The evidence covers read-only work only; the rule must keep saying so.
        assert!(rule.contains("the ones that change no files"));
        assert!(rule.contains(
            "Tasks that edit files, design with the human, and final acceptance are not covered"
        ));
    }

    // The user has to be able to type their own instruction after it, so it has
    // to stay short enough to read at a glance. The detail it used to carry now
    // lives in BRAIN_INSTRUCTIONS, which every agent gets on connect.
    #[test]
    fn conductor_briefing_stays_short_enough_to_type_after() {
        let one_peer = vec!["- sess-2 (codex) brain=main".to_string()];
        for msg in [conductor_briefing(&one_peer), conductor_briefing(&[])] {
            assert!(
                msg.len() < 400,
                "briefing is {} chars; it prefills the composer, so it must stay skimmable",
                msg.len()
            );
            // Trailing space so the user's own text does not run into the last word.
            assert!(msg.ends_with(' '));
        }
    }

    #[test]
    fn render_task_shows_the_result_only_once_done() {
        let base = Task {
            id: "abc123".into(),
            from: "sess-1".into(),
            target: "sess-2".into(),
            task: "audit the parser".into(),
            status: "pending".into(),
            result: String::new(),
            ts_ms: 0,
            done_ms: None,
            reviewer: String::new(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        };
        assert!(render_task(&base).starts_with("[pending]"));

        let done = Task {
            status: "done".into(),
            result: "found two bugs".into(),
            ..base
        };
        let rendered = render_task(&done);
        assert!(rendered.starts_with("[done]"));
        assert!(rendered.contains("found two bugs"));
    }

    #[test]
    fn render_task_handles_the_error_status() {
        let base = Task {
            id: "abc123".into(),
            from: "sess-1".into(),
            target: "sess-2".into(),
            task: "audit the parser".into(),
            status: "error".into(),
            result: String::new(),
            reviewer: String::new(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            ts_ms: 0,
            done_ms: None,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        };
        assert!(render_task(&base).starts_with("[error]"));
    }

    // dispatch_precheck: order matters because it decides which message wins
    // when more than one check would refuse, and that order is what the live
    // `dispatch` tool preserves by checking `is_halted` first, outside this
    // function, before ever calling it.

    #[test]
    fn dispatch_precheck_refuses_when_halted() {
        let err = dispatch_precheck(true, "sess-1", "sess-2", true, "short").unwrap_err();
        assert!(err.contains("halted"));
    }

    #[test]
    fn dispatch_precheck_refuses_self_dispatch() {
        let err = dispatch_precheck(false, "sess-1", "sess-1", true, "short").unwrap_err();
        assert!(err.contains("cannot dispatch to yourself"));
    }

    #[test]
    fn dispatch_precheck_refuses_a_target_that_is_not_live() {
        let err = dispatch_precheck(false, "sess-1", "sess-2", false, "short").unwrap_err();
        assert!(err.contains("no live session 'sess-2'"));
    }

    #[test]
    fn dispatch_precheck_passes_a_valid_dispatch() {
        assert!(dispatch_precheck(false, "sess-1", "sess-2", true, "short").is_ok());
    }

    #[test]
    fn finish_pending_completes_a_pending_task() {
        let mut tasks = vec![Task {
            id: "abc123".into(),
            from: "sess-1".into(),
            target: "sess-2".into(),
            task: "audit the parser".into(),
            status: "pending".into(),
            result: String::new(),
            ts_ms: 0,
            done_ms: None,
            reviewer: String::new(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        }];
        assert_eq!(
            finish_pending(&mut tasks, "sess-2", "abc123", "found two bugs", 0),
            Ok(())
        );
        assert_eq!(tasks[0].status, "done");
        assert_eq!(tasks[0].result, "found two bugs");
    }

    #[test]
    fn finish_pending_refuses_an_unknown_id() {
        let mut tasks: Vec<Task> = vec![];
        assert_eq!(
            finish_pending(&mut tasks, "sess-2", "nope", "result", 0),
            Err(TaskAccessError::NotFound)
        );
    }

    #[test]
    fn complete_task_rejects_a_caller_other_than_the_assigned_target() {
        let mut tasks = vec![Task {
            id: "abc123".into(),
            from: "sess-1".into(),
            target: "sess-2".into(),
            task: "audit".into(),
            status: "pending".into(),
            result: String::new(),
            ts_ms: 0,
            done_ms: None,
            reviewer: String::new(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        }];

        assert_eq!(
            finish_pending(&mut tasks, "sess-3", "abc123", "stolen", 0),
            Err(TaskAccessError::Forbidden)
        );
        assert_eq!(tasks[0].status, "pending");
        assert!(tasks[0].result.is_empty());
    }

    #[test]
    fn get_task_result_allows_the_dispatcher_target_and_reviewer_but_no_one_else() {
        // Phase 2: a task's target and reviewer can now read it by full id
        // (the shape a review request or rework notice points them at), but
        // a bystander still cannot.
        let mut tasks = vec![Task {
            id: "abc123".into(),
            from: "sess-1".into(),
            target: "sess-2".into(),
            task: "audit".into(),
            status: "pending".into(),
            result: String::new(),
            ts_ms: 0,
            done_ms: None,
            reviewer: "sess-4".into(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        }];

        assert!(
            task_for_reader(&mut tasks, "sess-1", "abc123").is_ok(),
            "dispatcher"
        );
        assert!(
            task_for_reader(&mut tasks, "sess-2", "abc123").is_ok(),
            "target"
        );
        assert!(
            task_for_reader(&mut tasks, "sess-4", "abc123").is_ok(),
            "reviewer"
        );
        assert_eq!(
            task_for_reader(&mut tasks, "sess-3", "abc123").unwrap_err(),
            TaskAccessError::Forbidden,
            "a bystander must still be refused"
        );
    }

    #[test]
    fn path_components_reject_room_and_session_traversal() {
        assert!(validate_path_component("room", "main").is_ok());
        assert!(validate_path_component("session_id", "sess-1").is_ok());
        assert!(validate_path_component("room", "../../outside").is_err());
        assert!(validate_path_component("session_id", "..\\outside").is_err());
    }

    #[test]
    fn a_session_endpoint_accepts_only_its_own_bearer_token() {
        let token = mint_session_token();
        assert!(bearer_matches(Some(&format!("Bearer {token}")), &token));

        // Every way a caller can get it wrong.
        assert!(!bearer_matches(None, &token), "missing header");
        assert!(!bearer_matches(Some(""), &token), "empty header");
        assert!(
            !bearer_matches(Some(&token), &token),
            "raw token, no scheme"
        );
        assert!(
            !bearer_matches(Some(&format!("Basic {token}")), &token),
            "wrong scheme"
        );
        assert!(
            !bearer_matches(Some(&format!("bearer {token}")), &token),
            "scheme is case-sensitive per RFC 6750 usage here"
        );
        assert!(
            !bearer_matches(Some(&format!("Bearer {}", mint_session_token())), &token),
            "another session's token"
        );
        assert!(
            !bearer_matches(Some(&format!("Bearer {token}x")), &token),
            "correct prefix, extra byte"
        );
        assert!(
            !bearer_matches(
                Some(&format!("Bearer {}", &token[..token.len() - 1])),
                &token
            ),
            "correct prefix, truncated"
        );
    }

    #[test]
    fn session_tokens_are_long_and_distinct() {
        // Guards against a refactor that returns a constant, an empty string,
        // or something short enough to grind against a loopback port that
        // imposes no rate limit.
        let a = mint_session_token();
        let b = mint_session_token();
        assert_ne!(a, b);
        assert_eq!(a.len(), 64, "two hyphen-free v4 UUIDs");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn mark_pending_error_records_a_delivery_failure() {
        let mut tasks = vec![Task {
            id: "abc123".into(),
            from: "sess-1".into(),
            target: "sess-2".into(),
            task: "t".into(),
            status: "pending".into(),
            result: String::new(),
            ts_ms: 0,
            done_ms: None,
            reviewer: String::new(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        }];
        assert!(mark_pending_error(&mut tasks, "abc123", 0));
        assert_eq!(tasks[0].status, "error");
    }

    #[test]
    fn mark_pending_error_does_not_overwrite_a_cancelled_task() {
        // Simulates set_halted landing between add_task and delivery failure:
        // by the time delivery resolves the task is already "cancelled", and
        // that must win over the delivery outcome.
        let mut tasks = vec![Task {
            id: "abc123".into(),
            from: "sess-1".into(),
            target: "sess-2".into(),
            task: "t".into(),
            status: "cancelled".into(),
            result: String::new(),
            reviewer: String::new(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            ts_ms: 0,
            done_ms: None,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        }];
        assert!(!mark_pending_error(&mut tasks, "abc123", 0));
        assert_eq!(tasks[0].status, "cancelled");
    }

    #[test]
    fn age_marks_a_stale_pending_task_overdue_but_leaves_other_statuses_alone() {
        let base = Task {
            id: "a".into(),
            from: "f".into(),
            target: "t".into(),
            task: "x".into(),
            status: "pending".into(),
            result: String::new(),
            ts_ms: 0,
            done_ms: None,
            reviewer: String::new(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        };

        let mut pending = base.clone();
        age(&mut pending, TASK_OVERDUE_MS + 1);
        assert_eq!(pending.status, "overdue");

        let mut errored = Task {
            status: "error".into(),
            ..base
        };
        age(&mut errored, TASK_OVERDUE_MS + 1);
        assert_eq!(errored.status, "error");
    }

    #[test]
    fn an_overdue_task_still_accepts_its_result() {
        // The bug this fixes. Nothing cancels a dispatched agent, so one that
        // ran past the threshold kept working, finished the job, called
        // complete_task, and was refused. The work was done and thrown away
        // because a wall clock had moved.
        let mut tasks = vec![Task {
            id: "abc123".into(),
            from: "sess-1".into(),
            target: "sess-2".into(),
            task: "long research task".into(),
            status: "pending".into(),
            result: String::new(),
            ts_ms: 0,
            done_ms: None,
            reviewer: String::new(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        }];

        age(&mut tasks[0], TASK_OVERDUE_MS + 1);
        assert_eq!(tasks[0].status, "overdue");

        assert_eq!(
            finish_pending(&mut tasks, "sess-2", "abc123", "here is the report", 0),
            Ok(())
        );
        assert_eq!(tasks[0].status, "done");
        assert_eq!(tasks[0].result, "here is the report");
    }

    #[test]
    fn genuinely_terminal_states_still_refuse_a_result() {
        // The tolerance must not resurrect a cancelled task or silently
        // rewrite one that already reported.
        for status in ["cancelled", "done", "error"] {
            let mut tasks = vec![Task {
                id: "abc123".into(),
                from: "sess-1".into(),
                target: "sess-2".into(),
                task: "t".into(),
                status: status.into(),
                result: "original".into(),
                budget_usd: None,
                reviewer: String::new(),
                findings: String::new(),
                exchanges: Vec::new(),
                reviewer_gone: false,
                ts_ms: 0,
                done_ms: None,
                notice_delivered: true,
                recovery_reason: String::new(),
                mode: pane_mode(),
                exit_code: None,
                cli_session: String::new(),
                usage: None,
            }];
            assert_eq!(
                finish_pending(&mut tasks, "sess-2", "abc123", "late overwrite", 0),
                Err(TaskAccessError::NotPending),
                "{status} must not accept a result"
            );
            assert_eq!(tasks[0].result, "original");
        }
    }

    #[test]
    fn an_overdue_task_still_checks_the_caller() {
        // Accepting late results must not weaken authorization.
        let mut tasks = vec![Task {
            id: "abc123".into(),
            from: "sess-1".into(),
            target: "sess-2".into(),
            task: "t".into(),
            status: "overdue".into(),
            result: String::new(),
            reviewer: String::new(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            ts_ms: 0,
            done_ms: None,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        }];
        assert_eq!(
            finish_pending(&mut tasks, "sess-3", "abc123", "stolen", 0),
            Err(TaskAccessError::Forbidden)
        );
        assert_eq!(tasks[0].status, "overdue");
    }

    #[test]
    fn durable_brain_round_trips_and_applies_latest_task_state() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let entry = Entry {
            kind: "decision".into(),
            author: "sess-1".into(),
            topic: "storage".into(),
            body: "use jsonl".into(),
            ts_ms: 1,
            room: "main".into(),
        };
        let session = AgentSession {
            name: "sess-1".into(),
            kind: "codex".into(),
            model: String::new(),
        };
        let pending = Task {
            id: "task-1".into(),
            from: "sess-1".into(),
            target: "sess-2".into(),
            task: "test persistence".into(),
            status: "pending".into(),
            result: String::new(),
            reviewer: String::new(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            ts_ms: 2,
            done_ms: None,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        };
        let done = Task {
            status: "done".into(),
            result: "passed".into(),
            ..pending.clone()
        };

        append_record(&dir, &StoreRecord::Entry(entry.clone())).unwrap();
        append_record(&dir, &StoreRecord::Session(session.clone())).unwrap();
        append_record(&dir, &StoreRecord::Task(Box::new(pending))).unwrap();
        append_record(&dir, &StoreRecord::Task(Box::new(done.clone()))).unwrap();

        let loaded = load_brain(&dir);
        assert_eq!(loaded.entries, vec![entry]);
        assert_eq!(loaded.sessions, vec![session]);
        assert_eq!(loaded.tasks, vec![done]);
    }

    // -----------------------------------------------------------------
    // The review gate: work is not done because the agent that did it says so
    // -----------------------------------------------------------------

    fn reviewed_task(status: &str) -> Task {
        Task {
            id: "abc123".into(),
            from: "sess-1".into(),
            target: "sess-2".into(),
            task: "audit the parser".into(),
            status: status.into(),
            result: String::new(),
            ts_ms: 0,
            done_ms: None,
            reviewer: "sess-3".into(),
            findings: String::new(),
            exchanges: Vec::new(),
            reviewer_gone: false,
            notice_delivered: true,
            recovery_reason: String::new(),
            mode: pane_mode(),
            exit_code: None,
            cli_session: String::new(),
            usage: None,
            budget_usd: None,
        }
    }

    #[test]
    fn submitting_work_with_a_reviewer_does_not_finish_it() {
        // The entire point. Before this, complete_task wrote "done" and the
        // task's life ended there, so "done" meant "self-certified".
        let mut tasks = vec![reviewed_task("pending")];

        assert_eq!(
            finish_pending(&mut tasks, "sess-2", "abc123", "found two bugs", 0),
            Ok(())
        );

        assert_eq!(tasks[0].status, "in_review");
        assert_eq!(tasks[0].result, "found two bugs", "the work itself is kept");
    }

    #[test]
    fn submitting_work_with_no_reviewer_still_finishes_it() {
        // The waiver, and it has to stay cheap. A gate that makes a typo fix
        // cost a round trip gets routed around rather than followed.
        let mut tasks = vec![Task {
            reviewer: String::new(),
            ..reviewed_task("pending")
        }];

        assert_eq!(
            finish_pending(&mut tasks, "sess-2", "abc123", "fixed", 0),
            Ok(())
        );

        assert_eq!(tasks[0].status, "done");
    }

    #[test]
    fn only_the_named_reviewer_may_sign_off() {
        // Including, and especially, the agent that did the work: approving
        // your own submission is the self-certification this replaces, just
        // reached by a different call.
        let mut tasks = vec![reviewed_task("in_review")];

        assert_eq!(
            review_pending(&mut tasks, "sess-2", "abc123", true, "looks fine to me", 0),
            Err(TaskAccessError::Forbidden),
            "the implementer must not be able to approve its own work"
        );
        assert_eq!(
            review_pending(&mut tasks, "sess-4", "abc123", true, "sure", 0),
            Err(TaskAccessError::Forbidden),
            "a bystander must not be able to approve it either"
        );

        assert_eq!(
            tasks[0].status, "in_review",
            "neither attempt changed anything"
        );
    }

    #[test]
    fn approval_finishes_the_task_and_keeps_what_the_reviewer_said() {
        let mut tasks = vec![reviewed_task("in_review")];

        assert_eq!(
            review_pending(
                &mut tasks,
                "sess-3",
                "abc123",
                true,
                "correct, one nit accepted",
                0
            ),
            Ok(())
        );

        assert_eq!(tasks[0].status, "done");
        // An approval with caveats is not an unqualified one, so the caveats
        // survive rather than being thrown away on the happy path.
        assert_eq!(tasks[0].findings, "correct, one nit accepted");
    }

    #[test]
    fn rejection_returns_the_work_and_the_implementer_can_answer_it() {
        // The round trip has to close. A rejection that leaves the task in a
        // state nobody can act on is a dead end wearing the word "review".
        let mut tasks = vec![reviewed_task("in_review")];
        tasks[0].result = "first attempt".into();

        assert_eq!(
            review_pending(
                &mut tasks,
                "sess-3",
                "abc123",
                false,
                "the ordering claim is untested",
                0
            ),
            Ok(())
        );
        assert_eq!(tasks[0].status, "rework");
        assert_eq!(tasks[0].findings, "the ordering claim is untested");
        assert_eq!(
            tasks[0].result, "first attempt",
            "the reviewer judged a specific submission; discarding it loses what was judged"
        );

        // And back round again.
        assert_eq!(
            finish_pending(
                &mut tasks,
                "sess-2",
                "abc123",
                "second attempt, test added",
                0
            ),
            Ok(())
        );
        assert_eq!(
            tasks[0].status, "in_review",
            "a fix goes back to the same reviewer"
        );
        assert_eq!(tasks[0].result, "second attempt, test added");
    }

    #[test]
    fn a_task_can_only_be_reviewed_once_and_only_when_submitted() {
        let mut tasks = vec![reviewed_task("pending")];
        assert_eq!(
            review_pending(&mut tasks, "sess-3", "abc123", true, "", 0),
            Err(TaskAccessError::NotPending),
            "nothing has been submitted yet, so there is nothing to sign off"
        );

        tasks[0].status = "in_review".into();
        assert_eq!(
            review_pending(&mut tasks, "sess-3", "abc123", true, "ok", 0),
            Ok(())
        );
        assert_eq!(
            review_pending(&mut tasks, "sess-3", "abc123", false, "changed my mind", 0),
            Err(TaskAccessError::NotPending),
            "a signed-off task must not be reopened by a second review"
        );
        assert_eq!(tasks[0].status, "done");
    }

    #[test]
    fn omitting_a_reviewer_requests_one_rather_than_skipping_one() {
        // The load-bearing default, and the reason this is a gate rather than
        // a suggestion. An opt-in review is skipped by the conductor who
        // forgets, which is the exact failure being fixed here.
        let live = vec!["sess-1".to_string(), "sess-2".into(), "sess-3".into()];

        assert_eq!(
            choose_reviewer("", "sess-1", "sess-2", &live, &[]),
            Ok("sess-3".to_string()),
            "a third party is preferred over the conductor who wrote the brief"
        );
    }

    #[test]
    fn the_dispatcher_reviews_when_it_is_the_only_one_left() {
        // Two panes and the conductor is one of them. This is the case the
        // feature was asked for: one model checking another model's work.
        let live = vec!["sess-1".to_string(), "sess-2".into()];

        assert_eq!(
            choose_reviewer("", "sess-1", "sess-2", &live, &[]),
            Ok("sess-1".to_string())
        );
    }

    #[test]
    fn a_solo_workspace_waives_rather_than_refusing_the_dispatch() {
        // Nobody else is here. Refusing would make a single-pane workspace
        // unusable, so this waives, and dispatch says so out loud rather than
        // letting the conductor assume a review happened.
        let live = vec!["sess-2".to_string()];

        assert_eq!(
            choose_reviewer("", "sess-2", "sess-2", &live, &[]),
            Ok(String::new())
        );
    }

    #[test]
    fn skipping_review_takes_a_word_not_an_omission() {
        let live = vec!["sess-1".to_string(), "sess-2".into(), "sess-3".into()];

        assert_eq!(
            choose_reviewer(REVIEW_WAIVED, "sess-1", "sess-2", &live, &[]),
            Ok(String::new()),
            "an explicit waiver is honoured"
        );
        assert_ne!(
            choose_reviewer("", "sess-1", "sess-2", &live, &[]),
            Ok(String::new()),
            "but silence is not a waiver"
        );
    }

    #[test]
    fn a_named_reviewer_must_be_someone_other_than_the_worker_and_must_exist() {
        let live = vec!["sess-1".to_string(), "sess-2".into(), "sess-3".into()];

        assert_eq!(
            choose_reviewer("sess-3", "sess-1", "sess-2", &live, &[]),
            Ok("sess-3".to_string())
        );
        // The conductor reviewing is explicitly fine.
        assert_eq!(
            choose_reviewer("sess-1", "sess-1", "sess-2", &live, &[]),
            Ok("sess-1".to_string())
        );

        let self_review = choose_reviewer("sess-2", "sess-1", "sess-2", &live, &[]).unwrap_err();
        assert!(
            self_review.contains("cannot review its own work"),
            "{self_review}"
        );
        // And it names the escape hatch, or the conductor is stuck guessing.
        assert!(self_review.contains(REVIEW_WAIVED), "{self_review}");

        let dead = choose_reviewer("sess-9", "sess-1", "sess-2", &live, &[]).unwrap_err();
        assert!(dead.contains("no live session 'sess-9'"), "{dead}");
    }

    #[test]
    fn an_unnamed_reviewer_prefers_a_different_cli_kind_than_the_target() {
        // sess-3 is the same kind as the target; sess-4 is not. The plain
        // third-party-over-dispatcher tie-break would have picked sess-3,
        // which enforces the review gate without enforcing the reason
        // CONTRIBUTING.md wants it: a different model actually looking.
        let live = vec!["sess-1".to_string(), "sess-3".into(), "sess-4".into()];
        let sessions = vec![
            agent("sess-2", "claude"), // the target
            agent("sess-3", "claude"),
            agent("sess-4", "codex"),
        ];

        assert_eq!(
            choose_reviewer("", "sess-1", "sess-2", &live, &sessions),
            Ok("sess-4".to_string())
        );
    }

    #[test]
    fn an_unnamed_reviewer_falls_back_to_the_same_kind_when_no_other_kind_is_live() {
        let live = vec!["sess-1".to_string(), "sess-3".into()];
        let sessions = vec![agent("sess-2", "claude"), agent("sess-3", "claude")];

        assert_eq!(
            choose_reviewer("", "sess-1", "sess-2", &live, &sessions),
            Ok("sess-3".to_string()),
            "no different-kind candidate exists, so the old rule still applies"
        );
    }

    #[test]
    fn a_named_reviewer_is_unaffected_by_the_kind_preference() {
        // Naming a reviewer is the conductor doing the job the preference is
        // a default for; it must not be second-guessed by kind.
        let live = vec!["sess-1".to_string(), "sess-3".into()];
        let sessions = vec![agent("sess-2", "claude"), agent("sess-3", "claude")];

        assert_eq!(
            choose_reviewer("sess-3", "sess-1", "sess-2", &live, &sessions),
            Ok("sess-3".to_string())
        );
    }

    #[test]
    fn unsigned_work_still_counts_as_open() {
        // Otherwise the listing that answers "what am I waiting on" hides
        // exactly the debt this gate exists to surface.
        assert!(is_open("in_review"));
        assert!(is_open("rework"));
        assert!(!is_open("done"));
    }

    #[test]
    fn a_reader_can_tell_reviewed_work_from_unreviewed_work() {
        // "done" alone cannot be trusted, so it never appears alone.
        let mut approved = reviewed_task("done");
        approved.result = "found two bugs".into();
        approved.findings = "verified both".into();
        let text = render_task(&approved);
        assert!(text.contains("reviewed by sess-3"), "{text}");
        assert!(text.contains("verified both"), "{text}");

        let waived = Task {
            reviewer: String::new(),
            result: "fixed".into(),
            ..reviewed_task("done")
        };
        assert!(
            render_task(&waived).contains("no review was required"),
            "a waived task must not read the same as a reviewed one"
        );

        assert!(render_task(&reviewed_task("in_review")).contains("awaiting review by sess-3"));
        assert!(render_task(&reviewed_task("rework")).contains("sent back by sess-3"));
    }

    #[test]
    fn tasks_written_before_the_gate_existed_still_load() {
        // brain.jsonl is append-only and predates these fields. A schema
        // change that silently drops a workspace's history is not a feature.
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let mut file = std::fs::File::create(dir.join(super::STORE_FILE)).unwrap();
        let legacy = concat!(
            r#"{"type":"task","value":{"id":"old1","from":"sess-1","target":"sess-2","#,
            r#""task":"audit","status":"done","result":"did it","ts_ms":1}}"#,
            "\n"
        );
        file.write_all(legacy.as_bytes()).unwrap();

        let loaded = load_brain(&dir);

        assert_eq!(loaded.tasks.len(), 1, "an old task must not be discarded");
        assert_eq!(loaded.tasks[0].result, "did it");
        assert_eq!(
            loaded.tasks[0].reviewer, "",
            "a legacy task reads as review-waived, not as reviewed by nobody"
        );
    }

    #[test]
    fn durable_brain_ignores_corrupt_and_partial_lines() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let entry = Entry {
            kind: "fact".into(),
            author: "sess-1".into(),
            topic: "safe".into(),
            body: "valid records survive".into(),
            ts_ms: 1,
            room: "main".into(),
        };
        append_record(&dir, &StoreRecord::Entry(entry.clone())).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join(super::STORE_FILE))
            .unwrap();
        file.write_all(b"not json\n{\"type\":\"entry\",\"value\":")
            .unwrap();

        let loaded = load_brain(&dir);
        assert_eq!(loaded.entries, vec![entry]);
        assert!(loaded.sessions.is_empty());
        assert!(loaded.tasks.is_empty());
        assert!(load_brain(&temp.path().join("missing")).entries.is_empty());
    }

    // ---- dead panes and abandoned tasks ----

    #[test]
    fn an_abandoned_task_is_terminal_and_no_longer_open() {
        // The whole point of the state. If it were open, a conductor would keep
        // waiting; if it were not terminal, it would never stamp a finish time.
        assert!(is_terminal(STATUS_ABANDONED));
        assert!(!is_open(STATUS_ABANDONED));
    }

    #[test]
    fn abandoned_is_distinct_from_cancelled_and_overdue() {
        // Three different facts: nobody is doing this, a human stopped it, and
        // it is taking a while. Collapsing any pair loses the question the
        // conductor is actually asking.
        assert!(is_terminal("cancelled"));
        assert!(!is_open("cancelled"));
        assert!(!is_terminal("overdue"));
        assert!(is_open("overdue"));
        assert_ne!(STATUS_ABANDONED, "cancelled");
    }

    #[test]
    fn abandon_lost_settles_an_open_task_whose_pane_is_gone() {
        let mut tasks = vec![task_at("t1", "pending", 0)];
        let changed = abandon_lost(&mut tasks, &[], 5_000);

        assert_eq!(changed.len(), 1);
        assert_eq!(tasks[0].status, STATUS_ABANDONED);
        // Terminal states carry a finish time, so the UI can tell an
        // abandonment that just happened from one already in the store.
        assert_eq!(tasks[0].done_ms, Some(5_000));
    }

    #[test]
    fn abandon_lost_leaves_a_slow_but_live_pane_alone() {
        // The failure this must not cause: an agent that is merely thinking is
        // not an agent that is gone. Slowness is what "overdue" is for, and
        // abandoning here would discard work still being done.
        let mut tasks = vec![task_at("t1", "overdue", 0)];
        let live = vec!["sess-2".to_string()];

        let changed = abandon_lost(&mut tasks, &live, TASK_OVERDUE_MS * 10);

        assert!(changed.is_empty());
        assert_eq!(tasks[0].status, "overdue");
        assert_eq!(tasks[0].done_ms, None);
    }

    #[test]
    fn abandon_lost_covers_every_status_whose_actor_is_the_target() {
        // A pane can die while a rework fix sits open, or while a task is
        // still waiting behind the pane's queue, just as easily as while
        // pending or overdue work is running: in all four the target is the
        // one who has to act, so the target's death is what ends them.
        let mut tasks = vec![
            task_at("t1", "pending", 0),
            task_at("t2", "overdue", 0),
            task_at("t3", "rework", 0),
            task_at("t4", STATUS_QUEUED, 0),
        ];

        let changed = abandon_lost(&mut tasks, &[], 1_000);

        assert_eq!(changed.len(), 4);
        assert!(tasks.iter().all(|t| t.status == STATUS_ABANDONED));
    }

    #[test]
    fn abandon_lost_never_abandons_in_review_even_when_its_target_is_gone() {
        // The submitted work already exists once it is in_review; the
        // reviewer is the actor now, not the target, so the target dying must
        // not erase a result the reviewer has not even looked at yet. This is
        // the bug the reviewer-liveness fix replaced: before it, a target
        // that closed its pane right after a clean submission could discard
        // work nobody had rejected.
        let mut tasks = vec![task_at("t1", "in_review", 0)];
        tasks[0].reviewer = "sess-9".into();
        let live = vec!["sess-9".to_string()]; // reviewer live, target ("sess-2") gone

        let changed = abandon_lost(&mut tasks, &live, 1_000);

        assert!(changed.is_empty());
        assert_eq!(tasks[0].status, "in_review");
    }

    #[test]
    fn abandon_lost_flags_a_dead_reviewer_instead_of_abandoning_the_task() {
        // The other half of the same fix, from the other direction: a
        // reviewer that no longer exists is the failure `abandon_lost` used
        // to miss entirely, because it only ever checked the target. The
        // work still exists, so this is a flag for the conductor to act on
        // (reassign_task), not an abandonment.
        let mut tasks = vec![task_at("t1", "in_review", 0)];
        tasks[0].reviewer = "sess-9".into();
        let live = vec!["sess-2".to_string()]; // target live, reviewer gone

        let changed = abandon_lost(&mut tasks, &live, 1_000);

        assert_eq!(changed.len(), 1);
        assert_eq!(
            tasks[0].status, "in_review",
            "not abandoned: the submitted work still exists"
        );
        assert!(tasks[0].reviewer_gone);
    }

    #[test]
    fn abandon_lost_clears_reviewer_gone_once_the_reviewer_is_live_again() {
        // A stale flag is its own kind of dishonest roster, the same failure
        // this whole mechanism exists to fix on the target side.
        let mut tasks = vec![task_at("t1", "in_review", 0)];
        tasks[0].reviewer = "sess-9".into();
        tasks[0].reviewer_gone = true;
        let live = vec!["sess-2".to_string(), "sess-9".to_string()];

        let changed = abandon_lost(&mut tasks, &live, 1_000);

        assert_eq!(changed.len(), 1);
        assert!(!tasks[0].reviewer_gone);
    }

    #[test]
    fn abandon_lost_flags_reviewer_gone_on_rework_without_abandoning_the_target() {
        // rework still keeps its target-liveness check (the implementer is
        // the actor), but a reviewer it will eventually resubmit to can be
        // gone too, and that is worth surfacing now rather than only after
        // the fix is resubmitted into a dead end.
        let mut tasks = vec![task_at("t1", "rework", 0)];
        tasks[0].reviewer = "sess-9".into();
        let live = vec!["sess-2".to_string()]; // target live, reviewer gone

        let changed = abandon_lost(&mut tasks, &live, 1_000);

        assert_eq!(changed.len(), 1);
        assert_eq!(tasks[0].status, "rework");
        assert!(tasks[0].reviewer_gone);
    }

    #[test]
    fn abandon_lost_appends_once_for_a_rework_task_whose_reviewer_and_target_are_both_gone() {
        // Finding 6: a rework task first has reviewer_gone flipped by the
        // in_review/rework check, then falls through to the target check and
        // gets abandoned in the same sweep. That must land as one record with
        // the final state, not one for the flip and a second for the
        // abandonment, and the flag has no meaning once the task is terminal.
        let mut tasks = vec![task_at("t1", "rework", 0)];
        tasks[0].reviewer = "sess-9".into();
        let live: Vec<String> = vec![]; // both target and reviewer gone

        let changed = abandon_lost(&mut tasks, &live, 1_000);

        assert_eq!(changed.len(), 1, "one record for one sweep, not two");
        assert_eq!(tasks[0].status, STATUS_ABANDONED);
        assert!(
            !tasks[0].reviewer_gone,
            "a terminal task is not waiting on a reviewer any more"
        );
    }

    #[test]
    fn abandon_lost_never_rewrites_work_that_already_finished() {
        // A pane closing after its work landed must not erase the result. This
        // is the regression that would quietly destroy history.
        let mut tasks = vec![
            task_at("t1", "done", 0),
            task_at("t2", "cancelled", 0),
            task_at("t3", "error", 0),
        ];
        tasks[0].result = "the parser is fine".into();

        let changed = abandon_lost(&mut tasks, &[], 1_000);

        assert!(changed.is_empty());
        assert_eq!(tasks[0].status, "done");
        assert_eq!(tasks[0].result, "the parser is fine");
        assert_eq!(tasks[1].status, "cancelled");
        assert_eq!(tasks[2].status, "error");
    }

    #[test]
    fn abandon_lost_touches_only_the_dead_panes_tasks() {
        let mut tasks = vec![task_at("t1", "pending", 0), task_at("t2", "pending", 0)];
        tasks[1].target = "sess-3".into();
        let live = vec!["sess-3".to_string()];

        let changed = abandon_lost(&mut tasks, &live, 1_000);

        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].id, "t1");
        assert_eq!(tasks[0].status, STATUS_ABANDONED);
        assert_eq!(tasks[1].status, "pending");
    }

    #[test]
    fn an_abandoned_task_says_why_rather_than_leaving_an_empty_result() {
        // An empty result reads like a result of no content. The conductor needs
        // to know nobody is coming, and that re-dispatching is its move.
        let mut tasks = vec![task_at("t1", "pending", 0)];

        abandon_lost(&mut tasks, &[], 1_000);

        assert!(tasks[0].result.contains("sess-2"));
        assert!(tasks[0].result.contains("no longer running"));
        assert!(tasks[0].result.contains("Re-dispatch"));
    }

    #[test]
    fn abandoning_keeps_a_result_the_agent_already_reported() {
        // Work sent back for rework, then the implementer's pane died. The
        // reviewer's findings and the agent's own report are the valuable
        // part, and overwriting them with the abandonment notice would throw
        // away the only record of what happened.
        let mut tasks = vec![task_at("t1", "rework", 0)];
        tasks[0].result = "found three bugs in the lexer".into();

        abandon_lost(&mut tasks, &[], 1_000);

        assert_eq!(tasks[0].status, STATUS_ABANDONED);
        assert_eq!(tasks[0].result, "found three bugs in the lexer");
    }

    #[test]
    fn an_abandoned_task_refuses_a_late_result() {
        // The pane is gone and its MCP endpoint went with it, so nothing should
        // be able to report here. If something does, it is not the target.
        let mut tasks = vec![task_at("t1", "pending", 0)];
        abandon_lost(&mut tasks, &[], 1_000);

        let outcome = finish_pending(&mut tasks, "sess-2", "t1", "done at last", 2_000);

        assert_eq!(outcome, Err(TaskAccessError::NotPending));
        assert_eq!(tasks[0].status, STATUS_ABANDONED);
    }

    #[test]
    fn reconcile_abandoned_settles_a_dead_panes_task_and_persists_it() {
        // End to end over a real `Shared`. Its engine holds no sessions, so
        // every target is gone by definition, which is exactly the dead-pane
        // case. Proves the transition reaches the store, not just memory.
        let (shared, dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", "pending", 0));

        let live = shared.reconcile_abandoned();

        assert!(live.is_empty());
        assert_eq!(
            shared.tasks.lock().unwrap()[0].status,
            STATUS_ABANDONED,
            "the in-memory task should be settled"
        );

        let reloaded = load_brain(dir.path());
        assert_eq!(reloaded.tasks.len(), 1, "the change must survive a restart");
        assert_eq!(reloaded.tasks[0].status, STATUS_ABANDONED);
    }

    #[test]
    fn reconcile_abandoned_is_idempotent() {
        // It runs on every roster read, dispatch and collection, so running it
        // twice must not append a second record or move the finish time.
        let (shared, dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", "pending", 0));

        shared.reconcile_abandoned();
        let first_done_ms = shared.tasks.lock().unwrap()[0].done_ms;
        shared.reconcile_abandoned();

        assert_eq!(shared.tasks.lock().unwrap()[0].done_ms, first_done_ms);
        assert_eq!(
            load_brain(dir.path()).tasks.len(),
            1,
            "a settled task should not be written again"
        );
    }

    #[test]
    fn collecting_results_reports_a_dead_panes_task_as_abandoned() {
        // The call a conductor makes while waiting is the one that has to stop
        // it waiting. Before this, the answer here was "pending" forever.
        let (shared, _dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", "pending", 0));

        let collected = shared.tasks_from("sess-1");

        assert_eq!(collected.len(), 1);
        assert_eq!(collected[0].status, STATUS_ABANDONED);
    }

    // ---- waiting for a dispatch ----

    fn task_with(id: &str, status: &str) -> Task {
        let mut t = task_at(id, status, 0);
        t.id = id.into();
        t
    }

    #[test]
    fn an_omitted_timeout_waits_rather_than_returning_at_once() {
        // Zero means "did not say". Treating it as zero seconds would turn the
        // one call that blocks back into the poll it exists to replace.
        assert_eq!(wait_timeout(0).as_secs(), WAIT_DEFAULT_SECS);
    }

    #[test]
    fn a_wait_cannot_be_asked_to_last_forever() {
        // The backstop for a live pane that has quietly stopped. Dead panes end
        // a wait properly; a pane that is up but silent is not detectable, so
        // the ceiling is the only thing that returns control to the conductor.
        assert_eq!(wait_timeout(u64::MAX).as_secs(), WAIT_MAX_SECS);
        assert_eq!(wait_timeout(30).as_secs(), 30);
    }

    #[test]
    fn task_ids_arrive_however_a_conductor_happens_to_separate_them() {
        let expected = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(parse_task_ids("a,b,c"), expected);
        assert_eq!(parse_task_ids("a b c"), expected);
        assert_eq!(parse_task_ids("a, b\tc\n"), expected);
        assert!(parse_task_ids("   ").is_empty());
    }

    #[test]
    fn an_overdue_task_is_still_waited_for_rather_than_given_up_on() {
        // Overdue is slow, not finished. Returning here would report work as
        // complete while the agent is still doing it.
        let tasks = vec![task_with("t1", "overdue")];
        assert_eq!(still_open(&tasks, &["t1".to_string()]), vec!["t1"]);
    }

    #[test]
    fn work_submitted_but_unsigned_is_still_worth_waiting_for() {
        // in_review and rework are open on purpose: the gate has not passed, so
        // handing the result back now would defeat the review it is waiting on.
        let tasks = vec![task_with("t1", "in_review"), task_with("t2", "rework")];
        let wanted = vec!["t1".to_string(), "t2".to_string()];
        assert_eq!(still_open(&tasks, &wanted), wanted);
    }

    #[test]
    fn a_wait_ends_when_every_task_reaches_a_terminal_state() {
        let tasks = vec![
            task_with("t1", "done"),
            task_with("t2", "cancelled"),
            task_with("t3", "error"),
        ];
        let wanted = vec!["t1".to_string(), "t2".to_string(), "t3".to_string()];
        assert!(still_open(&tasks, &wanted).is_empty());
    }

    #[test]
    fn a_dead_panes_task_releases_the_wait_instead_of_holding_it_to_the_timeout() {
        // The reason dq3s0j was blocked on e18r66. Without a terminal state for
        // a dead pane, this wait would run the full ceiling and then report the
        // task as still running, forever, on every retry.
        let tasks = vec![task_with("t1", STATUS_ABANDONED)];
        assert!(still_open(&tasks, &["t1".to_string()]).is_empty());
    }

    #[test]
    fn a_task_that_vanished_does_not_hold_the_wait_open_forever() {
        // An id matching nothing cannot ever complete. Treating it as open is
        // the exact hang this call exists to prevent.
        let tasks: Vec<Task> = Vec::new();
        assert!(still_open(&tasks, &["ghost".to_string()]).is_empty());
    }

    #[test]
    fn waiting_only_reports_the_tasks_that_were_asked_for() {
        // A conductor waiting on one slice must not be held by an unrelated
        // long-running task it dispatched earlier.
        let tasks = vec![task_with("t1", "pending"), task_with("t2", "pending")];
        assert_eq!(still_open(&tasks, &["t2".to_string()]), vec!["t2"]);
    }

    // ---- a blocked agent asking the conductor ----

    #[test]
    fn a_blocked_task_is_open_but_not_finished() {
        // The agent is alive and the work is unfinished, so a conductor
        // collecting results must still see it. If it were terminal, the
        // question would never be answered and the task would silently die.
        assert!(is_open(STATUS_BLOCKED));
        assert!(!is_terminal(STATUS_BLOCKED));
    }

    #[test]
    fn asking_blocks_the_task_and_records_the_question() {
        let mut tasks = vec![task_at("t1", "pending", 0)];

        let outcome = ask_pending(&mut tasks, "sess-2", "t1", "which parser?", 500);

        assert_eq!(outcome, Ok(()));
        assert_eq!(tasks[0].status, STATUS_BLOCKED);
        assert_eq!(tasks[0].exchanges.len(), 1);
        assert_eq!(tasks[0].exchanges[0].question, "which parser?");
        assert_eq!(tasks[0].exchanges[0].asked_ms, 500);
        assert!(tasks[0].exchanges[0].answer.is_empty());
    }

    #[test]
    fn only_the_agent_doing_the_work_may_ask_about_it() {
        // Otherwise any pane could spend the conductor's attention on a task it
        // has nothing to do with.
        let mut tasks = vec![task_at("t1", "pending", 0)];

        let outcome = ask_pending(&mut tasks, "sess-9", "t1", "which parser?", 0);

        assert_eq!(outcome, Err(AskError::Access(TaskAccessError::Forbidden)));
        assert_eq!(tasks[0].status, "pending");
    }

    #[test]
    fn a_finished_task_cannot_be_reopened_with_a_question() {
        let mut tasks = vec![task_at("t1", "done", 0)];

        let outcome = ask_pending(&mut tasks, "sess-2", "t1", "one more thing?", 0);

        assert_eq!(outcome, Err(AskError::Access(TaskAccessError::NotPending)));
        assert_eq!(tasks[0].status, "done");
    }

    #[test]
    fn a_second_question_while_the_first_is_open_is_refused() {
        // Asking blocks, so a second question means the agent did not wait, and
        // one answer could not be matched to one question.
        let mut tasks = vec![task_at("t1", "pending", 0)];
        ask_pending(&mut tasks, "sess-2", "t1", "first", 0).unwrap();

        let outcome = ask_pending(&mut tasks, "sess-2", "t1", "second", 0);

        assert_eq!(outcome, Err(AskError::AlreadyAsking));
        assert_eq!(tasks[0].exchanges.len(), 1);
    }

    #[test]
    fn a_pane_cannot_interrogate_the_conductor_in_a_loop() {
        // The MAX_IN_FLIGHT precedent: a hard ceiling, because the conductor's
        // context is the scarce resource in a long session.
        let mut tasks = vec![task_at("t1", "pending", 0)];
        for i in 0..MAX_QUESTIONS_PER_TASK {
            ask_pending(&mut tasks, "sess-2", "t1", &format!("q{i}"), 0).unwrap();
            answer_pending(&mut tasks, "sess-1", Some("sess-1"), "t1", &format!("a{i}")).unwrap();
        }

        let outcome = ask_pending(&mut tasks, "sess-2", "t1", "one more", 0);

        assert_eq!(outcome, Err(AskError::TooMany));
    }

    #[test]
    fn answering_unblocks_the_task_and_keeps_the_exchange() {
        // A question answered and then lost is one the next agent asks again.
        let mut tasks = vec![task_at("t1", "pending", 0)];
        ask_pending(&mut tasks, "sess-2", "t1", "which parser?", 0).unwrap();

        let question = answer_pending(&mut tasks, "sess-1", Some("sess-1"), "t1", "the new one");

        assert_eq!(question, Ok("which parser?".to_string()));
        assert_eq!(tasks[0].status, "pending");
        assert_eq!(tasks[0].exchanges[0].answer, "the new one");
    }

    #[test]
    fn only_the_conductor_answers() {
        // The whole point is that questions stop going to whoever is nearest.
        let mut tasks = vec![task_at("t1", "pending", 0)];
        ask_pending(&mut tasks, "sess-2", "t1", "which parser?", 0).unwrap();

        let outcome = answer_pending(&mut tasks, "sess-9", Some("sess-1"), "t1", "mine");

        assert_eq!(outcome, Err(AskError::Access(TaskAccessError::Forbidden)));
        assert_eq!(tasks[0].status, STATUS_BLOCKED);
    }

    #[test]
    fn answering_a_task_that_asked_nothing_is_refused() {
        let mut tasks = vec![task_at("t1", "pending", 0)];

        let outcome = answer_pending(&mut tasks, "sess-1", Some("sess-1"), "t1", "unprompted");

        assert_eq!(outcome, Err(AskError::NotAsking));
    }

    #[test]
    fn a_blocked_agent_can_still_report_what_it_managed_to_do() {
        // Its question may have timed out, or it may have worked the answer out
        // for itself. Refusing here would discard finished work over an
        // unanswered question, which is the overdue bug in another costume.
        let mut tasks = vec![task_at("t1", "pending", 0)];
        ask_pending(&mut tasks, "sess-2", "t1", "which parser?", 0).unwrap();

        let outcome = finish_pending(&mut tasks, "sess-2", "t1", "assumed the new one", 9_000);

        assert_eq!(outcome, Ok(()));
        assert_eq!(tasks[0].result, "assumed the new one");
    }

    #[test]
    fn a_dead_pane_abandons_its_blocked_task_too() {
        // Otherwise a pane that died while waiting on an answer would leave the
        // conductor holding a question nobody is left to receive the answer to.
        let mut tasks = vec![task_at("t1", "pending", 0)];
        ask_pending(&mut tasks, "sess-2", "t1", "which parser?", 0).unwrap();

        let changed = abandon_lost(&mut tasks, &[], 5_000);

        assert_eq!(changed.len(), 1);
        assert_eq!(tasks[0].status, STATUS_ABANDONED);
    }

    #[test]
    fn open_question_finds_the_unanswered_one_and_nothing_else() {
        let mut tasks = vec![task_at("t1", "pending", 0)];
        ask_pending(&mut tasks, "sess-2", "t1", "first", 0).unwrap();
        answer_pending(&mut tasks, "sess-1", Some("sess-1"), "t1", "answered").unwrap();
        assert!(open_question(&tasks[0]).is_none());

        ask_pending(&mut tasks, "sess-2", "t1", "second", 0).unwrap();

        assert_eq!(
            open_question(&tasks[0]).map(|e| e.question.as_str()),
            Some("second")
        );
    }

    #[test]
    fn blocked_wait_should_release_holds_while_still_blocked() {
        assert!(!blocked_wait_should_release(STATUS_BLOCKED));
    }

    #[test]
    fn blocked_wait_should_release_fires_once_cancelled() {
        // Finding 3, second round: cancel_task accepts a blocked task, but
        // without this the agent's ask_conductor call would sit until the
        // 900s ceiling asking a question nobody can ever answer.
        assert!(blocked_wait_should_release("cancelled"));
    }

    #[test]
    fn blocked_wait_should_release_fires_for_any_other_status_too() {
        for status in ["pending", "overdue", "done", "error", STATUS_ABANDONED] {
            assert!(blocked_wait_should_release(status), "{status}");
        }
    }

    #[test]
    fn a_listing_puts_the_question_where_the_conductor_will_see_it() {
        // Behind another call is behind a call the conductor will not make.
        let mut tasks = vec![task_at("t1", "pending", 0)];
        ask_pending(&mut tasks, "sess-2", "t1", "which parser?", 0).unwrap();

        let rendered = render_task(&tasks[0]);

        assert!(rendered.contains("which parser?"), "{rendered}");
        assert!(rendered.contains("answer_question"), "{rendered}");
    }

    #[test]
    fn a_blocked_task_keeps_a_conductor_waiting_rather_than_finishing_it() {
        // still_open must not treat blocked as done. wait_for_tasks returns
        // early on it by a separate path, because the conductor has to act.
        let tasks = vec![task_with("t1", STATUS_BLOCKED)];
        assert_eq!(still_open(&tasks, &["t1".to_string()]), vec!["t1"]);
    }

    // ---- attribute_open_tasks: busy vs reviewing ----

    #[test]
    fn attribute_open_tasks_counts_in_review_against_the_reviewer() {
        let mut reviewed = task_at("t1", "in_review", 1_000);
        reviewed.reviewer = "sess-9".into();
        let tasks = vec![reviewed];

        let (busy, reviewing) = attribute_open_tasks(&tasks, 5_000);

        assert!(
            busy.is_empty(),
            "the target already submitted; it is not busy"
        );
        assert_eq!(reviewing, vec![("sess-9".to_string(), 4_000)]);
    }

    #[test]
    fn attribute_open_tasks_counts_everything_else_against_the_target() {
        let tasks = vec![
            task_at("t1", "pending", 1_000),
            task_at("t2", "rework", 1_000),
        ];

        let (busy, reviewing) = attribute_open_tasks(&tasks, 5_000);

        assert_eq!(busy.len(), 2);
        assert!(busy.iter().all(|(who, _)| who == "sess-2"));
        assert!(reviewing.is_empty());
    }

    #[test]
    fn reviewing_label_reads_differently_from_busy_label() {
        assert_eq!(reviewing_label(None), "");
        assert_eq!(reviewing_label(Some(90_000)), " [reviewing 1m]");
        // Distinct wording is the point: a conductor scanning the roster has
        // to be able to tell a pane holding its own work from one reviewing
        // someone else's without reading closely.
        assert_ne!(reviewing_label(Some(90_000)), busy_label(Some(90_000)));
    }

    // ---- queue_predecessor: dispatch's "queued behind" note ----

    #[test]
    fn queue_predecessor_finds_an_open_task_for_that_target() {
        let tasks = vec![task_at("t1", "pending", 0)];
        assert_eq!(queue_predecessor(&tasks, "sess-2"), Some("t1".to_string()));
    }

    #[test]
    fn queue_predecessor_ignores_finished_work_and_other_targets() {
        let mut done = task_at("t1", "done", 0);
        done.target = "sess-2".into();
        let mut elsewhere = task_at("t2", "pending", 0);
        elsewhere.target = "sess-3".into();
        let tasks = vec![done, elsewhere];

        assert_eq!(queue_predecessor(&tasks, "sess-2"), None);
    }

    #[test]
    fn queue_predecessor_prefers_the_last_queued_task_over_the_occupying_one() {
        // A fresh dispatch to an already-occupied pane with two already
        // queued waits behind the most recent of those, not behind the
        // task actually running: that is what "position in line" means.
        let mut occupying = task_at("t1", "pending", 0);
        occupying.target = "sess-2".into();
        let mut q1 = task_at("t2", "queued", 10);
        q1.target = "sess-2".into();
        let mut q2 = task_at("t3", "queued", 20);
        q2.target = "sess-2".into();
        let tasks = vec![occupying, q1, q2];

        assert_eq!(queue_predecessor(&tasks, "sess-2"), Some("t3".to_string()));
    }

    #[test]
    fn queue_predecessor_finds_a_reviewer_occupied_pane_with_no_task_of_its_own() {
        // A pane can be occupied purely as a reviewer, with no task
        // targeting it directly.
        let mut reviewing = task_at("t1", "in_review", 0);
        reviewing.target = "sess-3".into();
        reviewing.reviewer = "sess-2".into();
        let tasks = vec![reviewing];

        assert_eq!(queue_predecessor(&tasks, "sess-2"), Some("t1".to_string()));
    }

    // ---- reviewer_gone rendering ----

    #[test]
    fn status_tag_is_unchanged_when_the_reviewer_is_not_gone() {
        assert_eq!(status_tag(&task_at("t1", "pending", 0)), "pending");
    }

    #[test]
    fn render_task_flags_a_task_with_a_gone_reviewer() {
        let mut t = reviewed_task("in_review");
        t.reviewer_gone = true;

        let rendered = render_task(&t);

        assert!(
            rendered.starts_with("[in_review, reviewer gone]"),
            "{rendered}"
        );
        assert!(rendered.contains("reassign_task"), "{rendered}");
    }

    #[test]
    fn render_task_summary_flags_a_task_with_a_gone_reviewer() {
        let mut t = reviewed_task("rework");
        t.reviewer_gone = true;

        let rendered = render_task_summary(&t);

        assert!(
            rendered.starts_with("[rework, reviewer gone]"),
            "{rendered}"
        );
    }

    #[test]
    fn render_open_task_summaries_flags_a_gone_reviewer_in_wait_for_tasks_timeout() {
        // Finding 5: the timeout path used to print bare ids, so a task
        // whose reviewer died gave no hint it needed reassign_task rather
        // than another wait.
        let mut stuck = reviewed_task("in_review");
        stuck.id = "t1".into();
        stuck.reviewer_gone = true;
        let other = task_at("t2", "pending", 0);
        let mine = vec![stuck, other];

        let summaries = render_open_task_summaries(&mine, &["t1".to_string()]);

        assert_eq!(summaries.len(), 1);
        assert!(
            summaries[0].starts_with("[in_review, reviewer gone]"),
            "{}",
            summaries[0]
        );
    }

    #[test]
    fn render_open_task_summaries_keeps_open_s_order_and_skips_the_unknown() {
        let mine = vec![task_at("t1", "pending", 0), task_at("t2", "overdue", 0)];

        let summaries = render_open_task_summaries(&mine, &["t2".to_string(), "t1".to_string()]);

        assert_eq!(summaries.len(), 2);
        assert!(summaries[0].starts_with("[overdue]"), "{}", summaries[0]);
        assert!(summaries[1].starts_with("[pending]"), "{}", summaries[1]);
    }

    // ---- cancel_pending ----

    #[test]
    fn cancel_pending_cancels_an_open_task_with_a_reason() {
        let mut tasks = vec![task_at("t1", "pending", 0)];

        let outcome = cancel_pending(&mut tasks, "t1", "superseded by a later brief", 9_000);

        assert_eq!(outcome, CancelOutcome::Cancelled);
        assert_eq!(tasks[0].status, "cancelled");
        assert_eq!(tasks[0].done_ms, Some(9_000));
        assert!(tasks[0].result.contains("superseded by a later brief"));
    }

    #[test]
    fn cancel_pending_covers_every_open_status() {
        for status in ["pending", "overdue", "in_review", "rework", STATUS_BLOCKED] {
            let mut tasks = vec![task_at("t1", status, 0)];
            assert_eq!(
                cancel_pending(&mut tasks, "t1", "", 0),
                CancelOutcome::Cancelled,
                "{status} should be cancellable"
            );
        }
    }

    #[test]
    fn cancel_pending_reports_a_terminal_task_as_already_terminal_not_an_error() {
        let mut tasks = vec![task_at("t1", "done", 0)];

        let outcome = cancel_pending(&mut tasks, "t1", "", 0);

        assert_eq!(outcome, CancelOutcome::AlreadyTerminal);
        assert_eq!(
            tasks[0].status, "done",
            "a terminal task must not be rewritten"
        );
    }

    #[test]
    fn cancel_pending_reports_an_unknown_id() {
        let mut tasks = vec![task_at("t1", "pending", 0)];
        assert_eq!(
            cancel_pending(&mut tasks, "nope", "", 0),
            CancelOutcome::NotFound
        );
    }

    #[test]
    fn cancel_pending_keeps_a_result_already_submitted() {
        let mut tasks = vec![task_at("t1", "in_review", 0)];
        tasks[0].result = "found two bugs".into();

        cancel_pending(&mut tasks, "t1", "not needed after all", 0);

        assert!(tasks[0].result.contains("found two bugs"));
        assert!(tasks[0].result.contains("not needed after all"));
    }

    #[test]
    fn cancel_pending_without_a_reason_still_says_who_cancelled_it() {
        let mut tasks = vec![task_at("t1", "pending", 0)];
        cancel_pending(&mut tasks, "t1", "", 0);
        assert!(tasks[0].result.contains("Cancelled by the conductor"));
    }

    #[test]
    fn cancel_pending_clears_a_gone_reviewer_flag() {
        // Finding 6: cancelling a flagged task left "reviewer gone" showing on
        // a task that is now terminal and waiting on nobody.
        let mut tasks = vec![task_at("t1", "in_review", 0)];
        tasks[0].reviewer_gone = true;

        cancel_pending(&mut tasks, "t1", "no longer needed", 0);

        assert_eq!(tasks[0].status, "cancelled");
        assert!(!tasks[0].reviewer_gone);
    }

    // ---- reassign_pending ----

    #[test]
    fn reassign_pending_retargets_a_pending_task_and_resets_its_clock() {
        let mut tasks = vec![task_at("t1", "pending", 1_000)];
        let live = vec!["sess-5".to_string()];

        let task = reassign_pending(
            &mut tasks,
            "t1",
            "sess-1",
            Some("sess-5"),
            None,
            &live,
            9_000,
        )
        .unwrap();

        assert_eq!(task.target, "sess-5");
        assert_eq!(task.status, "pending");
        assert_eq!(task.ts_ms, 9_000);
        assert!(task.result.contains("sess-2"));
        assert!(task.result.contains("sess-5"));
    }

    #[test]
    fn reassign_pending_retargets_an_overdue_task_too() {
        let mut tasks = vec![task_at("t1", "overdue", 1_000)];
        let live = vec!["sess-5".to_string()];

        let task = reassign_pending(
            &mut tasks,
            "t1",
            "sess-1",
            Some("sess-5"),
            None,
            &live,
            9_000,
        )
        .unwrap();

        assert_eq!(
            task.status, "pending",
            "a fresh delivery is pending again, not still overdue"
        );
    }

    #[test]
    fn reassign_pending_retargets_an_abandoned_task_reviving_it_as_pending() {
        // The case reassign_task was built for: a target went away, the
        // sweep flipped the task to abandoned, and the conductor wants it
        // redelivered to someone live instead of typing the brief again.
        let mut tasks = vec![task_at("t1", STATUS_ABANDONED, 1_000)];
        tasks[0].done_ms = Some(2_000);
        tasks[0].exchanges = vec![Exchange {
            question: "earlier note".to_string(),
            answer: String::new(),
            asked_ms: 500,
        }];
        let live = vec!["sess-5".to_string()];

        let task = reassign_pending(
            &mut tasks,
            "t1",
            "sess-1",
            Some("sess-5"),
            None,
            &live,
            9_000,
        )
        .unwrap();

        assert_eq!(task.target, "sess-5");
        assert_eq!(task.status, "pending");
        assert_eq!(
            task.done_ms, None,
            "a revived task is open again, so it must not still carry a finish stamp"
        );
        assert_eq!(
            task.exchanges.len(),
            1,
            "retargeting redelivers the brief, it does not erase history"
        );
        assert_eq!(task.exchanges[0].question, "earlier note");
    }

    #[test]
    fn reassign_pending_sets_from_to_the_caller_and_notes_the_old_dispatcher() {
        let mut tasks = vec![task_at("t1", "pending", 1_000)];
        let live = vec!["sess-5".to_string()];

        let task = reassign_pending(
            &mut tasks,
            "t1",
            "sess-9",
            Some("sess-5"),
            None,
            &live,
            9_000,
        )
        .unwrap();

        assert_eq!(
            task.from, "sess-9",
            "the current conductor must own the task or wait_for_tasks refuses it"
        );
        assert!(task.result.contains("sess-1"));
        assert!(task.result.contains("sess-9"));
    }

    #[test]
    fn reassign_pending_leaves_from_alone_when_the_caller_already_owns_it() {
        let mut tasks = vec![task_at("t1", "pending", 1_000)];
        let live = vec!["sess-5".to_string()];

        let task = reassign_pending(
            &mut tasks,
            "t1",
            "sess-1",
            Some("sess-5"),
            None,
            &live,
            9_000,
        )
        .unwrap();

        assert_eq!(task.from, "sess-1");
        assert!(
            !task.result.contains("dispatcher"),
            "no dispatcher change happened, so nothing should say one did"
        );
    }

    #[test]
    fn reassign_pending_refuses_a_target_that_is_not_live() {
        let mut tasks = vec![task_at("t1", "pending", 0)];

        let err =
            reassign_pending(&mut tasks, "t1", "sess-1", Some("sess-5"), None, &[], 0).unwrap_err();

        assert_eq!(err, ReassignError::NotLive("sess-5".to_string()));
        assert_eq!(
            tasks[0].target, "sess-2",
            "a refused reassignment must not mutate the task"
        );
    }

    #[test]
    fn reassign_pending_redelivers_a_pending_or_overdue_task_to_its_own_target() {
        for status in ["pending", "overdue"] {
            let mut tasks = vec![task_at("t1", status, 1_000)];
            let live = vec!["sess-2".to_string()];

            let task = reassign_pending(
                &mut tasks,
                "t1",
                "sess-1",
                Some("sess-2"),
                None,
                &live,
                9_000,
            )
            .unwrap();

            assert_eq!(task.target, "sess-2");
            assert_eq!(task.status, "pending");
            assert_eq!(task.ts_ms, 9_000);
            assert!(task.result.contains("redelivered by conductor to sess-2"));
        }
    }

    #[test]
    fn reassign_pending_refuses_the_same_target_when_nothing_was_typed_or_the_pane_is_gone() {
        for status in [STATUS_QUEUED, STATUS_ABANDONED] {
            let mut tasks = vec![task_at("t1", status, 0)];
            let live = vec!["sess-2".to_string()];
            assert_eq!(
                reassign_pending(&mut tasks, "t1", "sess-1", Some("sess-2"), None, &live, 0)
                    .unwrap_err(),
                ReassignError::SameTarget
            );
            assert_eq!(tasks[0].status, status);
        }
    }

    /// A brief dispatched into a recording `program` pane, with the dispatch's
    /// own Enter already seen and the recording cleared, so whatever arrives
    /// afterwards came from the redelivery.
    #[cfg(target_os = "linux")]
    fn dispatched_to_recording_pane(
        program: &str,
    ) -> (
        Arc<Shared>,
        tempfile::TempDir,
        crate::tests::RecordingPane,
        String,
    ) {
        let (shared, dir) = shared_for_test();
        let pane = crate::tests::RecordingPane::new(&shared.engine, "sess-2", program);
        let sent = shared
            .dispatch_task("sess-1", "sess-2", "audit the parser", "none")
            .unwrap();
        let started = std::time::Instant::now();
        while pane.bytes.lock().unwrap().last() != Some(&b'\r') {
            assert!(started.elapsed() < Duration::from_secs(10), "no Enter");
            thread::sleep(Duration::from_millis(20));
        }
        pane.bytes.lock().unwrap().clear();
        (shared, dir, pane, sent.task_id)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn redelivery_pastes_the_brief_and_leaves_enter_to_the_operator() {
        let (shared, _dir, pane, id) = dispatched_to_recording_pane("codex");
        // A review this pane owes and has not been shown waits behind the
        // brief; it must not count as the pane being busy.
        let mut review = task_at("review", "in_review", 0);
        review.target = "sess-3".into();
        review.reviewer = "sess-2".into();
        review.notice_delivered = false;
        shared.tasks.lock().unwrap().push(review);

        let (task, pasted) = shared
            .reassign_task("sess-1", &id, Some("sess-2"), None)
            .unwrap();
        // A silent pane gets a dispatch's Enter only at the submit ceiling, so
        // waiting any less than that proves nothing.
        thread::sleep(Duration::from_millis(crate::SUBMIT_CEILING_MS + 1_500));

        assert_eq!(pasted, Delivery::Pasted);
        assert_eq!(task.status, "pending");
        let prompt = dispatch_prompt("sess-1", &id, "audit the parser");
        let wire = crate::pane_input::frame("codex", &prompt);
        assert_eq!(*pane.bytes.lock().unwrap(), wire.as_bytes());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn redelivery_refuses_a_pane_whose_input_is_not_a_bracketed_paste() {
        let (shared, _dir, pane, id) = dispatched_to_recording_pane("claude");

        let err = shared
            .reassign_task("sess-1", &id, Some("sess-2"), None)
            .unwrap_err();

        assert_eq!(err, ReassignError::RedeliveryUnsupported);
        assert!(pane.bytes.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn redelivery_refuses_a_busy_pane_instead_of_queueing_an_automatic_submit() {
        let (shared, _dir, pane, id) = dispatched_to_recording_pane("codex");
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("other", "rework", 0));

        let err = shared
            .reassign_task("sess-1", &id, Some("sess-2"), None)
            .unwrap_err();

        assert_eq!(err, ReassignError::RedeliveryBusy);
        assert_eq!(shared.tasks.lock().unwrap()[0].status, "pending");
        assert!(pane.bytes.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn redelivery_refuses_a_pane_held_by_a_headless_run() {
        let (shared, _dir, pane, id) = dispatched_to_recording_pane("codex");
        shared
            .headless_running
            .lock()
            .unwrap()
            .insert("headless".into(), "sess-2".into());

        let outcome = shared.reassign_task("sess-1", &id, Some("sess-2"), None);

        assert_eq!(outcome.map(|_| ()), Err(ReassignError::RedeliveryBusy));
        assert_eq!(shared.tasks.lock().unwrap()[0].status, "pending");
        assert!(pane.bytes.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_result_stored_while_redelivery_waits_for_the_pane_stops_the_paste() {
        let (shared, _dir, pane, id) = dispatched_to_recording_pane("codex");
        let weak = Arc::downgrade(&shared);
        let task_id = id.clone();
        shared.set_test_seam(move |label| {
            if label == "reassign_before_pane_lock" {
                weak.upgrade()
                    .unwrap()
                    .finish_task("sess-2", &task_id, "the audit is clean")
                    .unwrap();
            }
        });

        let (task, pasted) = shared
            .reassign_task("sess-1", &id, Some("sess-2"), None)
            .unwrap();

        assert_eq!(pasted, Delivery::None);
        assert_eq!(task.status, "done");
        assert!(task.result.contains("the audit is clean"));
        assert!(pane.bytes.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_retarget_overtaken_while_waiting_for_the_pane_types_nothing() {
        for overtaken_by in ["a result", "another retarget"] {
            let (shared, _dir, old, id) = dispatched_to_recording_pane("codex");
            let new = crate::tests::RecordingPane::new(&shared.engine, "sess-3", "codex");
            let weak = Arc::downgrade(&shared);
            let task_id = id.clone();
            shared.set_test_seam(move |label| {
                if label != "reassign_before_pane_lock" {
                    return;
                }
                let shared = weak.upgrade().unwrap();
                if overtaken_by == "a result" {
                    shared.finish_task("sess-3", &task_id, "done").unwrap();
                } else {
                    shared.tasks.lock().unwrap()[0].target = "sess-4".into();
                }
            });

            let (_, delivered) = shared
                .reassign_task("sess-1", &id, Some("sess-3"), None)
                .unwrap();

            assert_eq!(delivered, Delivery::None, "{overtaken_by}");
            assert!(old.bytes.lock().unwrap().is_empty(), "{overtaken_by}");
            assert!(new.bytes.lock().unwrap().is_empty(), "{overtaken_by}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn completion_cannot_land_between_the_redelivery_check_and_its_write() {
        let (shared, _dir, pane, id) = dispatched_to_recording_pane("codex");
        let weak = Arc::downgrade(&shared);
        let task_id = id.clone();
        let finisher = Arc::new(Mutex::new(None));
        let slot = finisher.clone();
        shared.set_test_seam(move |label| {
            if label != "reassign_before_write" {
                return;
            }
            let shared = weak.upgrade().unwrap();
            let (worker, id) = (shared.clone(), task_id.clone());
            *slot.lock().unwrap() = Some(thread::spawn(move || {
                worker.finish_task("sess-2", &id, "done").unwrap();
            }));
            thread::sleep(Duration::from_millis(100));
            assert_eq!(shared.tasks.lock().unwrap()[0].status, "pending");
        });

        let (_, pasted) = shared
            .reassign_task("sess-1", &id, Some("sess-2"), None)
            .unwrap();
        let handle = finisher.lock().unwrap().take().expect("seam not reached");
        handle.join().unwrap();

        assert_eq!(pasted, Delivery::Pasted);
        assert_eq!(shared.tasks.lock().unwrap()[0].status, "done");
        assert!(!pane.bytes.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_queued_task_promoted_mid_call_is_not_submitted_a_second_time() {
        let (shared, _dir) = shared_for_test();
        let pane = crate::tests::RecordingPane::new(&shared.engine, "sess-2", "claude");
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("waiting", "queued", 0));
        let weak = Arc::downgrade(&shared);
        // Stands in for a drain that promotes and types the task between the
        // call's first read of it and its mutation.
        shared.set_test_seam(move |label| {
            if label == "reassign_before_mutation" {
                weak.upgrade().unwrap().tasks.lock().unwrap()[0].status = "pending".into();
            }
        });

        let outcome = shared.reassign_task("sess-1", "waiting", Some("sess-2"), None);

        assert_eq!(outcome.map(|_| ()), Err(ReassignError::SameTarget));
        assert!(pane.bytes.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    fn reassign_to_same_target(shared: &Arc<Shared>, id: &str) -> String {
        shared.set_conductor(Some("sess-1".to_string()));
        BrainHandler::bound_to(shared.clone(), "sess-1".into()).reassign_task(Parameters(
            super::ReassignArgs {
                task_id: id.into(),
                target: "sess-2".into(),
                reviewer: String::new(),
            },
        ))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_redelivery_paste_leaves_the_task_pending_and_says_so() {
        let (shared, _dir, pane, id) = dispatched_to_recording_pane("codex");
        let bytes = pane.bytes.clone();
        let pane = Mutex::new(Some(pane));
        // The session goes away after every check has passed.
        shared.set_test_seam(move |label| {
            if label == "reassign_before_write" {
                drop(pane.lock().unwrap().take());
            }
        });

        let reply = reassign_to_same_target(&shared, &id);

        assert!(reply.contains("delivery did not happen"), "{reply}");
        assert!(!reply.contains("NOT submitted"), "{reply}");
        assert_eq!(shared.tasks.lock().unwrap()[0].status, "pending");
        assert!(bytes.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_tool_reply_tells_the_conductor_a_redelivery_was_not_submitted() {
        let (shared, _dir, _pane, id) = dispatched_to_recording_pane("codex");

        let reply = reassign_to_same_target(&shared, &id);

        assert!(reply.contains("NOT submitted"), "{reply}");
        assert!(reply.contains("press Enter"), "{reply}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_tool_reply_names_why_a_redelivery_was_refused() {
        let (shared, _dir, _pane, id) = dispatched_to_recording_pane("claude");
        let reply = reassign_to_same_target(&shared, &id);
        assert!(reply.contains("only a Codex pane"), "{reply}");

        let (shared, _dir, _pane, id) = dispatched_to_recording_pane("codex");
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("other", "rework", 0));
        let reply = reassign_to_same_target(&shared, &id);
        assert!(reply.contains("other work holds that pane"), "{reply}");
    }

    #[test]
    fn reassign_pending_refuses_to_retarget_onto_the_reviewer() {
        // Finding 1, second round: without this, a pending task can be
        // retargeted to its own reviewer, who then submits and calls
        // review_task on its own work. Mirrors ReviewerIsTarget from the
        // other direction.
        let mut tasks = vec![task_at("t1", "pending", 0)];
        tasks[0].reviewer = "sess-5".into();
        let live = vec!["sess-5".to_string()];
        assert_eq!(
            reassign_pending(&mut tasks, "t1", "sess-1", Some("sess-5"), None, &live, 0)
                .unwrap_err(),
            ReassignError::TargetIsReviewer
        );
        assert_eq!(
            tasks[0].target, "sess-2",
            "a refused reassignment must not mutate the task"
        );
    }

    #[test]
    fn reassign_pending_refuses_to_retarget_work_already_submitted() {
        let mut tasks = vec![task_at("t1", "in_review", 0)];
        let live = vec!["sess-5".to_string()];
        assert_eq!(
            reassign_pending(&mut tasks, "t1", "sess-1", Some("sess-5"), None, &live, 0)
                .unwrap_err(),
            ReassignError::NotOpenForRetarget
        );
    }

    #[test]
    fn reassign_pending_hands_in_review_work_to_a_new_reviewer() {
        let mut tasks = vec![task_at("t1", "in_review", 0)];
        tasks[0].reviewer = "sess-9".into();
        tasks[0].reviewer_gone = true;
        let live = vec!["sess-5".to_string()];

        let task =
            reassign_pending(&mut tasks, "t1", "sess-1", None, Some("sess-5"), &live, 0).unwrap();

        assert_eq!(task.reviewer, "sess-5");
        assert_eq!(
            task.status, "in_review",
            "reassigning the reviewer does not change the status"
        );
        assert!(
            !task.reviewer_gone,
            "the newly named reviewer was just checked live"
        );
        assert!(task.result.contains("sess-9"));
        assert!(task.result.contains("sess-5"));
    }

    #[test]
    fn reassign_pending_hands_rework_to_a_new_reviewer_too() {
        let mut tasks = vec![task_at("t1", "rework", 0)];
        tasks[0].reviewer = "sess-9".into();
        let live = vec!["sess-5".to_string()];

        let task =
            reassign_pending(&mut tasks, "t1", "sess-1", None, Some("sess-5"), &live, 0).unwrap();

        assert_eq!(task.reviewer, "sess-5");
        assert_eq!(task.status, "rework");
    }

    #[test]
    fn reassign_pending_refuses_a_reviewer_that_is_not_live() {
        let mut tasks = vec![task_at("t1", "in_review", 0)];
        tasks[0].reviewer = "sess-9".into();
        assert_eq!(
            reassign_pending(&mut tasks, "t1", "sess-1", None, Some("sess-5"), &[], 0).unwrap_err(),
            ReassignError::NotLive("sess-5".to_string())
        );
    }

    #[test]
    fn reassign_pending_refuses_the_same_reviewer() {
        let mut tasks = vec![task_at("t1", "in_review", 0)];
        tasks[0].reviewer = "sess-9".into();
        let live = vec!["sess-9".to_string()];
        assert_eq!(
            reassign_pending(&mut tasks, "t1", "sess-1", None, Some("sess-9"), &live, 0)
                .unwrap_err(),
            ReassignError::SameReviewer
        );
    }

    #[test]
    fn reassign_pending_refuses_the_target_as_its_own_reviewer() {
        let mut tasks = vec![task_at("t1", "in_review", 0)];
        tasks[0].reviewer = "sess-9".into();
        let live = vec!["sess-2".to_string()]; // sess-2 is the task's target
        assert_eq!(
            reassign_pending(&mut tasks, "t1", "sess-1", None, Some("sess-2"), &live, 0)
                .unwrap_err(),
            ReassignError::ReviewerIsTarget
        );
    }

    #[test]
    fn reassign_pending_refuses_to_reassign_a_reviewer_on_pending_work() {
        let mut tasks = vec![task_at("t1", "pending", 0)];
        let live = vec!["sess-5".to_string()];
        assert_eq!(
            reassign_pending(&mut tasks, "t1", "sess-1", None, Some("sess-5"), &live, 0)
                .unwrap_err(),
            ReassignError::NotOpenForReview
        );
    }

    #[test]
    fn reassign_pending_refuses_when_neither_field_is_given() {
        let mut tasks = vec![task_at("t1", "pending", 0)];
        assert_eq!(
            reassign_pending(
                &mut tasks,
                "t1",
                "sess-1",
                None,
                None,
                &["sess-5".to_string()],
                0
            )
            .unwrap_err(),
            ReassignError::AmbiguousChange
        );
    }

    #[test]
    fn reassign_pending_refuses_both_fields_at_once() {
        let mut tasks = vec![task_at("t1", "pending", 0)];
        let live = vec!["sess-5".to_string(), "sess-6".to_string()];
        assert_eq!(
            reassign_pending(
                &mut tasks,
                "t1",
                "sess-1",
                Some("sess-5"),
                Some("sess-6"),
                &live,
                0
            )
            .unwrap_err(),
            ReassignError::AmbiguousChange
        );
    }

    #[test]
    fn reassign_pending_reports_an_unknown_id() {
        let mut tasks = vec![task_at("t1", "pending", 0)];
        assert_eq!(
            reassign_pending(
                &mut tasks,
                "nope",
                "sess-1",
                Some("sess-5"),
                None,
                &["sess-5".to_string()],
                0
            )
            .unwrap_err(),
            ReassignError::NotFound
        );
    }

    // ---- halt race across the lock, third round: one synchronization boundary ----
    //
    // Round two closed the race with a snapshot captured inside the lock
    // plus a pre-delivery status re-check (`reassignment_still_deliverable`,
    // now gone). That fixed the read `persist_task` used to do, but left two
    // gaps of its own: the journal append for the mutation still happened
    // after the lock was released, so `set_halted` could still cancel and
    // journal first; and the re-check itself read the status through a
    // second, separate lock acquisition, leaving the same kind of gap one
    // step later. `reassign_task` and `cancel_tasks` now hold the `tasks`
    // lock across the mutation, the journal append, and (for a retarget)
    // delivery, so there is no window left for anything to land in between.

    #[test]
    fn set_halted_cannot_touch_a_task_whose_reassignment_holds_the_lock() {
        // The fix is exactly this lock: `reassign_task` now holds `tasks`
        // across its mutation, its journal append, and delivery, so
        // `set_halted`'s cancel loop -- which needs that same lock --
        // cannot run until that whole section releases it. This test
        // cannot pause `reassign_task` itself mid-body to prove the exact
        // interleaving end to end: `engine` is a concrete `SessionManager`
        // here, not a trait object, so there is no seam to freeze it at the
        // `submit_to` call, the same gap already noted on
        // `a_refused_dispatch_charges_nothing_and_records_nothing`. What is
        // testable, and is the actual mechanism the fix relies on, is that
        // holding the same lock `reassign_task` holds blocks `set_halted`
        // exactly as `reassign_task`'s own hold would.
        let (shared, dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", "pending", 0));

        let started = Arc::new(AtomicBool::new(false));
        let guard = shared.tasks.lock().unwrap();

        let halting = thread::spawn({
            let shared = shared.clone();
            let started = started.clone();
            move || {
                started.store(true, Ordering::SeqCst);
                shared.set_halted(true);
            }
        });

        while !started.load(Ordering::SeqCst) {
            thread::yield_now();
        }
        thread::sleep(Duration::from_millis(50));
        assert_eq!(
            guard.iter().find(|t| t.id == "t1").unwrap().status,
            "pending",
            "set_halted must not touch this task while its lock is held elsewhere"
        );

        drop(guard);
        halting.join().unwrap();

        assert_eq!(
            shared.tasks.lock().unwrap()[0].status,
            "cancelled",
            "set_halted must still run once the lock is free"
        );
        let reloaded = load_brain(dir.path());
        assert_eq!(reloaded.tasks[0].status, "cancelled");
    }

    // ---- fourth round: every writer journals under the lock ----
    //
    // The third round's fix only reached `reassign_task` and `cancel_tasks`.
    // `tasks_from`'s overdue flip, `reconcile_abandoned`, `review_task`,
    // `finish_task`, `ask_task_question`, and `answer_task_question` all had
    // the identical shape: mutate under one lock acquisition, release it,
    // then append under a second, separate one, leaving the same gap for a
    // second writer to land in between. `mutate_and_journal` makes this
    // structural: it is now the only place `StoreRecord::Task` is
    // constructed for a write, so every one of these routes through it (see
    // `mutate_and_journal`'s own doc comment). What follows are persistence
    // checks per newly routed writer, proving each one's record actually
    // reaches the journal, rather than re-proving the lock's mutual
    // exclusion once per call site, which `mutate_and_journal` and
    // `set_halted_cannot_touch_a_task_whose_reassignment_holds_the_lock`
    // above already establish generically.

    #[test]
    fn set_halted_cannot_run_while_a_delivery_holds_the_gate() {
        // The other half of this round: `submit_to` now runs outside the
        // task mutex, under `delivery` instead, so this is what has to
        // block `set_halted` in its place. Same mechanism as the task-mutex
        // test above, aimed at the new gate.
        let (shared, _dir) = shared_for_test();

        let started = Arc::new(AtomicBool::new(false));
        let delivering = shared.delivery.read().unwrap();

        let halting = thread::spawn({
            let shared = shared.clone();
            let started = started.clone();
            move || {
                started.store(true, Ordering::SeqCst);
                shared.set_halted(true);
            }
        });

        while !started.load(Ordering::SeqCst) {
            thread::yield_now();
        }
        thread::sleep(Duration::from_millis(50));
        assert!(
            !shared.is_halted(),
            "set_halted must not complete while a delivery holds the gate"
        );

        drop(delivering);
        halting.join().unwrap();
        assert!(
            shared.is_halted(),
            "set_halted must still run once the gate is free"
        );
    }

    #[test]
    fn shared_mutate_and_journal_writes_before_returning() {
        let (shared, dir) = shared_for_test();
        let t = task_at("t1", "pending", 0);
        shared.mutate_and_journal(|tasks| {
            tasks.push(t.clone());
            ((), vec![t])
        });
        let reloaded = load_brain(dir.path());
        assert_eq!(reloaded.tasks.len(), 1);
        assert_eq!(reloaded.tasks[0].id, "t1");
    }

    #[test]
    fn shared_review_task_journals_before_returning() {
        let (shared, dir) = shared_for_test();
        let mut t = task_at("t1", "in_review", 0);
        t.reviewer = "sess-9".into();
        shared.tasks.lock().unwrap().push(t);

        shared
            .review_task("sess-9", "t1", true, "looks good")
            .unwrap();

        let reloaded = load_brain(dir.path());
        assert_eq!(reloaded.tasks[0].status, "done");
        assert_eq!(reloaded.tasks[0].findings, "looks good");
    }

    #[test]
    fn shared_finish_task_journals_before_returning() {
        let (shared, dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", "pending", 0));

        shared
            .finish_task("sess-2", "t1", "the audit is clean")
            .unwrap();

        let reloaded = load_brain(dir.path());
        assert_eq!(reloaded.tasks[0].status, "done");
        assert_eq!(reloaded.tasks[0].result, "the audit is clean");
    }

    #[test]
    fn shared_ask_and_answer_task_question_each_journal_before_returning() {
        let (shared, dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", "pending", 0));

        shared
            .ask_task_question("sess-2", "t1", "what format?")
            .unwrap();
        let after_ask = load_brain(dir.path());
        assert_eq!(after_ask.tasks[0].status, STATUS_BLOCKED);

        shared
            .answer_task_question("sess-1", "t1", "use JSON")
            .unwrap();
        let after_answer = load_brain(dir.path());
        assert_eq!(after_answer.tasks[0].status, "pending");
        assert_eq!(after_answer.tasks[0].exchanges[0].answer, "use JSON");
    }

    #[test]
    fn shared_mark_delivery_failed_journals_before_returning() {
        let (shared, dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", "pending", 0));

        shared.mark_delivery_failed("t1");

        let reloaded = load_brain(dir.path());
        assert_eq!(reloaded.tasks[0].status, "error");
    }

    #[test]
    fn shared_task_status_journals_the_abandon_sweep_before_returning() {
        // Not the overdue flip `age` performs: `task_status` calls
        // `reconcile_abandoned` first, and `shared_for_test`'s engine
        // reports nothing live, so a pending task with an unreachable
        // target is swept to abandoned before `age` ever sees it, the
        // same reason `shared_reassign_task_refuses_a_reviewer_that_is_not_live`
        // reaches for `in_review` instead of `pending`. `age`'s own flip
        // is already covered directly and purely by
        // `age_marks_a_stale_pending_task_overdue_but_leaves_other_statuses_alone`;
        // reaching it through `task_status` at the `Shared` level, past a
        // live target this fixture cannot provide, is the residual gap.
        // What this can still check is that `task_status`'s own call
        // into `mutate_and_journal` (via `reconcile_abandoned`) still
        // reaches the target it asked about.
        let (shared, dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", "pending", 0));

        let t = shared.task_status("sess-1", "t1").unwrap();

        assert_eq!(t.status, STATUS_ABANDONED);
        let reloaded = load_brain(dir.path());
        assert_eq!(reloaded.tasks[0].status, STATUS_ABANDONED);
    }

    // ---- fifth round: the delivery gate covers the mutation, and cancel_tasks takes it too ----
    //
    // Two gaps the fourth round's gate left open. `reassign_task` only took
    // `delivery` for the write itself, after the retarget mutation had
    // already happened and been journaled: a Stop landing between the
    // top-level `is_halted` check and the mutation could still turn an
    // overdue or abandoned task pending after the halt, because
    // `set_halted`'s own cancel loop only ever touches tasks that are
    // already "pending" and so never sees one retargeted after it has
    // already run. And `cancel_tasks` never took the gate at all, so a
    // cancel could still land between a delivery path's status check and
    // its `submit_to` call. Fixed by moving `reassign_task`'s
    // `delivery.read()` to before the mutation, and giving `cancel_tasks`
    // the same exclusive hold `set_halted` already has.

    #[test]
    fn reassign_task_cannot_mutate_a_task_while_a_delivery_holds_the_gate() {
        // Same mechanism, same technique, as
        // `set_halted_cannot_run_while_a_delivery_holds_the_gate`, but
        // anchored at the point that changed this round: the gate now
        // covers `reassign_task`'s own mutation, not only its write, so
        // holding it here must block `set_halted` from starting at all --
        // not just from finishing. An overdue task is used deliberately:
        // `set_halted`'s cancel loop would never touch it even if it did
        // run, which is exactly why the mutation itself has to be inside
        // the gate rather than left to race it.
        let (shared, dir) = shared_for_test();
        // Through `mutate_and_journal`, not a raw push, so the journal
        // already holds an "overdue" record for `t1` to compare the final
        // one against: `set_halted`'s cancel loop skips this task entirely,
        // so nothing else would ever journal it if this test's own setup
        // did not.
        let t1 = task_at("t1", "overdue", 0);
        shared.mutate_and_journal(|tasks| {
            tasks.push(t1.clone());
            ((), vec![t1])
        });

        let started = Arc::new(AtomicBool::new(false));
        let delivering = shared.delivery.read().unwrap();

        let halting = thread::spawn({
            let shared = shared.clone();
            let started = started.clone();
            move || {
                started.store(true, Ordering::SeqCst);
                shared.set_halted(true);
            }
        });

        while !started.load(Ordering::SeqCst) {
            thread::yield_now();
        }
        thread::sleep(Duration::from_millis(50));
        assert!(
            !shared.is_halted(),
            "set_halted must not run while reassign_task's gate is held, even before its own mutation"
        );
        assert_eq!(shared.tasks.lock().unwrap()[0].status, "overdue");

        drop(delivering);
        halting.join().unwrap();
        assert!(shared.is_halted());

        // set_halted's cancel loop never touches an overdue task, so this
        // one is exactly where it started: the point of holding the gate
        // through the mutation is that reassign_task, not set_halted, is
        // the only thing that gets to decide what happens to it next.
        let reloaded = load_brain(dir.path());
        assert_eq!(reloaded.tasks[0].status, "overdue");
    }

    #[test]
    fn cancel_tasks_cannot_run_while_a_delivery_holds_the_gate() {
        let (shared, dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", "pending", 0));

        let started = Arc::new(AtomicBool::new(false));
        let delivering = shared.delivery.read().unwrap();

        let cancelling = thread::spawn({
            let shared = shared.clone();
            let started = started.clone();
            move || {
                started.store(true, Ordering::SeqCst);
                shared.cancel_tasks(&["t1".to_string()], "no longer needed")
            }
        });

        while !started.load(Ordering::SeqCst) {
            thread::yield_now();
        }
        thread::sleep(Duration::from_millis(50));
        assert_eq!(
            shared.tasks.lock().unwrap()[0].status,
            "pending",
            "cancel_tasks must not run while a delivery holds the gate"
        );

        drop(delivering);
        let results = cancelling.join().unwrap();

        assert_eq!(results[0], ("t1".to_string(), CancelOutcome::Cancelled));
        let reloaded = load_brain(dir.path());
        assert_eq!(reloaded.tasks[0].status, "cancelled");
    }

    // ---- note_session: a reconnected pane's kind must not go stale ----

    #[test]
    fn note_session_records_a_new_session() {
        let (shared, _dir) = shared_for_test();
        shared.note_session("sess-9", "codex", "sonnet");

        let sessions = shared.sessions_snapshot();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].kind, "codex");
        assert_eq!(sessions[0].model, "sonnet");
    }

    #[test]
    fn note_session_refreshes_the_kind_when_a_pane_reconnects_differently() {
        let (shared, dir) = shared_for_test();
        shared.note_session("sess-1", "codex", "");

        shared.note_session("sess-1", "claude", "");

        let sessions = shared.sessions_snapshot();
        assert_eq!(
            sessions.len(),
            1,
            "a reconnect must not duplicate the roster entry"
        );
        assert_eq!(sessions[0].kind, "claude");

        // Persisted, not just held in memory: a reload must see the refresh.
        let reloaded = load_brain(dir.path());
        assert_eq!(reloaded.sessions.len(), 1);
        assert_eq!(reloaded.sessions[0].kind, "claude");
    }

    #[test]
    fn note_session_refreshes_the_model_when_a_pane_reconnects_with_a_different_model() {
        let (shared, dir) = shared_for_test();
        shared.note_session("sess-1", "claude", "sonnet");

        shared.note_session("sess-1", "claude", "opus");

        let sessions = shared.sessions_snapshot();
        assert_eq!(
            sessions.len(),
            1,
            "a reconnect must not duplicate the roster entry"
        );
        assert_eq!(sessions[0].model, "opus");

        // Persisted, not just held in memory: a reload must see the refresh.
        let reloaded = load_brain(dir.path());
        assert_eq!(reloaded.sessions.len(), 1);
        assert_eq!(reloaded.sessions[0].model, "opus");
    }

    #[test]
    fn note_session_is_a_no_op_when_neither_kind_nor_model_has_changed() {
        let (shared, dir) = shared_for_test();
        shared.note_session("sess-1", "codex", "");
        shared.note_session("sess-1", "codex", "");

        // Only one record should have been appended; the file it would have
        // grown is the cheapest way to see a silent extra write.
        let contents = std::fs::read_to_string(dir.path().join("brain.jsonl")).unwrap();
        assert_eq!(contents.lines().count(), 1);
    }

    #[test]
    fn note_session_does_not_drain_a_pane_that_has_not_connected_yet() {
        // note_session runs at MCP-wiring time in spawn_session, before the
        // PTY or its engine handle exist. An earlier version drained from
        // here, which meant a restart errored every restored pane's queue
        // at spawn time, against a handle the engine did not have yet: a
        // failed attempt that was never actually attempted. A queued task
        // must survive this call untouched.
        let (shared, _dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", STATUS_QUEUED, 0));

        shared.note_session("sess-2", "claude", "sonnet");

        assert_eq!(shared.tasks_snapshot()[0].status, STATUS_QUEUED);
    }

    #[test]
    fn note_session_clears_connected_so_a_respawned_pane_must_reconnect() {
        // The readiness flag resets on respawn: a pane already marked
        // connected must go back to not-connected the moment note_session
        // says a fresh incarnation is starting, so a stale connection from
        // the last one cannot make the new one look ready before it is.
        let (shared, _dir) = shared_for_test();
        shared.mark_connected("sess-2");
        assert!(shared.is_connected("sess-2"), "sanity: it was connected");

        shared.note_session("sess-2", "claude", "sonnet");

        assert!(!shared.is_connected("sess-2"));
    }

    #[test]
    fn drain_pane_refuses_to_attempt_against_a_pane_that_has_never_connected() {
        // Isolates the gate itself, independent of any trigger: even a
        // direct drain_pane call must not touch a queued task ahead of a
        // connection, which is the property the two note_session tests
        // above and mark_connected's own test below all rest on.
        let (shared, _dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", STATUS_QUEUED, 0));

        shared.drain_pane("sess-2");

        assert_eq!(shared.tasks_snapshot()[0].status, STATUS_QUEUED);
    }

    /// One HTTP/1.1 POST to a session endpoint, returning everything read
    /// until the stream closes, `until` appears, or ten seconds pass.
    /// `headers` are sent as given; `Host` defaults to the loopback address
    /// an agent's config carries unless a header overrides it.
    fn post_to_session_endpoint(
        port: u16,
        headers: &[(&str, &str)],
        body: &str,
        until: &str,
    ) -> String {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut head = String::new();
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("host"))
        {
            head.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
        }
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        let request = format!(
            "POST /mcp HTTP/1.1\r\n{head}\
             Content-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).expect("write");
        let mut seen = Vec::new();
        let mut chunk = [0u8; 4096];
        // Generous on purpose: a passing request returns in milliseconds, so
        // the deadline only costs time when something is already wrong.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => seen.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
            if String::from_utf8_lossy(&seen).contains(until) {
                break;
            }
        }
        String::from_utf8_lossy(&seen).into_owned()
    }

    /// Stops a test's session endpoint when the test ends, pass or panic.
    struct StopOnDrop(Option<super::SessionServer>);

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            if let Some(server) = self.0.take() {
                server.shutdown();
            }
        }
    }

    #[test]
    fn a_session_endpoint_serves_an_mcp_client_over_real_http_and_only_with_its_token() {
        // The one test that drives a session endpoint the way an agent CLI
        // does: a TCP connection, HTTP POSTs, a bearer token, an MCP session
        // id. Every other test here calls the handler directly, so nothing
        // else would notice an rmcp upgrade that changed what the transport
        // accepts (its Host check, its session and protocol-version
        // handling, how it serves and calls tools) or a slip in the bearer
        // middleware's wiring.
        let (shared, _dir) = shared_for_test();
        let guard = StopOnDrop(Some(
            super::start_session_server(shared, "sess-http".to_string()).expect("server"),
        ));
        let server = guard.0.as_ref().unwrap();
        let port = server.port;
        let bearer = format!("Bearer {}", server.token);
        let end_of_headers = "\r\n\r\n";
        let initialize = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"probe","version":"0"}}}"#;

        let ok = post_to_session_endpoint(
            port,
            &[("Authorization", &bearer)],
            initialize,
            "serverInfo",
        );
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
        assert!(ok.contains(r#""protocolVersion":"2025-11-25""#), "{ok}");
        assert!(ok.contains("serverInfo"), "{ok}");
        let mcp_session = ok
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| value.trim().to_string())
            })
            .expect("initialize returns an Mcp-Session-Id");
        let in_session = [
            ("Authorization", bearer.as_str()),
            ("Mcp-Session-Id", mcp_session.as_str()),
            ("MCP-Protocol-Version", "2025-11-25"),
        ];

        let initialized = post_to_session_endpoint(
            port,
            &in_session,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            end_of_headers,
        );
        assert!(initialized.starts_with("HTTP/1.1 202"), "{initialized}");
        let tools = post_to_session_endpoint(
            port,
            &in_session,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "get_shared_context",
        );
        assert!(tools.starts_with("HTTP/1.1 200"), "{tools}");
        assert!(tools.contains("get_shared_context"), "{tools}");
        let called = post_to_session_endpoint(
            port,
            &in_session,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_shared_context","arguments":{}}}"#,
            "No shared context yet",
        );
        assert!(called.starts_with("HTTP/1.1 200"), "{called}");
        assert!(called.contains("No shared context yet"), "{called}");

        // The token is necessary: wrong or absent, nothing reaches rmcp.
        let wrong = post_to_session_endpoint(
            port,
            &[("Authorization", "Bearer not-the-token")],
            initialize,
            end_of_headers,
        );
        assert!(wrong.starts_with("HTTP/1.1 401"), "{wrong}");
        let missing = post_to_session_endpoint(port, &[], initialize, end_of_headers);
        assert!(missing.starts_with("HTTP/1.1 401"), "{missing}");
        // And not sufficient: a request that names another host is the shape
        // of a DNS-rebinding page, and rmcp's default Host allowlist turns it
        // away even with the right token.
        let foreign_host = post_to_session_endpoint(
            port,
            &[("Authorization", &bearer), ("Host", "evil.example")],
            initialize,
            end_of_headers,
        );
        assert!(foreign_host.starts_with("HTTP/1.1 403"), "{foreign_host}");
    }

    #[cfg(unix)]
    #[test]
    fn the_agy_bridge_reaches_a_real_session_endpoint_and_is_that_session() {
        // agy cannot be pointed at a pane's endpoint directly, so it reaches
        // it through scripts/agy/pantheon_mcp_bridge.py. The bridge's own
        // tests run it against a stand-in; this one runs it against the real
        // transport, the way the test above does for a direct client, so a
        // change in what rmcp requires of a client (session id, protocol
        // version header, how answers are streamed) fails here and not in a
        // pane.
        use crate::agy::tests::BridgeProcess;

        let (shared, _dir) = shared_for_test();
        let guard = StopOnDrop(Some(
            super::start_session_server(shared.clone(), "sess-agy".to_string()).expect("server"),
        ));
        let server = guard.0.as_ref().unwrap();
        let url = format!("http://127.0.0.1:{}/mcp", server.port);
        let (_, env) = crate::agy::wiring(&url, Some(&server.token));
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let mut bridge = BridgeProcess::start(&env);

        // agy's client opens with `server/discover`. The bridge turns that
        // away itself, so the pane is not counted as connected by a call that
        // starts no session, and the client goes on to `initialize`.
        bridge.send(r#"{"jsonrpc":"2.0","id":0,"method":"server/discover"}"#);
        let discovery = bridge.recv();
        assert_eq!(discovery["id"], 0, "{discovery}");
        assert_eq!(discovery["error"]["code"], -32601, "{discovery}");
        assert!(!shared.is_connected("sess-agy"));

        bridge.send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"agy","version":"0"}}}"#);
        let hello = bridge.recv();
        assert_eq!(hello["id"], 1, "{hello}");
        assert_eq!(hello["result"]["protocolVersion"], "2025-11-25", "{hello}");
        assert!(hello["result"]["serverInfo"].is_object(), "{hello}");
        // The connect-time briefing every agent CLI is given reaches agy too.
        assert!(
            hello["result"]["instructions"]
                .as_str()
                .is_some_and(|text| !text.is_empty()),
            "{hello}"
        );

        bridge.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        bridge.send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
        let tools = bridge.recv();
        assert_eq!(tools["id"], 2, "{tools}");
        let names: Vec<&str> = tools["result"]["tools"]
            .as_array()
            .expect("a tool list")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"get_shared_context"), "{names:?}");
        assert!(names.contains(&"list_sessions"), "{names:?}");

        bridge.send(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_shared_context","arguments":{}}}"#);
        let called = bridge.recv();
        assert_eq!(called["id"], 3, "{called}");
        assert!(
            called.to_string().contains("No shared context yet"),
            "{called}"
        );
        // The endpoint heard from this session, which is what marks the pane
        // connected and lets queued work be delivered to it.
        assert!(shared.is_connected("sess-agy"));
        assert!(bridge.finish().is_empty());

        // Another pane's token does not open this pane's endpoint.
        let mut stranger = BridgeProcess::start(&[
            (crate::agy::URL_ENV, &url),
            (crate::agy::TOKEN_ENV, "not-the-token"),
        ]);
        stranger.send(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        let refused = stranger.recv();
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("HTTP 401")),
            "{refused}"
        );
    }

    #[test]
    fn mark_connected_is_what_actually_drains_a_pane() {
        // The other half of the note_session fix: delivery is not gone,
        // just moved to the moment a pane's MCP endpoint actually hears
        // from it. shared_for_test's engine still reports nothing live, so
        // the observable proof is the one the other drain-trigger tests
        // use: a queued task flips to error on the attempted, failed
        // delivery.
        //
        // What this does not, and cannot, show: the real wiring in
        // start_session_server (the per-session handler factory) and the
        // shared endpoint's set_session_identity are what actually call
        // mark_connected in the running app; neither runs a live HTTP
        // client against this fixture, so only mark_connected itself is
        // exercised here, directly, standing in for both.
        let (shared, _dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", STATUS_QUEUED, 0));
        assert!(!shared.is_connected("sess-2"), "sanity: not connected yet");

        shared.mark_connected("sess-2");

        assert!(shared.is_connected("sess-2"));
        assert_eq!(shared.tasks_snapshot()[0].status, "error");
    }

    #[test]
    fn set_session_identity_on_the_shared_endpoint_drains_the_pane() {
        let (shared, _dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", STATUS_QUEUED, 0));
        let handler = BrainHandler::new(shared.clone());

        handler.set_session_identity(Parameters(Identify {
            name: "sess-2".to_string(),
            kind: "claude".to_string(),
            room: String::new(),
        }));

        assert_eq!(shared.tasks_snapshot()[0].status, "error");
    }

    #[test]
    fn set_dir_sweeps_every_connected_pane_not_bare_liveness() {
        // Switched from live_ids() to `connected` specifically so this
        // would stop being untestable: shared_for_test's engine always
        // reports nothing live, but `connected` is ordinary state this
        // fixture can drive directly, so the sweep itself is now exercised
        // here rather than only trusted by inspection. The queued task has
        // to live in the *new* dir's journal, because set_dir replaces
        // `tasks` wholesale with whatever that journal holds; it is
        // `connected` (in-memory, carried across the switch) that this
        // test is proving actually gets swept.
        let (shared, _old_dir) = shared_for_test();
        shared
            .connected
            .lock()
            .unwrap()
            .insert("sess-2".to_string());

        let new_dir = tempfile::tempdir().expect("tempdir");
        append_record(
            new_dir.path(),
            &StoreRecord::Task(Box::new(task_at("t1", STATUS_QUEUED, 0))),
        )
        .unwrap();

        // This test is an in-run round trip. First-ever loads deliberately
        // retire old queued assignments rather than replaying them.
        shared
            .loaded_dirs
            .lock()
            .unwrap()
            .insert(new_dir.path().canonicalize().unwrap());
        shared.set_dir(new_dir.path().to_path_buf());

        assert_eq!(shared.tasks_snapshot()[0].status, "error");
    }

    // ---- merge_live_identity: a pane's identity survives a set_dir switch ----
    //
    // Measured 2026-09-03 on the Phase 1 build: `set_dir` replaced `sessions`
    // wholesale with the new journal's list, so a pane spawned before the
    // switch (correct kind, in memory) went back to reading whatever the new
    // journal last said about that name. Two panes spawned after the switch
    // were fine, which is what pointed at `set_dir` rather than spawn itself.

    fn agent(name: &str, kind: &str) -> AgentSession {
        AgentSession {
            name: name.to_string(),
            kind: kind.to_string(),
            model: String::new(),
        }
    }

    #[test]
    fn a_live_panes_identity_wins_over_the_new_journal() {
        let old = vec![agent("sess-1", "claude")];
        let new = vec![agent("sess-1", "codex")];
        let live = vec!["sess-1".to_string()];

        let (merged, changed) = merge_live_identity(&old, &new, &live);

        assert_eq!(
            merged[0].kind, "claude",
            "the live pane's real kind was dropped"
        );
        assert_eq!(
            changed.len(),
            1,
            "the correction must be recorded to the new dir"
        );
        assert_eq!(changed[0].kind, "claude");
    }

    #[test]
    fn a_dead_panes_identity_follows_the_journal() {
        let old = vec![agent("sess-1", "claude")];
        let new = vec![agent("sess-1", "codex")];
        let live: Vec<String> = Vec::new();

        let (merged, changed) = merge_live_identity(&old, &new, &live);

        assert_eq!(
            merged[0].kind, "codex",
            "a pane that is not live has nothing in memory to trust over the journal"
        );
        assert!(
            changed.is_empty(),
            "nothing changed, so nothing should be recorded"
        );
    }

    #[test]
    fn an_unchanged_identity_records_nothing() {
        let old = vec![agent("sess-1", "claude")];
        let new = vec![agent("sess-1", "claude")];
        let live = vec!["sess-1".to_string()];

        let (merged, changed) = merge_live_identity(&old, &new, &live);

        assert_eq!(merged[0].kind, "claude");
        assert!(
            changed.is_empty(),
            "old and new already agree; appending a record would be a no-op write"
        );
    }

    #[test]
    fn a_live_pane_missing_from_a_brand_new_journal_is_carried_forward() {
        let old = vec![agent("sess-1", "claude")];
        let new: Vec<AgentSession> = Vec::new();
        let live = vec!["sess-1".to_string()];

        let (merged, changed) = merge_live_identity(&old, &new, &live);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].kind, "claude");
        assert_eq!(changed.len(), 1);
    }

    // ---- Shared::cancel_tasks / Shared::reassign_task ----

    #[test]
    fn shared_cancel_tasks_persists_each_outcome() {
        let (shared, dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", "pending", 0));
        shared.tasks.lock().unwrap().push(task_at("t2", "done", 0));

        let results = shared.cancel_tasks(
            &["t1".to_string(), "t2".to_string(), "nope".to_string()],
            "cleanup",
        );

        assert_eq!(results[0], ("t1".to_string(), CancelOutcome::Cancelled));
        assert_eq!(
            results[1],
            ("t2".to_string(), CancelOutcome::AlreadyTerminal)
        );
        assert_eq!(results[2], ("nope".to_string(), CancelOutcome::NotFound));

        let reloaded = load_brain(dir.path());
        let t1 = reloaded.tasks.iter().find(|t| t.id == "t1").unwrap();
        assert_eq!(t1.status, "cancelled");
    }

    #[test]
    fn shared_reassign_task_refuses_a_reviewer_that_is_not_live() {
        // in_review, not pending: `shared_for_test`'s engine reports nothing
        // live, so a pending task's target would be reconciled to abandoned
        // before reassign_pending ever ran. in_review is exempt from that
        // sweep (see abandon_lost), so this is the status that actually
        // reaches the reviewer-liveness check being tested here.
        let (shared, _dir) = shared_for_test();
        let mut t = task_at("t1", "in_review", 0);
        t.reviewer = "sess-9".into();
        shared.tasks.lock().unwrap().push(t);

        let err = shared
            .reassign_task("sess-1", "t1", None, Some("sess-5"))
            .unwrap_err();

        assert_eq!(err, ReassignError::NotLive("sess-5".to_string()));
    }

    #[test]
    fn shared_reassign_task_refuses_a_retarget_while_halted() {
        // Retargeting redelivers into a terminal, same as dispatch, so Stop
        // must gate it the same way dispatch_precheck gates dispatch.
        let (shared, _dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", "pending", 0));
        shared.set_halted(true);

        let err = shared
            .reassign_task("sess-1", "t1", Some("sess-5"), None)
            .unwrap_err();

        assert_eq!(err, ReassignError::Halted);
    }

    #[test]
    fn shared_reassign_task_allows_a_reviewer_change_while_halted() {
        // Handing a task to a new reviewer types nothing into any terminal,
        // so it is not the "typed brief while halted" hazard Stop guards
        // against.
        let (shared, _dir) = shared_for_test();
        let mut t = task_at("t1", "in_review", 0);
        t.reviewer = "sess-9".into();
        shared.tasks.lock().unwrap().push(t);
        shared.set_halted(true);

        let err = shared
            .reassign_task("sess-1", "t1", None, Some("sess-5"))
            .unwrap_err();

        assert_eq!(
            err,
            ReassignError::NotLive("sess-5".to_string()),
            "halted should not be the reason this is refused"
        );
    }

    // ---- occupying_task / is_occupied ----
    //
    // The rule the whole per-pane queue rests on: what makes a pane unsafe
    // to type into right now.

    #[test]
    fn a_pane_with_its_own_pending_task_is_occupied() {
        let tasks = vec![task_at("t1", "pending", 0)]; // target sess-2
        assert!(is_occupied(&tasks, "sess-2"));
        assert!(!is_occupied(&tasks, "sess-3"));
    }

    #[test]
    fn every_status_that_holds_a_pane_occupies_it() {
        for status in ["pending", "overdue", "rework", STATUS_BLOCKED] {
            let tasks = vec![task_at("t1", status, 0)];
            assert!(
                is_occupied(&tasks, "sess-2"),
                "{status} must occupy its target"
            );
        }
    }

    #[test]
    fn a_reviewer_reviewing_an_in_review_task_is_occupied() {
        let mut t = task_at("t1", "in_review", 0);
        t.reviewer = "sess-4".into();
        let tasks = vec![t];

        assert!(is_occupied(&tasks, "sess-4"), "the reviewer is occupied");
        assert!(
            !is_occupied(&tasks, "sess-2"),
            "the target already submitted and is free"
        );
    }

    #[test]
    fn a_queued_task_does_not_occupy_its_own_target() {
        // The load-bearing property: if a queued task occupied its own
        // target, the queue could never drain.
        let tasks = vec![task_at("t1", STATUS_QUEUED, 0)];
        assert!(!is_occupied(&tasks, "sess-2"));
    }

    #[test]
    fn a_done_task_does_not_occupy_anyone() {
        let tasks = vec![task_at("t1", "done", 0)];
        assert!(!is_occupied(&tasks, "sess-2"));
    }

    #[test]
    fn occupying_task_can_exclude_a_task_from_judging_its_own_pane_occupied() {
        // The case `drain_pane` and `reassign_task` both need: a task whose
        // own status is what would occupy the pane must not count against
        // itself when deciding whether to deliver or move it.
        let tasks = vec![task_at("t1", "rework", 0)]; // target sess-2
        assert!(occupying_task(&tasks, "sess-2", "").is_some());
        assert!(
            occupying_task(&tasks, "sess-2", "t1").is_none(),
            "excluding the task itself must leave the pane looking free"
        );
    }

    // ---- next_delivery_for: what a freed pane receives ----

    #[test]
    fn next_delivery_for_is_none_when_the_pane_is_occupied() {
        let mut occupying = task_at("t1", "pending", 0);
        occupying.target = "sess-2".into();
        let mut queued = task_at("t2", STATUS_QUEUED, 5);
        queued.target = "sess-2".into();
        let tasks = vec![occupying, queued];

        assert!(next_delivery_for(&tasks, "sess-2").is_none());
    }

    #[test]
    fn next_delivery_for_is_none_when_nothing_is_pending() {
        let tasks = vec![task_at("t1", "done", 0)];
        assert!(next_delivery_for(&tasks, "sess-2").is_none());
    }

    #[test]
    fn next_delivery_for_picks_the_oldest_queued_dispatch() {
        let mut q1 = task_at("t1", STATUS_QUEUED, 10);
        q1.target = "sess-2".into();
        let mut q2 = task_at("t2", STATUS_QUEUED, 5);
        q2.target = "sess-2".into();
        let tasks = vec![q1, q2];

        let next = next_delivery_for(&tasks, "sess-2").expect("something is pending");
        assert_eq!(
            next.id, "t2",
            "the older of the two queued tasks goes first"
        );
    }

    #[test]
    fn next_delivery_for_prefers_an_undelivered_notice_over_a_queued_dispatch() {
        // A review request or rework notice is already-done work someone is
        // waiting on; a freshly queued dispatch is new work that can wait
        // one more turn.
        let mut notice = task_at("t1", "rework", 0);
        notice.target = "sess-2".into();
        notice.notice_delivered = false;
        let mut queued = task_at("t2", STATUS_QUEUED, 0);
        queued.target = "sess-2".into();
        let tasks = vec![queued, notice];

        let next = next_delivery_for(&tasks, "sess-2").expect("something is pending");
        assert_eq!(next.id, "t1", "the rework notice must go first");
    }

    #[test]
    fn next_delivery_for_ignores_a_notice_already_delivered() {
        let mut notice = task_at("t1", "rework", 0);
        notice.target = "sess-2".into();
        notice.notice_delivered = true;
        let tasks = vec![notice];

        assert!(next_delivery_for(&tasks, "sess-2").is_none());
    }

    #[test]
    fn next_delivery_for_finds_a_review_request_by_reviewer_not_target() {
        let mut notice = task_at("t1", "in_review", 0);
        notice.target = "sess-3".into();
        notice.reviewer = "sess-2".into();
        notice.notice_delivered = false;
        let tasks = vec![notice];

        let next = next_delivery_for(&tasks, "sess-2").expect("the reviewer's pane is free");
        assert_eq!(next.id, "t1");
    }

    /// Two review requests for one reviewer, neither yet typed in.
    ///
    /// A pane that is disconnected or still booting makes this ordinary:
    /// `drain_pane` returns before attempting delivery, so the notice stays
    /// undelivered, and a second review assigned before the first lands
    /// leaves two. Neither has been seen by the agent, so neither is work the
    /// pane is engaged in, and one of them has to go first. Selecting nothing
    /// is unrecoverable: with nothing delivered, both stay undelivered and
    /// every later drain repeats the same choice.
    #[test]
    fn two_undelivered_review_requests_do_not_block_each_other() {
        let mut first = task_at("t1", "in_review", 0);
        first.target = "sess-3".into();
        first.reviewer = "sess-2".into();
        first.notice_delivered = false;
        let mut second = task_at("t2", "in_review", 5);
        second.target = "sess-4".into();
        second.reviewer = "sess-2".into();
        second.notice_delivered = false;
        let tasks = vec![first, second];

        let next = next_delivery_for(&tasks, "sess-2")
            .expect("neither notice has been seen, so one must be delivered");
        assert_eq!(next.id, "t1", "the first undelivered notice goes first");
    }

    /// The other half: once one review is actually in the agent's hands it
    /// occupies the pane and the rest wait. Reviews stay serialized.
    #[test]
    fn a_delivered_review_still_blocks_the_next_notice() {
        let mut delivered = task_at("t1", "in_review", 0);
        delivered.target = "sess-3".into();
        delivered.reviewer = "sess-2".into();
        delivered.notice_delivered = true;
        let mut waiting = task_at("t2", "in_review", 5);
        waiting.target = "sess-4".into();
        waiting.reviewer = "sess-2".into();
        waiting.notice_delivered = false;
        let tasks = vec![delivered, waiting];

        assert!(
            next_delivery_for(&tasks, "sess-2").is_none(),
            "a review the agent is holding must block the next one"
        );
    }

    /// Finishing the held review releases the one behind it.
    #[test]
    fn closing_a_review_releases_the_notice_behind_it() {
        let mut closed = task_at("t1", "done", 0);
        closed.target = "sess-3".into();
        closed.reviewer = "sess-2".into();
        let mut waiting = task_at("t2", "in_review", 5);
        waiting.target = "sess-4".into();
        waiting.reviewer = "sess-2".into();
        waiting.notice_delivered = false;
        let tasks = vec![closed, waiting];

        let next = next_delivery_for(&tasks, "sess-2").expect("the pane is free again");
        assert_eq!(next.id, "t2");
    }

    /// Work the pane is genuinely running still blocks a notice. Only an
    /// unseen notice is discounted, never a live task.
    #[test]
    fn a_pending_task_still_blocks_an_undelivered_review_request() {
        let mut running = task_at("t1", "pending", 0);
        running.target = "sess-2".into();
        let mut notice = task_at("t2", "in_review", 5);
        notice.target = "sess-3".into();
        notice.reviewer = "sess-2".into();
        notice.notice_delivered = false;
        let tasks = vec![running, notice];

        assert!(
            next_delivery_for(&tasks, "sess-2").is_none(),
            "a pane mid-task must not be interrupted by a review request"
        );
    }

    /// The same deadlock shape on the rework side, where the notices are
    /// keyed to the target rather than the reviewer.
    #[test]
    fn two_undelivered_rework_notices_do_not_block_each_other() {
        let mut first = task_at("t1", "rework", 0);
        first.target = "sess-2".into();
        first.notice_delivered = false;
        let mut second = task_at("t2", "rework", 5);
        second.target = "sess-2".into();
        second.notice_delivered = false;
        let tasks = vec![first, second];

        let next = next_delivery_for(&tasks, "sess-2")
            .expect("neither rework notice has been seen, so one must be delivered");
        assert_eq!(next.id, "t1");
    }

    // ---- queued_ids_for / queue_cap_refusal ----

    #[test]
    fn queued_ids_for_orders_oldest_first_and_ignores_other_panes_and_statuses() {
        let mut q_new = task_at("new", STATUS_QUEUED, 20);
        q_new.target = "sess-2".into();
        let mut q_old = task_at("old", STATUS_QUEUED, 5);
        q_old.target = "sess-2".into();
        let mut elsewhere = task_at("elsewhere", STATUS_QUEUED, 1);
        elsewhere.target = "sess-3".into();
        let mut pending = task_at("pending", "pending", 1);
        pending.target = "sess-2".into();
        let tasks = vec![q_new, q_old, elsewhere, pending];

        assert_eq!(
            queued_ids_for(&tasks, "sess-2"),
            vec!["old".to_string(), "new".to_string()]
        );
    }

    #[test]
    fn queue_cap_refusal_allows_up_to_the_cap_and_refuses_at_it() {
        let below: Vec<String> = (0..QUEUE_CAP - 1).map(|i| i.to_string()).collect();
        assert_eq!(queue_cap_refusal(&below), None);

        let at_cap: Vec<String> = (0..QUEUE_CAP).map(|i| i.to_string()).collect();
        let refusal = queue_cap_refusal(&at_cap).expect("the cap must refuse");
        assert!(refusal.contains("queue is full"), "{refusal}");
        for id in &at_cap {
            assert!(refusal.contains(id), "{refusal}");
        }
    }

    // ---- append_queued: folding a queue-depth note into a roster label ----

    #[test]
    fn append_queued_is_a_no_op_at_zero_depth() {
        assert_eq!(append_queued(" [busy 4m]".to_string(), 0), " [busy 4m]");
        assert_eq!(append_queued(String::new(), 0), "");
    }

    #[test]
    fn append_queued_folds_into_an_existing_bracket() {
        assert_eq!(
            append_queued(" [busy 4m]".to_string(), 2),
            " [busy 4m, 2 queued]"
        );
    }

    #[test]
    fn append_queued_opens_its_own_bracket_when_there_is_no_other_label() {
        assert_eq!(append_queued(String::new(), 2), " [2 queued]");
    }

    #[test]
    fn single_line_folds_every_line_break_to_a_space() {
        assert_eq!(single_line("a\r\nb\nc\rd"), "a b c d");
    }

    #[test]
    fn truncate_chars_marks_a_cut_and_leaves_short_text_alone() {
        assert_eq!(truncate_chars("short", 10), "short");
        assert_eq!(truncate_chars("abcdef", 3), "abc...");
    }

    // ---- fit_injection / truncate_bytes: shrink rather than refuse ----

    #[test]
    fn fit_injection_leaves_a_short_message_untouched() {
        let msg = fit_injection(|v| format!("wrapper: {v}"), "short");
        assert_eq!(msg, "wrapper: short");
    }

    #[test]
    fn fit_injection_shrinks_the_variable_part_to_fit() {
        let long = "x".repeat(2000);
        let msg = fit_injection(|v| format!("[pantheon] fixed wrapper: {v} end"), &long);

        assert!(
            injection_overage(&msg).is_none(),
            "message is still {} bytes, over the limit",
            msg.len()
        );
        assert!(msg.starts_with("[pantheon] fixed wrapper:"));
        assert!(msg.ends_with("end"), "the fixed wrapper must survive whole");
        assert!(msg.contains("..."), "the cut must be marked");
    }

    #[test]
    fn truncate_bytes_cuts_on_a_char_boundary() {
        // Each "é" is 2 bytes; a naive byte-index cut would land inside one
        // and panic on a non-boundary slice.
        let s = "é".repeat(20);
        let truncated = truncate_bytes(&s, 10);
        assert!(truncated.len() <= 10);
        assert!(s.is_char_boundary(truncated.len() - 3) || truncated.len() < 3);
    }

    #[test]
    fn pane_restart_retires_every_unfinished_assignment_without_losing_evidence() {
        for status in ["queued", "pending", "overdue", "blocked", "rework"] {
            let mut t = task_at("old-task", status, 10);
            t.result = "work already on disk".into();
            t.findings = "keep the regression test".into();
            t.notice_delivered = false;
            t.exchanges.push(super::Exchange {
                question: "which branch?".into(),
                answer: "".into(),
                asked_ms: 11,
            });
            let changed = super::recover_pane_tasks_on_load(std::slice::from_mut(&mut t), 99);
            assert_eq!(changed.len(), 1);
            assert_eq!(t.status, "abandoned");
            assert_eq!(t.done_ms, Some(99));
            assert_eq!(t.ts_ms, 10);
            assert_eq!(t.result, "work already on disk");
            assert_eq!(t.findings, "keep the regression test");
            assert_eq!(t.exchanges.len(), 1);
            assert!(t.notice_delivered);
            assert!(!super::is_occupied(std::slice::from_ref(&t), "sess-2"));
            assert!(super::next_delivery_for(std::slice::from_ref(&t), "sess-2").is_none());
            assert!(render_task(&t).contains("App restarted"));
            assert!(
                super::recover_pane_tasks_on_load(std::slice::from_mut(&mut t), 100).is_empty()
            );
        }
        for status in ["done", "error", "cancelled", "abandoned"] {
            let mut t = task_at("history", status, 10);
            let before = t.clone();
            assert!(super::recover_pane_tasks_on_load(std::slice::from_mut(&mut t), 99).is_empty());
            assert_eq!(t, before);
        }
    }

    #[test]
    fn restarted_review_cannot_replay_or_be_signed_off_by_a_reused_pane_id() {
        let mut t = task_at("review", "in_review", 10);
        t.reviewer = "sess-3".into();
        t.result = "submitted result".into();
        t.notice_delivered = false;
        let mut tasks = vec![t];
        super::recover_pane_tasks_on_load(&mut tasks, 99);
        let live = vec!["sess-2".into(), "sess-3".into()];
        abandon_lost(&mut tasks, &live, 100);
        assert_eq!(tasks[0].status, "in_review");
        assert!(tasks[0].reviewer_gone);
        assert_eq!(tasks[0].done_ms, None);
        assert_eq!(tasks[0].result, "submitted result");
        assert!(!super::is_occupied(&tasks, "sess-3"));
        assert!(super::next_delivery_for(&tasks, "sess-3").is_none());
        assert_eq!(
            review_pending(&mut tasks, "sess-3", "review", true, "looks good", 101),
            Err(TaskAccessError::NotPending)
        );
        let updated = reassign_pending(
            &mut tasks,
            "review",
            "sess-1",
            None,
            Some("sess-3"),
            &live,
            102,
        )
        .unwrap();
        assert!(updated.recovery_reason.is_empty());
        assert!(!updated.reviewer_gone);
        review_pending(&mut tasks, "sess-3", "review", true, "verified again", 103).unwrap();
        assert_eq!(tasks[0].status, "done");
    }

    #[test]
    fn restart_reassignment_to_the_same_pane_requires_an_explicit_action() {
        let mut tasks = vec![task_at("old", "pending", 10)];
        super::recover_pane_tasks_on_load(&mut tasks, 99);
        let updated = reassign_pending(
            &mut tasks,
            "old",
            "sess-1",
            Some("sess-2"),
            None,
            &["sess-2".into()],
            102,
        )
        .unwrap();
        assert_eq!(updated.status, "pending");
        assert!(updated.recovery_reason.is_empty());
        assert_eq!(updated.done_ms, None);
    }

    #[test]
    fn first_project_load_recovers_once_before_any_connected_pane_can_drain() {
        let (shared, _) = shared_for_test();
        let project = tempfile::tempdir().unwrap();
        for status in ["queued", "pending", "in_review"] {
            let mut t = task_at(status, status, 10);
            t.reviewer = "sess-3".into();
            t.notice_delivered = false;
            t.result = "retained work".into();
            append_record(project.path(), &StoreRecord::Task(Box::new(t))).unwrap();
        }
        shared
            .connected
            .lock()
            .unwrap()
            .extend(["sess-2".into(), "sess-3".into()]);
        shared.set_dir(project.path().into());
        let tasks = shared.tasks_snapshot();
        assert_eq!(
            tasks.iter().map(|t| t.status.as_str()).collect::<Vec<_>>(),
            ["abandoned", "abandoned", "in_review"]
        );
        assert!(tasks.iter().all(|t| !t.recovery_reason.is_empty()));
        let bytes = std::fs::read(project.path().join(super::STORE_FILE)).unwrap();
        shared.set_dir(project.path().into());
        assert_eq!(
            std::fs::read(project.path().join(super::STORE_FILE)).unwrap(),
            bytes
        );
        assert_eq!(load_brain(project.path()).tasks, tasks);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restored_pane_is_not_reported_busy_with_a_task_from_before_the_restart() {
        use crate::tests::RecordingPane;
        let (shared, _) = shared_for_test();
        let project = tempfile::tempdir().unwrap();
        // Older than the overdue threshold: the label #108 reported.
        let task = task_at("old", "overdue", 10);
        append_record(project.path(), &StoreRecord::Task(Box::new(task))).unwrap();
        let pane = RecordingPane::new(&shared.engine, "sess-2", "codex");
        shared.note_session("sess-2", "codex", "");
        shared.set_dir(project.path().into());

        let roster = shared.roster_lines();
        let line = roster
            .iter()
            .find(|line| line.starts_with("- sess-2 "))
            .unwrap();
        assert!(!line.contains("DEAD"), "{line}");
        assert!(!line.contains("busy"), "{line}");
        assert!(!line.contains("OVERDUE"), "{line}");
        assert_eq!(shared.tasks_snapshot()[0].status, STATUS_ABANDONED);
        assert!(pane.bytes.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reused_pane_id_does_not_inherit_a_review_from_an_earlier_process() {
        use crate::tests::RecordingPane;
        // The record as a September build wrote it: no `recovery_reason`,
        // `reviewer_gone` or `notice_delivered`.
        let record = r#"{"type":"task","value":{"id":"september","from":"sess-1","target":"sess-9","task":"old brief","status":"in_review","result":"submitted","ts_ms":10,"reviewer":"sess-6"}}"#;
        // `true`: loaded at app start, before the pane's id is handed out.
        // `false`: the pane is already running when the journal first loads.
        for journal_first in [true, false] {
            let (shared, _) = shared_for_test();
            let project = tempfile::tempdir().unwrap();
            std::fs::write(
                project.path().join(super::STORE_FILE),
                format!("{record}\n"),
            )
            .unwrap();
            shared.initialize_sessions(&["sess-5".into()]);
            if journal_first {
                shared.set_dir(project.path().into());
            }
            // The allocator an approved `request_session` draws from.
            let id = shared.reserve_session_id().unwrap();
            assert_eq!(id, "sess-6");
            assert_ne!(shared.reserve_session_id().unwrap(), id);
            let pane = RecordingPane::new(&shared.engine, &id, "codex");
            shared.note_session(&id, "codex", "");
            shared.mark_connected(&id);
            if !journal_first {
                shared.set_dir(project.path().into());
            }
            assert_eq!(shared.tasks_snapshot().len(), 1, "journal must have loaded");

            let roster = shared.roster_lines();
            let line = roster
                .iter()
                .find(|line| line.starts_with("- sess-6 "))
                .unwrap();
            assert!(!line.contains("reviewing"), "{journal_first}: {line}");
            let outcome = shared
                .dispatch_task("sess-1", &id, "new brief", "none")
                .unwrap();
            assert!(!outcome.queued && outcome.delivered, "{journal_first}");
            assert!(String::from_utf8_lossy(&pane.bytes.lock().unwrap()).contains("new brief"));
        }
    }

    #[test]
    fn project_round_trip_preserves_work_created_during_this_app_run() {
        let (shared, original) = shared_for_test();
        let other = tempfile::tempdir().unwrap();
        let task = task_at("current", "pending", 10);
        append_record(original.path(), &StoreRecord::Task(Box::new(task.clone()))).unwrap();
        shared.set_dir(other.path().into());
        shared.set_dir(original.path().into());
        assert_eq!(shared.tasks_snapshot(), vec![task]);
    }

    #[test]
    fn rework_notice_delivers_medium_findings_in_full() {
        let findings = "Complete finding. ".repeat(30);
        let notice = rework_notice("abc123", "sess-3", &findings);
        assert!(notice.contains(&findings));
        assert!(!notice.contains("truncated"));
        assert!(injection_overage(&notice).is_none());
    }

    #[test]
    fn long_utf8_rework_notice_requires_fetching_the_complete_stored_findings() {
        let findings = "修正 parser\r\n追加 test\n".repeat(100);
        let mut tasks = vec![task_at("abc123", "in_review", 0)];
        tasks[0].reviewer = "sess-3".into();
        review_pending(&mut tasks, "sess-3", "abc123", false, &findings, 100).unwrap();
        let notice = rework_notice("abc123", "sess-3", &tasks[0].findings);
        assert!(notice.contains("Findings truncated"));
        let preview = notice
            .split("Preview: ")
            .nth(1)
            .unwrap()
            .split(" Then fix")
            .next()
            .unwrap();
        let delivered = preview.strip_suffix("...").unwrap();
        assert!(notice.contains(&format!(
            "{} of {} normalized bytes",
            delivered.len(),
            single_line(&findings).len()
        )));
        assert!(notice.contains(&format!("{} stored bytes", findings.len())));
        assert!(notice.contains("get_task_result with task_id \"abc123\""));
        assert!(!notice.contains(['\r', '\n']));
        assert!(
            injection_overage(&notice).is_none(),
            "{} bytes",
            notice.len()
        );
        assert_eq!(tasks[0].findings, findings);
        assert!(render_task(&tasks[0]).contains(&findings));
    }

    #[test]
    fn agent_activity_is_refreshed_by_a_tool_call_and_reset_at_respawn() {
        let (shared, _) = shared_for_test();
        let handler = BrainHandler::bound_to(shared.clone(), "sess-2".into());
        assert_eq!(handler.author(), "sess-2");
        assert!(shared.pane_contact.lock().unwrap().contains_key("sess-2"));
        shared.note_session("sess-2", "codex", "");
        assert!(!shared.pane_contact.lock().unwrap().contains_key("sess-2"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn explicit_recovered_review_reassignment_delivers_or_waits_for_busy_and_stop() {
        use crate::tests::RecordingPane;
        for condition in ["free", "busy", "stopped"] {
            let (shared, _dir) = shared_for_test();
            let pane = RecordingPane::new(&shared.engine, "sess-3", "codex");
            shared.connected.lock().unwrap().insert("sess-3".into());
            let mut task = task_at("recover-review", "in_review", 10);
            task.reviewer = "sess-3".into();
            task.result = "submitted result".into();
            super::recover_pane_tasks_on_load(std::slice::from_mut(&mut task), 99);
            shared.tasks.lock().unwrap().push(task);
            if condition == "busy" {
                let mut busy = task_at("existing-work", "pending", 100);
                busy.target = "sess-3".into();
                shared.tasks.lock().unwrap().push(busy);
            }
            if condition == "stopped" {
                shared.set_halted(true);
            }
            shared
                .reassign_task("sess-1", "recover-review", None, Some("sess-3"))
                .unwrap();
            let snapshot = shared.tasks_snapshot();
            let review = snapshot.iter().find(|t| t.id == "recover-review").unwrap();
            assert!(review.recovery_reason.is_empty());
            if condition == "free" {
                assert!(review.notice_delivered);
                assert!(String::from_utf8_lossy(&pane.bytes.lock().unwrap())
                    .contains("Review task recover-review"));
            } else {
                assert!(!review.notice_delivered);
                assert!(pane.bytes.lock().unwrap().is_empty());
                if condition == "busy" {
                    shared.cancel_tasks(&["existing-work".into()], "fixture completes");
                } else {
                    shared.set_halted(false);
                }
                shared.drain_pane("sess-3");
                assert!(
                    shared
                        .tasks_snapshot()
                        .iter()
                        .find(|t| t.id == "recover-review")
                        .unwrap()
                        .notice_delivered
                );
            }
        }
    }

    #[tokio::test]
    async fn waiting_on_an_interrupted_review_returns_reassignment_guidance() {
        let (shared, _dir) = shared_for_test();
        let mut task = task_at("review", "in_review", 10);
        task.reviewer = "sess-3".into();
        task.result = "retained submission".into();
        super::recover_pane_tasks_on_load(std::slice::from_mut(&mut task), 99);
        shared.tasks.lock().unwrap().push(task);
        let handler = BrainHandler::bound_to(shared.clone(), "sess-1".into());
        let response = handler
            .wait_for_tasks(Parameters(super::WaitArgs {
                task_ids: "review".into(),
                timeout_seconds: 1,
            }))
            .await;
        assert!(response.contains("assignment interrupted"), "{response}");
        assert!(
            response.contains("explicit reassignment required"),
            "{response}"
        );
        assert!(!response.contains("agents are still working"));
        assert_eq!(shared.tasks_snapshot()[0].result, "retained submission");
    }

    #[tokio::test]
    async fn waiting_on_an_unavailable_reviewer_returns_reassignment_guidance() {
        let (shared, _dir) = shared_for_test();
        let mut task = task_at("review", "in_review", 10);
        task.reviewer = "sess-3".into();
        task.reviewer_gone = true;
        task.result = "submitted work".into();
        assert!(task.recovery_reason.is_empty());
        shared.tasks.lock().unwrap().push(task);
        let handler = BrainHandler::bound_to(shared.clone(), "sess-1".into());
        let response = handler
            .wait_for_tasks(Parameters(super::WaitArgs {
                task_ids: "review".into(),
                timeout_seconds: 1,
            }))
            .await;
        assert!(
            response.contains("reviewer sess-3 unavailable; reassign review"),
            "{response}"
        );
        let snapshot = shared.tasks_snapshot();
        assert_eq!(snapshot[0].status, "in_review");
        assert_eq!(snapshot[0].result, "submitted work");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn observed_snapshot_journals_aging_once_and_observes_only_open_tasks() {
        let (shared, dir) = shared_for_test();
        let _worker = crate::tests::RecordingPane::new(&shared.engine, "sess-2", "codex");
        let old = Shared::now_ms() - TASK_OVERDUE_MS - 1;
        shared.tasks.lock().unwrap().extend([
            task_at("aged", "pending", old),
            task_at("queued", STATUS_QUEUED, old),
            task_at("finished", "done", old),
        ]);
        let snapshot = shared.observed_tasks_snapshot();
        assert_eq!(snapshot[0].status, "overdue");
        let journaled = load_brain(dir.path()).tasks;
        assert_eq!(journaled.len(), 1);
        assert_eq!(journaled[0].id, "aged");
        assert_eq!(journaled[0].status, "overdue");
        let path = dir.path().join("brain.jsonl");
        let before = std::fs::read_to_string(&path).unwrap();
        shared.observed_tasks_snapshot();
        assert_eq!(std::fs::read_to_string(path).unwrap(), before);
        let observations = shared.task_activity_snapshot(&snapshot);
        assert_eq!(observations.len(), 2);
        assert_eq!(observations[0].task_id, "aged");
        assert_eq!(observations[0].state, "overdue");
        assert_eq!(observations[1].task_id, "queued");
        assert_eq!(observations[1].state, "queued");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn roster_attributes_interrupted_review_observations_only_to_the_reviewer() {
        let (shared, _dir) = shared_for_test();
        let _worker = crate::tests::RecordingPane::new(&shared.engine, "sess-2", "codex");
        let _reviewer = crate::tests::RecordingPane::new(&shared.engine, "sess-3", "claude");
        let mut task = task_at("review", "in_review", 10);
        task.reviewer = "sess-3".into();
        task.recovery_reason = "App restarted".into();
        let mut another = task.clone();
        another.id = "another-review".into();
        shared.tasks.lock().unwrap().extend([task, another]);
        let lines = shared.roster_lines();
        assert_eq!(lines.len(), 2);
        let reviewer = lines
            .iter()
            .find(|line| line.starts_with("- sess-3 "))
            .unwrap();
        let worker = lines
            .iter()
            .find(|line| line.starts_with("- sess-2 "))
            .unwrap();
        assert!(
            reviewer
                .contains("task review: assignment interrupted; explicit reassignment required"),
            "{reviewer}"
        );
        assert!(
            reviewer.contains(
                "task another-review: assignment interrupted; explicit reassignment required"
            ),
            "{reviewer}"
        );
        assert!(!worker.contains("task review"), "{worker}");
        assert!(!worker.contains("task another-review"), "{worker}");
        shared.tasks.lock().unwrap().clear();
        assert!(shared
            .roster_lines()
            .iter()
            .all(|line| !line.contains("assignment interrupted")));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn quiet_wait_attention_is_scoped_to_requested_tasks_and_preserves_work() {
        let (shared, _dir) = shared_for_test();
        let _worker = crate::tests::RecordingPane::new(&shared.engine, "sess-2", "codex");
        let quiet_ms = crate::fleet::QUIET_WARNING_MS + 1000;
        shared
            .engine
            .test_output_ages
            .lock()
            .unwrap()
            .insert("sess-2".into(), quiet_ms);
        shared.pane_contact.lock().unwrap().insert(
            "sess-2".into(),
            std::time::Instant::now() - std::time::Duration::from_millis(quiet_ms),
        );
        let old = Shared::now_ms() - quiet_ms;
        shared.tasks.lock().unwrap().extend([
            task_at("quiet", "pending", old),
            task_at("finished", "done", old),
        ]);
        let handler = BrainHandler::bound_to(shared.clone(), "sess-1".into());
        let response = handler
            .wait_for_tasks(Parameters(super::WaitArgs {
                task_ids: "quiet".into(),
                timeout_seconds: 1,
            }))
            .await;
        assert!(response.starts_with("Attention:"), "{response}");
        assert!(
            response.contains("task quiet on sess-2: no observed activity"),
            "{response}"
        );
        assert_eq!(shared.tasks_snapshot()[0].status, "pending");
        let unrelated = handler
            .wait_for_tasks(Parameters(super::WaitArgs {
                task_ids: "finished".into(),
                timeout_seconds: 1,
            }))
            .await;
        assert!(unrelated.contains("1 task(s) finished"), "{unrelated}");
        assert!(!unrelated.contains("Attention:"), "{unrelated}");
        shared.note_pane_contact("sess-2");
        assert_eq!(
            shared.task_activity_snapshot(&shared.tasks_snapshot())[0].state,
            "pending"
        );
    }

    // ---- review_request_notice / rework_notice: delivered message shape ----

    #[test]
    fn review_request_notice_names_the_task_target_and_next_step() {
        let msg = review_request_notice("abc123", "sess-2", "audit the parser");
        assert!(!msg.contains(['\r', '\n']));
        assert!(msg.contains("abc123"));
        assert!(msg.contains("sess-2"));
        assert!(msg.contains("audit the parser"));
        assert!(msg.contains("get_task_result"));
        assert!(msg.contains("review_task"));
    }

    #[test]
    fn rework_notice_names_the_task_reviewer_and_next_step() {
        let msg = rework_notice("abc123", "sess-4", "missing a test");
        assert!(!msg.contains(['\r', '\n']));
        assert!(msg.contains("abc123"));
        assert!(msg.contains("sess-4"));
        assert!(msg.contains("missing a test"));
        assert!(msg.contains("complete_task"));
    }

    // ---- STATUS_QUEUED: a queued task is open but never counted as busy ----

    #[test]
    fn a_queued_task_is_open() {
        assert!(is_open(STATUS_QUEUED));
    }

    #[test]
    fn a_queued_task_stays_in_a_wait_and_renders_with_a_plain_status_tag() {
        let t = task_at("t1", STATUS_QUEUED, 0);
        assert_eq!(
            still_open(std::slice::from_ref(&t), &["t1".to_string()]),
            vec!["t1".to_string()],
            "wait_for_tasks must keep treating a queued task as still running"
        );
        assert!(render_task(&t).starts_with("[queued]"));
    }

    #[test]
    fn attribute_open_tasks_excludes_queued_from_the_busy_bucket() {
        let tasks = vec![task_at("t1", STATUS_QUEUED, 0)];
        let (busy, reviewing) = attribute_open_tasks(&tasks, 1000);
        assert!(busy.is_empty(), "a queued task has not started running");
        assert!(reviewing.is_empty());
    }

    #[test]
    fn cancel_pending_closes_a_queued_task() {
        let mut tasks = vec![task_at("t1", STATUS_QUEUED, 0)];
        assert_eq!(
            cancel_pending(&mut tasks, "t1", "no longer needed", 500),
            CancelOutcome::Cancelled
        );
        assert_eq!(tasks[0].status, "cancelled");
    }

    #[test]
    fn reassign_pending_accepts_a_queued_task_for_retarget() {
        let mut tasks = vec![task_at("t1", STATUS_QUEUED, 0)];
        let live = vec!["sess-5".to_string()];

        let t = reassign_pending(&mut tasks, "t1", "sess-1", Some("sess-5"), None, &live, 100)
            .expect("a queued task may be retargeted");

        assert_eq!(t.status, "pending", "fresh delivery, fresh status");
        assert_eq!(t.target, "sess-5");
        assert_eq!(t.ts_ms, 100, "fresh delivery, fresh clock");
    }

    // ---- finish_pending / review_pending: notice_delivered on transition ----

    #[test]
    fn finishing_reviewed_work_marks_its_review_request_undelivered() {
        let mut tasks = dispatched_task("sess-3");
        tasks[0].notice_delivered = true; // nothing pending before this call
        finish_pending(&mut tasks, "sess-2", "abc123", "done", 0).unwrap();

        assert_eq!(tasks[0].status, "in_review");
        assert!(
            !tasks[0].notice_delivered,
            "the reviewer now owes a review request"
        );
    }

    #[test]
    fn finishing_unreviewed_work_leaves_notice_delivered_alone() {
        let mut tasks = dispatched_task("");
        finish_pending(&mut tasks, "sess-2", "abc123", "done", 0).unwrap();

        assert_eq!(tasks[0].status, "done");
        assert!(tasks[0].notice_delivered, "nobody is owed a notice");
    }

    #[test]
    fn rejecting_a_review_marks_its_rework_notice_undelivered() {
        let mut tasks = dispatched_task("sess-3");
        finish_pending(&mut tasks, "sess-2", "abc123", "attempt", 0).unwrap();
        tasks[0].notice_delivered = true; // the review request was delivered
        review_pending(&mut tasks, "sess-3", "abc123", false, "missing a test", 0).unwrap();

        assert_eq!(tasks[0].status, "rework");
        assert!(
            !tasks[0].notice_delivered,
            "the target now owes a rework notice"
        );
    }

    #[test]
    fn approving_a_review_leaves_notice_delivered_alone() {
        let mut tasks = dispatched_task("sess-3");
        finish_pending(&mut tasks, "sess-2", "abc123", "attempt", 0).unwrap();
        tasks[0].notice_delivered = true;
        review_pending(&mut tasks, "sess-3", "abc123", true, "looks right", 0).unwrap();

        assert_eq!(tasks[0].status, "done");
        assert!(tasks[0].notice_delivered, "nobody is owed a notice");
    }

    // ---- notice_delivered persistence ----

    #[test]
    fn a_task_from_before_this_field_loads_as_notice_undelivered() {
        // The useful reading of `serde(default)` here: an in_review or
        // rework task written before Pantheon had any delivery mechanism at
        // all gets retried once, rather than silently staying undelivered
        // forever across the upgrade.
        let stored = r#"{"id":"old1","from":"sess-1","target":"sess-2","task":"t","status":"in_review","result":"r","ts_ms":5,"reviewer":"sess-3"}"#;
        let task: Task = serde_json::from_str(stored).expect("an older task must still load");

        assert!(!task.notice_delivered);
    }

    #[test]
    fn notice_delivered_round_trips_through_the_store() {
        let (shared, dir) = shared_for_test();
        let mut t = task_at("t1", "rework", 0);
        t.notice_delivered = false;
        shared.mutate_and_journal(|tasks| {
            tasks.push(t.clone());
            ((), vec![t])
        });

        let reloaded = load_brain(dir.path());
        assert!(!reloaded.tasks[0].notice_delivered);
    }

    // ---- set_halted: queued tasks are cancelled and drained on resume ----

    #[test]
    fn set_halted_cancels_a_queued_task_the_same_as_a_pending_one() {
        let (shared, _dir) = shared_for_test();
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", STATUS_QUEUED, 0));

        shared.set_halted(true);

        assert_eq!(shared.tasks_snapshot()[0].status, "cancelled");
    }

    // ---- drain_pane is called from every place that can free a pane ----
    //
    // `shared_for_test`'s engine reports nothing live, so `submit_to` always
    // fails inside these tests (see the module-level `shared_for_test` doc
    // comment). That is used here as the signal, not worked around: a
    // queued task left touching this failure path is proof `drain_pane` ran
    // and attempted delivery, where a queued task still sitting untouched
    // would mean the trigger never fired at all. Confirming a *successful*
    // delivery end-to-end needs a live pane, which this fixture cannot
    // provide; `next_delivery_for`'s tests above cover the selection logic
    // that a real delivery would act on.

    #[test]
    fn cancelling_a_task_drains_its_targets_queue() {
        let (shared, _dir) = shared_for_test();
        shared
            .connected
            .lock()
            .unwrap()
            .insert("sess-2".to_string());
        let mut occupying = task_at("t1", "pending", 0);
        occupying.target = "sess-2".into();
        let mut queued = task_at("t2", STATUS_QUEUED, 1);
        queued.target = "sess-2".into();
        shared.tasks.lock().unwrap().push(occupying);
        shared.tasks.lock().unwrap().push(queued);

        shared.cancel_tasks(&["t1".to_string()], "no longer needed");

        let after = shared.tasks_snapshot();
        let t2 = after.iter().find(|t| t.id == "t2").unwrap();
        assert_eq!(
            t2.status, "error",
            "drain_pane must have attempted delivery and failed in this fixture"
        );
    }

    #[test]
    fn finishing_reviewed_work_gives_the_review_request_priority_over_the_reviewers_own_queue() {
        // finish_task hands sess-3 a fresh, undelivered review request for
        // t1, which is exactly the case next_delivery_for's own priority
        // test covers: a notice goes out before anything already queued
        // behind it. t2 must stay put rather than jump the notice.
        let (shared, _dir) = shared_for_test();
        shared
            .connected
            .lock()
            .unwrap()
            .insert("sess-3".to_string());
        let mut work = task_at("t1", "pending", 0);
        work.target = "sess-2".into();
        work.reviewer = "sess-3".into();
        let mut queued_for_reviewer = task_at("t2", STATUS_QUEUED, 1);
        queued_for_reviewer.target = "sess-3".into();
        shared.tasks.lock().unwrap().push(work);
        shared.tasks.lock().unwrap().push(queued_for_reviewer);

        shared.finish_task("sess-2", "t1", "done").unwrap();

        let after = shared.tasks_snapshot();
        assert_eq!(
            after.iter().find(|t| t.id == "t1").unwrap().status,
            "in_review",
            "the review request is what drain_pane attempted"
        );
        assert_eq!(
            after.iter().find(|t| t.id == "t2").unwrap().status,
            STATUS_QUEUED,
            "the queued task must not have been delivered ahead of the notice"
        );
    }

    #[test]
    fn approving_a_review_drains_the_reviewers_own_queue() {
        let (shared, _dir) = shared_for_test();
        shared
            .connected
            .lock()
            .unwrap()
            .insert("sess-3".to_string());
        let mut in_review = task_at("t1", "in_review", 0);
        in_review.reviewer = "sess-3".into();
        let mut queued_for_reviewer = task_at("t2", STATUS_QUEUED, 1);
        queued_for_reviewer.target = "sess-3".into();
        shared.tasks.lock().unwrap().push(in_review);
        shared.tasks.lock().unwrap().push(queued_for_reviewer);

        shared
            .review_task("sess-3", "t1", true, "looks right")
            .unwrap();

        let after = shared.tasks_snapshot();
        let t2 = after.iter().find(|t| t.id == "t2").unwrap();
        assert_eq!(
            t2.status, "error",
            "the reviewer's own queue must have been drained"
        );
    }

    #[test]
    fn rejecting_a_review_drains_the_reviewers_queue_while_the_targets_notice_takes_priority() {
        // review_task(reject) touches two panes: the reviewer's, which is
        // now free and has nothing of its own pending, so its queue (t3)
        // drains; and the target's, which review_task just handed a fresh
        // undelivered rework notice, so its queue (t2) must wait behind it,
        // the same priority next_delivery_for enforces on its own.
        let (shared, _dir) = shared_for_test();
        shared
            .connected
            .lock()
            .unwrap()
            .insert("sess-2".to_string());
        shared
            .connected
            .lock()
            .unwrap()
            .insert("sess-3".to_string());
        let mut in_review = task_at("t1", "in_review", 0);
        in_review.target = "sess-2".into();
        in_review.reviewer = "sess-3".into();
        let mut queued_for_target = task_at("t2", STATUS_QUEUED, 1);
        queued_for_target.target = "sess-2".into();
        let mut queued_for_reviewer = task_at("t3", STATUS_QUEUED, 1);
        queued_for_reviewer.target = "sess-3".into();
        shared.tasks.lock().unwrap().push(in_review);
        shared.tasks.lock().unwrap().push(queued_for_target);
        shared.tasks.lock().unwrap().push(queued_for_reviewer);

        shared
            .review_task("sess-3", "t1", false, "missing a test")
            .unwrap();

        let after = shared.tasks_snapshot();
        assert_eq!(
            after.iter().find(|t| t.id == "t1").unwrap().status,
            "rework",
            "the rework notice is what drain_pane attempted on the target's pane"
        );
        assert_eq!(
            after.iter().find(|t| t.id == "t2").unwrap().status,
            STATUS_QUEUED,
            "the target's queue must not have been delivered ahead of its own rework notice"
        );
        assert_eq!(
            after.iter().find(|t| t.id == "t3").unwrap().status,
            "error",
            "the reviewer's own queue, with no notice of its own, must have been drained"
        );
    }

    #[test]
    fn drain_pane_types_nothing_while_halted() {
        // Set halted straight on the flag rather than through set_halted,
        // which would cancel this very queued task before drain_pane ever
        // saw it (see set_halted_cancels_a_queued_task_the_same_as_a_pending_one).
        // What this test isolates is drain_pane's own halted check.
        let (shared, _dir) = shared_for_test();
        shared
            .connected
            .lock()
            .unwrap()
            .insert("sess-2".to_string());
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", STATUS_QUEUED, 0));
        *shared.halted.lock().unwrap() = true;

        shared.drain_pane("sess-2");

        assert_eq!(
            shared.tasks_snapshot()[0].status,
            STATUS_QUEUED,
            "nothing is delivered while halted"
        );
    }

    #[test]
    fn drain_pane_resumes_delivery_once_unhalted() {
        // `set_halted`'s resume sweep is keyed off `live_ids()`, which
        // `shared_for_test`'s engine always reports empty, so the sweep
        // itself has nothing to iterate in this fixture and cannot be
        // exercised end to end here. What is exercisable, and is the actual
        // guard drain_pane relies on, is that halted alone is what blocks
        // it: once cleared, the same call that was a no-op above attempts
        // delivery again.
        let (shared, _dir) = shared_for_test();
        shared
            .connected
            .lock()
            .unwrap()
            .insert("sess-2".to_string());
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", STATUS_QUEUED, 0));
        *shared.halted.lock().unwrap() = true;

        shared.drain_pane("sess-2");
        assert_eq!(shared.tasks_snapshot()[0].status, STATUS_QUEUED);

        *shared.halted.lock().unwrap() = false;
        shared.drain_pane("sess-2");
        assert_eq!(
            shared.tasks_snapshot()[0].status,
            "error",
            "delivery is attempted once unhalted, even though this fixture's engine cannot succeed at it"
        );
    }

    // ---- sixth round: `delivery` excludes Stop and cancel, not delivery paths from each other ----
    //
    // Three findings from the same review. `drain_pane` (and `dispatch_task`
    // and `reassign_task`'s own delivery) only ever took `delivery.read()`,
    // and any number of readers can hold a `RwLock` at once by design, so
    // that gate never stopped two of those from running concurrently on the
    // same pane: two drains could both select the same candidate before
    // either promoted it, and a dispatch could see a pane as free in the
    // instant a drain had picked its queue head but not yet delivered it.
    // Fixed with `pane_delivery`, a mutex per pane held across the whole
    // "decide what this pane gets next, then send it" section by every
    // delivery path. `reassign_task`'s occupied branch separately dropped
    // `delivery_gate` before its own second mutation (pending to queued),
    // reopening the exact window the fourth round closed for its first one;
    // fixed by holding the gate through both, and by `requeue_if_still_pending`
    // refusing to flip a task that is no longer exactly what it was left as.
    // And the queue cap was read in one `tasks` lock acquisition, well before
    // the task's creation in another; fixed by `enqueue_within_cap`, folding
    // the check into the same lock hold as the push.
    //
    // ---- seventh round: the three tests above didn't force the race either ----
    //
    // A second review of the sixth round's own tests: a `Barrier` at
    // `drain_pane`'s or `enqueue_within_cap`'s *entrance* only guarantees
    // both threads start together, not that they reach the contested
    // internal boundary together, so the scheduler could still run one
    // thread all the way to completion before the other is even scheduled
    // -- the fixture's `submit_to` fails instantly, so that window is tiny
    // but real. And the lock-blocking test assumed a thread had reached a
    // lock after a 50ms sleep, which a merely descheduled thread would also
    // pass without ever attempting the lock at all. All three would pass on
    // the unfixed code often enough to look green.
    //
    // Fixed with `test_seam` (see its doc comment on `Shared`): production
    // code calls a test-installed hook at the exact internal boundary a
    // real race would need to land on, and the hook blocks the calling
    // thread on a channel receive instead of returning immediately. That
    // gives each test explicit control over when a thread is allowed past
    // the boundary, so the interleaving the finding describes is forced
    // every run, not hoped for. A hook that pauses one thread (test 1) or
    // simply signals it was reached (test 2), plus a bounded
    // `recv_timeout` for a *second* signal that must never arrive while
    // the first thread is still paused there, is what proves exclusion:
    // under the fix, a second arrival is architecturally impossible until
    // the first is released, so a timeout finding nothing is a guarantee,
    // not a guess; under the bug, the second thread has nothing to block
    // it and reaches the hook almost immediately, comfortably inside the
    // bound. All three tests below were run against the sixth round's own
    // fix with the relevant lock or fold-into-one-hold removed (by hand,
    // then reverted) to confirm they fail without it; see each test's own
    // comment for exactly what was reverted and how it failed.

    #[test]
    fn two_concurrent_drains_on_one_pane_deliver_the_queued_task_exactly_once() {
        // Confirmed this fails without the fix: with `pane_gate` removed
        // from `drain_pane`, `mine` reaches the seam (and sends `arrived`)
        // within microseconds of being spawned, since nothing blocks it --
        // the `recv_timeout` assertion below gets that second signal
        // instead of timing out, and fails immediately. With `pane_gate`
        // restored, `mine` blocks acquiring the pane lock `other` holds
        // and cannot reach the seam until `other` is released and has
        // fully returned, so the timeout always elapses.
        let (shared, dir) = shared_for_test();
        shared
            .connected
            .lock()
            .unwrap()
            .insert("sess-2".to_string());
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", STATUS_QUEUED, 0));

        // The hook reports reaching the seam, then pauses there (still
        // holding `pane_gate`, past selection, before the post-submit
        // journal) until this test explicitly releases it.
        let (arrived_tx, arrived_rx) = mpsc::channel::<()>();
        let (proceed_tx, proceed_rx) = mpsc::channel::<()>();
        let proceed_rx = Mutex::new(proceed_rx);
        shared.set_test_seam(move |_label| {
            let _ = arrived_tx.send(());
            let _ = proceed_rx.lock().unwrap().recv();
        });

        let other = thread::spawn({
            let shared = shared.clone();
            move || shared.drain_pane("sess-2")
        });
        arrived_rx
            .recv()
            .expect("other must reach the seam to select the only queued task");

        // `other` is now proven paused at the seam, holding `pane_gate`
        // under the fix. Spawn the second drain now, while it is still
        // paused -- this is the exact window the finding describes.
        let mine = thread::spawn({
            let shared = shared.clone();
            move || shared.drain_pane("sess-2")
        });

        // Sound, not a timing guess: while `other` still holds `pane_gate`,
        // `mine` cannot possibly reach the seam, so a second `arrived`
        // never arriving within any bound is a guarantee under the fix,
        // not luck. A bug that let both proceed would deliver it well
        // inside this bound.
        assert!(
            arrived_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "a second drain reached the seam while the first still held the pane lock; \
             both would have selected the same queued task"
        );

        // Release both: `other` (proven waiting) and `mine` (only if it
        // also reached the seam, which the assertion above says it should
        // not have under the fix; sent regardless so neither thread can
        // hang waiting on a message this test never sends).
        let _ = proceed_tx.send(());
        let _ = proceed_tx.send(());
        other.join().unwrap();
        mine.join().unwrap();

        assert_eq!(shared.tasks_snapshot()[0].status, "error");
        let journal = std::fs::read_to_string(dir.path().join("brain.jsonl")).unwrap();
        assert_eq!(
            journal.lines().count(),
            1,
            "only one of the two drains should have found anything to deliver; \
             a second journal line means both attempted the same candidate"
        );
    }

    #[test]
    fn drain_pane_queues_behind_another_delivery_path_already_holding_the_panes_lock() {
        // `dispatch_task` cannot be driven far enough in this fixture to
        // reach `pane_delivery_lock` at all: `dispatch_precheck` refuses
        // for want of a live target before either gate is ever taken (see
        // `a_refused_dispatch_charges_nothing_and_records_nothing`), and
        // `reassign_task`'s retarget path is refused the same way (see
        // `reassign_pending_refuses_a_target_that_is_not_live`). So this
        // holds the same lock those two would hold across their own
        // decide-then-send section, directly, standing in for "a dispatch
        // arrives while a drain holds a candidate": drain_pane must queue
        // behind whichever delivery path already has the pane reserved,
        // exactly as it would behind another drain.
        //
        // Confirmed this fails without the fix: with `pane_gate` removed
        // from `drain_pane`, the seam call is reached (and `arrived_tx`
        // sent) immediately, regardless of this test's own `holding` lock,
        // since drain_pane never asks for it; the first `recv_timeout`
        // assertion below fails immediately instead of timing out. With
        // `pane_gate` restored, `draining`'s thread blocks on the same
        // `pane_lock` this test holds and cannot reach the seam at all
        // until `holding` is dropped, so the timeout always elapses.
        let (shared, dir) = shared_for_test();
        shared
            .connected
            .lock()
            .unwrap()
            .insert("sess-2".to_string());
        shared
            .tasks
            .lock()
            .unwrap()
            .push(task_at("t1", STATUS_QUEUED, 0));

        let (arrived_tx, arrived_rx) = mpsc::channel::<()>();
        shared.set_test_seam(move |_label| {
            let _ = arrived_tx.send(());
        });

        let pane_lock = shared.pane_delivery_lock("sess-2");
        let holding = pane_lock.lock().unwrap();

        let draining = thread::spawn({
            let shared = shared.clone();
            move || shared.drain_pane("sess-2")
        });

        // Not a sleep-then-peek: `drain_pane`'s seam call is placed after
        // it acquires `pane_gate`, so while this test holds the same lock
        // via `holding`, that call is architecturally unreachable -- any
        // wait here finding nothing is a guarantee, not a guess about how
        // long "long enough" is. A bug that skipped the lock entirely
        // would reach the seam within microseconds, well inside this
        // bound.
        assert!(
            arrived_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "drain_pane reached the seam while this test still held its pane lock"
        );
        assert_eq!(
            shared.tasks_snapshot()[0].status,
            STATUS_QUEUED,
            "drain_pane must not act on this pane while another delivery path holds its lock"
        );

        drop(holding);
        // Now unblocked, drain_pane proceeds to (and past) the seam; this
        // blocks until it does, no timeout needed since it is now expected.
        arrived_rx
            .recv()
            .expect("drain_pane must reach the seam once the lock is free");
        draining.join().unwrap();

        assert_eq!(
            shared.tasks_snapshot()[0].status,
            "error",
            "released once the lock is free, same as any other drain"
        );
        let journal = std::fs::read_to_string(dir.path().join("brain.jsonl")).unwrap();
        assert_eq!(journal.lines().count(), 1);
    }

    #[test]
    fn requeue_if_still_pending_flips_a_matching_pending_task_to_queued() {
        let mut tasks = vec![task_at("t1", "pending", 0)];

        let flipped = requeue_if_still_pending(&mut tasks, "t1", "sess-2");

        assert_eq!(flipped.unwrap().status, STATUS_QUEUED);
        assert_eq!(tasks[0].status, STATUS_QUEUED);
    }

    #[test]
    fn requeue_if_still_pending_leaves_a_task_alone_once_something_else_already_decided_its_fate() {
        // The bug this guards against: reassign_task's occupied branch used
        // to flip a task to queued unconditionally, so a cancel or a Stop
        // that got there first, while the old code had briefly dropped its
        // gate, was silently overwritten, resurrecting cancelled work.
        let mut tasks = vec![task_at("t1", "cancelled", 0)];

        let flipped = requeue_if_still_pending(&mut tasks, "t1", "sess-2");

        assert!(flipped.is_none());
        assert_eq!(tasks[0].status, "cancelled");
    }

    #[test]
    fn requeue_if_still_pending_leaves_a_task_alone_when_the_target_no_longer_matches() {
        let mut tasks = vec![task_at("t1", "pending", 0)];
        tasks[0].target = "sess-9".to_string();

        let flipped = requeue_if_still_pending(&mut tasks, "t1", "sess-2");

        assert!(flipped.is_none());
        assert_eq!(tasks[0].status, "pending");
    }

    #[test]
    fn requeue_if_still_pending_reports_nothing_for_an_unknown_id() {
        let mut tasks = vec![task_at("t1", "pending", 0)];

        assert!(requeue_if_still_pending(&mut tasks, "missing", "sess-2").is_none());
    }

    #[test]
    fn enqueue_within_cap_lets_two_concurrent_callers_race_the_last_free_slot_without_overflowing()
    {
        // Confirmed this fails without the fix: with the cap check split
        // from the push into two separate `self.tasks` lock acquisitions
        // (this function's previous shape), `mine` reaches the seam within
        // microseconds of being spawned, since `other`'s check has already
        // released the lock by the time it pauses -- the `recv_timeout`
        // assertion below gets a second `arrived` instead of timing out,
        // and fails immediately. With the check and the push folded into
        // one `mutate_and_journal` hold, `mine` blocks acquiring
        // `self.tasks` until `other`'s entire closure, seam included, has
        // returned, so the timeout always elapses.
        let (shared, _dir) = shared_for_test();
        {
            // An occupying task, so `is_occupied` is true and each racer's
            // new task lands as `queued` (counted by `queued_ids_for`)
            // rather than `pending` (which would not be): the cap only
            // bites a target that is already busy, exactly like a real
            // dispatch queue.
            let mut tasks = shared.tasks.lock().unwrap();
            let mut occupying = task_at("occupant", "pending", 0);
            occupying.target = "sess-2".to_string();
            tasks.push(occupying);
            for i in 0..QUEUE_CAP - 1 {
                let mut t = task_at(&format!("q{i}"), STATUS_QUEUED, (i + 1) as u64);
                t.target = "sess-2".to_string();
                tasks.push(t);
            }
        }

        // The hook reports reaching the seam, then pauses there -- still
        // inside `enqueue_within_cap`'s `mutate_and_journal` closure, so
        // still holding `self.tasks` -- until this test releases it.
        let (arrived_tx, arrived_rx) = mpsc::channel::<()>();
        let (proceed_tx, proceed_rx) = mpsc::channel::<()>();
        let proceed_rx = Mutex::new(proceed_rx);
        shared.set_test_seam(move |_label| {
            let _ = arrived_tx.send(());
            let _ = proceed_rx.lock().unwrap().recv();
        });

        let other = thread::spawn({
            let shared = shared.clone();
            move || {
                shared.enqueue_within_cap("sess-2", |occupied| {
                    let mut t = task_at(
                        "racer-b",
                        if occupied { STATUS_QUEUED } else { "pending" },
                        100,
                    );
                    t.target = "sess-2".to_string();
                    t
                })
            }
        });
        arrived_rx
            .recv()
            .expect("other must reach the seam past its own cap check");

        // `other` is now proven paused at the seam, holding `self.tasks`
        // under the fix. Spawn the second racer now, while it is still
        // paused -- this is the exact window the finding describes.
        let mine = thread::spawn({
            let shared = shared.clone();
            move || {
                shared.enqueue_within_cap("sess-2", |occupied| {
                    let mut t = task_at(
                        "racer-a",
                        if occupied { STATUS_QUEUED } else { "pending" },
                        101,
                    );
                    t.target = "sess-2".to_string();
                    t
                })
            }
        });

        // Sound, not a timing guess: while `other` still holds
        // `self.tasks`, `mine` cannot possibly reach the seam (it cannot
        // even start its own closure), so a second `arrived` never
        // arriving within any bound is a guarantee under the fix. A split
        // check-then-push would deliver it well inside this bound.
        assert!(
            arrived_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "a second caller reached the seam while the first still held the tasks lock \
             mid check-then-push; the cap and the push are no longer atomic"
        );

        // Release both: `other` (proven waiting) and `mine` (only if it
        // also reached the seam, which the assertion above says it should
        // not have under the fix).
        let _ = proceed_tx.send(());
        let _ = proceed_tx.send(());
        let theirs = other.join().unwrap();
        let mine = mine.join().unwrap();

        let outcomes = [mine, theirs];
        let refused = outcomes.iter().filter(|r| r.is_err()).count();
        let created = outcomes.iter().filter(|r| r.is_ok()).count();
        assert_eq!(refused, 1, "exactly one of the two must lose to the cap");
        assert_eq!(created, 1, "exactly one of the two must be created");

        let final_queued = queued_ids_for(&shared.tasks_snapshot(), "sess-2").len();
        assert_eq!(
            final_queued, QUEUE_CAP,
            "the cap must hold even when two callers raced its last free slot"
        );
    }

    #[test]
    fn enqueue_within_cap_refuses_and_creates_nothing_once_the_target_is_already_at_cap() {
        let (shared, dir) = shared_for_test();
        {
            let mut tasks = shared.tasks.lock().unwrap();
            for i in 0..QUEUE_CAP {
                let mut t = task_at(&format!("q{i}"), STATUS_QUEUED, i as u64);
                t.target = "sess-2".to_string();
                tasks.push(t);
            }
        }

        let refusal = shared
            .enqueue_within_cap("sess-2", |occupied| {
                let mut t = task_at("over", if occupied { STATUS_QUEUED } else { "pending" }, 99);
                t.target = "sess-2".to_string();
                t
            })
            .expect_err("the target is already at QUEUE_CAP");

        assert!(refusal.contains("queue is full"), "{refusal}");
        assert_eq!(
            shared.dispatch_capacity().in_flight,
            QUEUE_CAP,
            "a queue refusal added a task"
        );
        assert_eq!(
            shared.tasks_snapshot().len(),
            QUEUE_CAP,
            "nothing was created"
        );
        assert!(
            std::fs::read_to_string(dir.path().join("brain.jsonl")).is_err(),
            "nothing was journaled either: refusal wrote no file at all"
        );
    }

    // --- conductor-requested sessions (jz8nsh) --------------------------------
    //
    // The whole point of the pure helpers above is that these conditions are
    // reachable from a test. A stale approval, an exhausted id space and a
    // pane that never connects are all things a human would have to stage by
    // hand in a running app, one at a time, and could easily believe they had
    // staged when they had not.

    /// A request in whatever state the test needs, without going through
    /// admission. Only for the pure eviction and staleness checks, which are
    /// about the record and not about how it was made.
    fn fake_request(id: &str, state: RequestState) -> SessionRequest {
        SessionRequest {
            request_id: id.to_string(),
            kind: "claude".to_string(),
            model: "opus".to_string(),
            model_verified: false,
            reason: "because".to_string(),
            isolate: false,
            project: Some("/p".to_string()),
            brain: "main".to_string(),
            requester: "sess-1".to_string(),
            state,
            session_id: None,
            detail: None,
            created_ms: 0,
            updated_ms: 0,
            project_epoch: 0,
            conductor_epoch: 0,
            requester_generation: 0,
            requester_room_generation: 0,
        }
    }

    /// An initialized fixture with a live requester, which is what almost every
    /// request test needs before it can get to the thing it is checking.
    fn shared_with_requester() -> (Arc<Shared>, tempfile::TempDir) {
        let (shared, dir) = shared_for_test();
        shared.initialize_sessions(&[]);
        shared.mark_request_pane_live("sess-1");
        (shared, dir)
    }

    fn admit(shared: &Shared) -> SessionRequest {
        shared
            .admit_session_request("sess-1", "claude", "opus", "need a hand", false, false)
            .expect("admitted")
    }

    #[test]
    fn nothing_can_be_launched_until_restore_finishes() {
        // The restore barrier. Without it the first request of a run could be
        // handed an id the frontend is about to restore onto an existing pane.
        let mut allocator = super::Allocator::default();
        let err = allocator.reserve().unwrap_err();
        assert!(err.contains("still being restored"), "{err}");

        allocator.initialize(&[]);
        assert_eq!(allocator.reserve().unwrap(), "sess-1");
    }

    #[test]
    fn restoring_raises_the_floor_past_every_pane_already_on_screen() {
        let mut allocator = super::Allocator::default();
        allocator.initialize(&["sess-1".to_string(), "sess-2".to_string()]);

        // sess-3, not sess-4. An off-by-one here is invisible in normal use
        // (nothing collides, a number is just skipped) and immediately
        // confusing to a user who is told sess-4 started when sess-3 never
        // existed.
        assert_eq!(allocator.reserve().unwrap(), "sess-3");
        assert_eq!(allocator.reserve().unwrap(), "sess-4");
    }

    #[test]
    fn a_second_restore_with_a_shorter_list_cannot_walk_the_floor_back_down() {
        let mut allocator = super::Allocator::default();
        allocator.initialize(&["sess-1".to_string(), "sess-9".to_string()]);
        assert_eq!(allocator.reserve().unwrap(), "sess-10");

        // A later restore reporting fewer panes must not reopen sess-2. The
        // pane holding sess-10 is already on screen.
        allocator.initialize(&["sess-1".to_string()]);
        assert_eq!(allocator.reserve().unwrap(), "sess-11");
    }

    #[test]
    fn a_restored_id_that_is_not_a_session_number_is_ignored_not_fatal() {
        let mut allocator = super::Allocator::default();
        // A failed restore can leave the frontend reporting names that are not
        // `sess-N` at all. Those tell us nothing about the floor; they must not
        // lower it and must not stop the gate opening.
        allocator.initialize(&[
            "conductor".to_string(),
            "sess-".to_string(),
            "sess-two".to_string(),
            "sess-4".to_string(),
        ]);
        assert_eq!(allocator.reserve().unwrap(), "sess-5");
    }

    #[test]
    fn a_failed_launch_never_returns_its_id_to_the_pool() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let claimed = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request;
        assert_eq!(claimed.state, RequestState::Launching);
        let burned = claimed.session_id.clone().expect("reserved an id");

        shared.settle_session_launch(&request.request_id, Err("spawn failed".to_string()));
        let settled = shared
            .session_request_status(&request.request_id, "sess-1")
            .unwrap();
        assert_eq!(settled.state, RequestState::Failed);

        // The next id is the one after the burned one. A pane wearing a dead
        // pane's number is the confusion the reservation exists to prevent.
        let next = shared.reserve_session_id().unwrap();
        assert_ne!(next, burned);
        assert_eq!(next, "sess-2");
        assert_eq!(burned, "sess-1");
    }

    #[test]
    fn the_id_space_reports_exhaustion_instead_of_reusing_a_number() {
        let mut allocator = super::Allocator::default();
        allocator.initialize(&[format!("sess-{}", u64::MAX - 2)]);

        // The highest number the allocator will ever issue is `u64::MAX - 1`;
        // see `reserve` for why the very top one is given up deliberately.
        assert_eq!(
            allocator.reserve().unwrap(),
            format!("sess-{}", u64::MAX - 1)
        );

        let err = allocator.reserve().unwrap_err();
        assert!(err.contains("exhausted"), "{err}");
        // And it stays refused rather than wrapping back onto a live pane.
        assert!(allocator.reserve().is_err());
    }

    #[test]
    fn a_fresh_world_is_not_stale() {
        let request = fake_request("sreq-1", RequestState::Pending);
        assert_eq!(
            request_staleness(&request, false, 0, 0, Some("sess-1"), "main", 0, 0, true),
            None
        );
    }

    #[test]
    fn staleness_reports_stop_ahead_of_every_other_reason() {
        // Ordering matters because more than one of these is usually true at
        // once, and Stop is the one the user just did on purpose. Telling them
        // the project changed when they pressed Stop would be answering a
        // question they did not ask.
        let request = fake_request("sreq-1", RequestState::Pending);
        let reason =
            request_staleness(&request, true, 7, 7, Some("sess-1"), "main", 7, 7, false).unwrap();
        assert!(reason.contains("Stop was pressed"), "{reason}");
    }

    #[test]
    fn each_kind_of_context_change_is_named_separately() {
        let request = fake_request("sreq-1", RequestState::Pending);

        let reason =
            request_staleness(&request, false, 1, 0, Some("sess-1"), "main", 0, 0, true).unwrap();
        assert!(reason.contains("project changed"), "{reason}");

        let reason =
            request_staleness(&request, false, 0, 1, Some("sess-1"), "main", 0, 0, true).unwrap();
        assert!(reason.contains("conductor changed"), "{reason}");

        let reason =
            request_staleness(&request, false, 0, 0, Some("sess-1"), "main", 0, 1, true).unwrap();
        assert!(reason.contains("respawned"), "{reason}");

        let reason =
            request_staleness(&request, false, 0, 0, Some("sess-1"), "main", 0, 0, false).unwrap();
        assert!(reason.contains("no longer running"), "{reason}");
    }

    #[test]
    fn a_switch_away_and_back_is_a_different_world() {
        let (shared, dir) = shared_with_requester();
        let request = admit(&shared);
        let original = dir.path().canonicalize().unwrap();

        let other = tempfile::tempdir().expect("tempdir");
        shared.set_dir(other.path().canonicalize().unwrap());
        shared.set_dir(original.clone());
        assert_eq!(*shared.dir.lock().unwrap(), original);

        // The path is identical again, so a path comparison would say nothing
        // changed. Everything else did: the roster was reloaded from another
        // project's journal on the way through.
        let settled = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request;
        assert_eq!(settled.state, RequestState::Stale);
        assert!(
            settled
                .detail
                .as_deref()
                .unwrap()
                .contains("project changed"),
            "{settled:?}"
        );
        assert!(
            settled.session_id.is_none(),
            "a stale request reserved no id"
        );
    }

    #[test]
    fn a_respawned_requester_is_stale_even_though_its_id_is_still_live() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);

        // Same id, different process. Reusing `sess-1` is normal, which is why
        // liveness alone cannot answer this.
        shared.note_session("sess-1", "claude", "opus");
        shared.mark_request_pane_live("sess-1");

        let settled = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request;
        assert_eq!(settled.state, RequestState::Stale);
        assert!(
            settled.detail.as_deref().unwrap().contains("respawned"),
            "{settled:?}"
        );
    }

    #[test]
    fn a_dead_requester_settles_the_request_rather_than_launching_for_nobody() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        shared.mark_request_pane_dead("sess-1");

        let settled = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request;
        assert_eq!(settled.state, RequestState::Stale);
        assert!(
            settled
                .detail
                .as_deref()
                .unwrap()
                .contains("no longer running"),
            "{settled:?}"
        );
    }

    #[test]
    fn a_stop_between_the_request_and_the_approval_launches_nothing() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        shared.set_halted(true);

        let settled = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request;
        assert_eq!(settled.state, RequestState::Stale);
        assert!(settled.session_id.is_none(), "Stop must reserve no id");
        // And the id space is untouched, so the pane the user starts by hand
        // after a Stop gets the number they expect.
        assert_eq!(shared.reserve_session_id().unwrap(), "sess-1");
    }

    #[test]
    fn stop_also_refuses_a_new_request_outright() {
        let (shared, _dir) = shared_with_requester();
        shared.set_halted(true);
        let err = shared
            .admit_session_request("sess-1", "claude", "opus", "need a hand", false, false)
            .unwrap_err();
        assert!(err.contains("halted"), "{err}");
        assert_eq!(shared.session_request_list().admitted, 0, "charged nothing");
    }

    #[test]
    fn a_conductor_change_after_the_request_settles_it_as_stale() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        shared.set_conductor(Some("sess-2".to_string()));

        let settled = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request;
        assert_eq!(settled.state, RequestState::Stale);
        assert!(
            settled
                .detail
                .as_deref()
                .unwrap()
                .contains("conductor changed"),
            "{settled:?}"
        );
    }

    #[test]
    fn approving_the_same_request_twice_launches_once() {
        // The property the whole design rests on. Two clicks, a click racing a
        // keyboard shortcut, or two windows: only one may reach a spawn.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);

        let first = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request;
        assert_eq!(first.state, RequestState::Launching);
        let second = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request;

        assert_eq!(second.state, RequestState::Launching);
        assert_eq!(
            second.session_id, first.session_id,
            "the second caller reads back the first caller's id"
        );
        // One id consumed, not two: the second claim never reached the
        // allocator, so the caller cannot spawn a second process.
        assert_eq!(shared.reserve_session_id().unwrap(), "sess-2");
    }

    #[test]
    fn denying_a_request_that_is_already_launching_reads_back_the_truth() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        shared
            .claim_session_request(&request.request_id, None)
            .unwrap();

        // Denial after commitment would claim nothing was started when
        // something was. The record wins over the click.
        let denied = shared.deny_session_request(&request.request_id).unwrap();
        assert_eq!(denied.state, RequestState::Launching);
    }

    #[test]
    fn a_denied_request_cannot_then_be_approved() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);

        let denied = shared.deny_session_request(&request.request_id).unwrap();
        assert_eq!(denied.state, RequestState::Denied);

        let claimed = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request;
        assert_eq!(claimed.state, RequestState::Denied);
        assert!(claimed.session_id.is_none(), "denial reserved no id");
        assert_eq!(shared.reserve_session_id().unwrap(), "sess-1");
    }

    #[test]
    fn denying_twice_is_harmless() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let first = shared.deny_session_request(&request.request_id).unwrap();
        let second = shared.deny_session_request(&request.request_id).unwrap();
        assert_eq!(first.state, RequestState::Denied);
        assert_eq!(
            second.updated_ms, first.updated_ms,
            "the second changed nothing"
        );
    }

    #[test]
    fn an_observed_launch_failure_is_recorded_as_failed_with_its_reason() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        shared
            .claim_session_request(&request.request_id, None)
            .unwrap();

        shared.settle_session_launch(&request.request_id, Err("no such program".to_string()));
        let settled = shared
            .session_request_status(&request.request_id, "sess-1")
            .unwrap();
        assert_eq!(settled.state, RequestState::Failed);
        assert_eq!(settled.detail.as_deref(), Some("no such program"));
    }

    #[test]
    fn a_late_settle_cannot_reopen_a_request_that_already_finished() {
        // The RPC-timeout shape: the caller gave up and the outcome arrives
        // afterwards, or arrives twice. `Launching` is the only state a settle
        // may move, so a request settled as `Stale` by a Stop cannot later be
        // reported as `Started` by a call that was already in flight.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        shared
            .claim_session_request(&request.request_id, None)
            .unwrap();
        shared.settle_session_launch(&request.request_id, Ok(()));

        shared.settle_session_launch(&request.request_id, Err("late failure".to_string()));
        let settled = shared
            .session_request_status(&request.request_id, "sess-1")
            .unwrap();
        assert_eq!(settled.state, RequestState::Started);
        assert!(
            settled.detail.is_none(),
            "no failure was recorded over a success"
        );
    }

    #[test]
    fn settling_an_unknown_request_is_a_no_op_rather_than_a_panic() {
        let (shared, _dir) = shared_with_requester();
        shared.settle_session_launch("sreq-nope", Ok(()));
        assert!(shared.session_request_list().requests.is_empty());
    }

    #[test]
    fn three_requests_may_await_a_decision_and_a_fourth_may_not() {
        let (shared, _dir) = shared_with_requester();
        for _ in 0..MAX_OUTSTANDING_REQUESTS {
            admit(&shared);
        }
        let err = shared
            .admit_session_request("sess-1", "claude", "opus", "one more", false, false)
            .unwrap_err();
        assert!(err.contains("awaiting a human decision"), "{err}");

        // Resolving one frees exactly one slot: the cap counts what is waiting,
        // not what has ever been asked.
        let first = shared.session_request_list().requests[0].request_id.clone();
        shared.deny_session_request(&first).unwrap();
        admit(&shared);
    }

    #[test]
    fn a_launching_request_still_counts_against_the_outstanding_cap() {
        // Launching is not resolved. A pane that is mid-spawn is exactly the
        // situation where a conductor should not be queueing two more.
        let (shared, _dir) = shared_with_requester();
        let first = admit(&shared);
        admit(&shared);
        admit(&shared);
        shared
            .claim_session_request(&first.request_id, None)
            .unwrap();

        let err = shared
            .admit_session_request("sess-1", "claude", "opus", "one more", false, false)
            .unwrap_err();
        assert!(err.contains("awaiting a human decision"), "{err}");
    }

    #[test]
    fn the_run_total_is_not_refunded_by_a_denial() {
        let (shared, _dir) = shared_with_requester();
        for _ in 0..MAX_ADMITTED_REQUESTS {
            let request = admit(&shared);
            shared.deny_session_request(&request.request_id).unwrap();
        }
        let list = shared.session_request_list();
        assert_eq!(list.admitted, MAX_ADMITTED_REQUESTS);
        assert_eq!(list.outstanding, 0, "nothing is waiting, and yet");

        let err = shared
            .admit_session_request("sess-1", "claude", "opus", "one more", false, false)
            .unwrap_err();
        assert!(err.contains("already admitted"), "{err}");
    }

    #[test]
    fn a_malformed_request_is_refused_before_anything_is_charged() {
        let (shared, _dir) = shared_with_requester();

        let long_model = "x".repeat(MAX_MODEL_BYTES + 1);
        let cases: Vec<(&str, &str, &str, &str)> = vec![
            ("bash", "opus", "reason", "unknown host"),
            ("claude", "", "reason", "model is required"),
            ("claude", "opus", "  ", "reason is required"),
            ("claude", "opus", "line\nbreak", "control characters"),
            ("claude", &long_model, "reason", "over the"),
        ];
        for (kind, model, reason, expected) in cases {
            let err = shared
                .admit_session_request("sess-1", kind, model, reason, false, false)
                .unwrap_err();
            assert!(err.contains(expected), "{kind}/{model}: {err}");
        }

        let list = shared.session_request_list();
        assert_eq!(list.admitted, 0, "validation ran before the charge");
        assert!(list.requests.is_empty(), "and recorded nothing");
    }

    #[test]
    fn an_oversized_field_is_refused_rather_than_truncated() {
        // Truncating a reason would hand the user a decision to make about a
        // request whose text they cannot see the end of.
        let err = check_request_field(
            "reason",
            &"x".repeat(MAX_REASON_BYTES + 1),
            MAX_REASON_BYTES,
        )
        .unwrap_err();
        assert!(
            err.contains("shorten it rather than relying on truncation"),
            "{err}"
        );
        assert!(
            check_request_field("reason", &"x".repeat(MAX_REASON_BYTES), MAX_REASON_BYTES).is_ok()
        );
    }

    #[test]
    fn the_paid_openrouter_refusal_applies_at_admission_too() {
        // The existing guard is a rejection rule, not a model allowlist, and a
        // request is a launch path like any other.
        let (shared, _dir) = shared_with_requester();
        let err = shared
            .admit_session_request(
                "sess-1",
                "opencode",
                "openrouter/gpt-4o",
                "reason",
                false,
                false,
            )
            .unwrap_err();
        assert!(err.contains("paid OpenRouter"), "{err}");
        assert_eq!(shared.session_request_list().admitted, 0);

        shared
            .admit_session_request(
                "sess-1",
                "opencode",
                "openrouter/free",
                "reason",
                false,
                false,
            )
            .expect("a free id is admitted");
    }

    #[test]
    fn a_request_from_another_brain_is_refused() {
        let (shared, _dir) = shared_with_requester();
        shared.set_room("sess-1", "side");
        let err = shared
            .admit_session_request("sess-1", "claude", "opus", "reason", false, false)
            .unwrap_err();
        assert!(err.contains("'main' brain only"), "{err}");
    }

    #[test]
    fn only_the_pane_that_made_a_request_can_read_it() {
        // Reading grants no authority, but it does leak what another agent is
        // doing, and a pane reading someone else's id would poll forever on a
        // request it cannot affect.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);

        let err = shared
            .session_request_status(&request.request_id, "sess-2")
            .unwrap_err();
        assert!(err.contains("belongs to another pane"), "{err}");
        shared
            .session_request_status(&request.request_id, "sess-1")
            .expect("its own");
    }

    #[test]
    fn a_request_is_unreadable_from_a_brain_it_was_not_made_in() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        shared.set_room("sess-1", "side");

        let err = shared
            .session_request_status(&request.request_id, "sess-1")
            .unwrap_err();
        assert!(err.contains("was made from brain 'main'"), "{err}");
    }

    #[test]
    fn a_respawned_pane_cannot_read_its_predecessors_request() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        shared.note_session("sess-1", "claude", "opus");

        let err = shared
            .session_request_status(&request.request_id, "sess-1")
            .unwrap_err();
        assert!(err.contains("earlier incarnation"), "{err}");
    }

    #[test]
    fn an_unknown_id_and_an_evicted_one_read_the_same() {
        // Telling them apart would need a permanent record of every id ever
        // issued. Saying `NotFoundOrExpired` to both is the honest shape.
        let (shared, _dir) = shared_with_requester();
        let err = shared
            .session_request_status("sreq-999", "sess-1")
            .unwrap_err();
        assert!(err.contains("NotFoundOrExpired"), "{err}");
        let err = shared.deny_session_request("sreq-999").unwrap_err();
        assert!(err.contains("NotFoundOrExpired"), "{err}");
        let err = shared.claim_session_request("sreq-999", None).unwrap_err();
        assert!(err.contains("NotFoundOrExpired"), "{err}");
    }

    #[test]
    fn the_history_stays_bounded_and_evicts_only_terminal_records() {
        let mut store = super::RequestStore::default();
        store
            .requests
            .push(fake_request("keep-pending", RequestState::Pending));
        store
            .requests
            .push(fake_request("keep-launching", RequestState::Launching));
        for n in 0..MAX_TERMINAL_REQUESTS + 5 {
            store
                .requests
                .push(fake_request(&format!("done-{n}"), RequestState::Started));
        }

        Shared::evict_terminal_requests(&mut store);

        let terminal = store
            .requests
            .iter()
            .filter(|r| r.state.is_terminal())
            .count();
        assert_eq!(terminal, MAX_TERMINAL_REQUESTS);
        assert!(
            store
                .requests
                .iter()
                .any(|r| r.request_id == "keep-pending"),
            "a pending request is never evicted"
        );
        assert!(
            store
                .requests
                .iter()
                .any(|r| r.request_id == "keep-launching"),
            "nor a launching one"
        );
        // The oldest terminal records go first, so the newest history survives.
        assert!(!store.requests.iter().any(|r| r.request_id == "done-0"));
        assert!(store
            .requests
            .iter()
            .any(|r| r.request_id == format!("done-{}", MAX_TERMINAL_REQUESTS + 4)));
    }

    #[test]
    fn a_reset_clears_the_allowance_but_preserves_undecided_work() {
        let (shared, _dir) = shared_with_requester();
        let pending = admit(&shared);
        let launching = admit(&shared);
        let denied = admit(&shared);
        shared
            .claim_session_request(&launching.request_id, None)
            .unwrap();
        shared.deny_session_request(&denied.request_id).unwrap();

        let list = shared.reset_session_requests();

        assert_eq!(list.admitted, 0, "the allowance is what a reset resets");
        assert_eq!(list.outstanding, 2, "a reset is not a cancellation");
        let ids: Vec<&str> = list
            .requests
            .iter()
            .map(|r| r.request_id.as_str())
            .collect();
        assert!(ids.contains(&pending.request_id.as_str()));
        assert!(ids.contains(&launching.request_id.as_str()));
        assert!(
            !ids.contains(&denied.request_id.as_str()),
            "terminal history is cleared with the allowance"
        );
    }

    #[test]
    fn a_reset_cannot_let_a_new_request_reuse_an_id_a_poller_still_holds() {
        let (shared, _dir) = shared_with_requester();
        let first = admit(&shared);
        shared.deny_session_request(&first.request_id).unwrap();
        shared.reset_session_requests();

        let second = admit(&shared);
        assert_ne!(
            second.request_id, first.request_id,
            "an agent polling the old id must not be answered about a new request"
        );
    }

    #[test]
    fn an_edited_model_is_what_gets_recorded_on_the_launch() {
        // The human can change the model in the approval dialog. Whatever they
        // approve is what the record has to say afterwards, or the history
        // describes a launch that did not happen.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        assert_eq!(request.model, "opus");

        let claimed = shared
            .claim_session_request(&request.request_id, Some("sonnet"))
            .unwrap()
            .request;
        assert_eq!(claimed.model, "sonnet");
        assert!(
            !claimed.model_verified,
            "an edit does not inherit verification"
        );
        assert_eq!(
            shared
                .session_request_status(&request.request_id, "sess-1")
                .unwrap()
                .model,
            "sonnet"
        );
    }

    #[test]
    fn a_verified_model_says_so_and_an_unverified_one_does_not() {
        // The flag exists because only some hosts have a catalogue to check
        // against, and reporting a Claude model as verified would be a claim
        // nothing backs.
        let (shared, _dir) = shared_with_requester();
        let unverified = admit(&shared);
        assert!(!unverified.model_verified);

        let verified = shared
            .admit_session_request("sess-1", "codex", "gpt-5", "reason", false, true)
            .unwrap();
        assert!(verified.model_verified);
    }

    #[test]
    fn what_the_ui_reads_matches_what_the_store_holds() {
        let (shared, _dir) = shared_with_requester();
        let list = shared.session_request_list();
        assert_eq!(list.outstanding_limit, MAX_OUTSTANDING_REQUESTS);
        assert_eq!(list.admitted_limit, MAX_ADMITTED_REQUESTS);
        assert!(list.allocator_ready, "the fixture finished restoring");

        let (closed, _dir2) = shared_for_test();
        assert!(
            !closed.session_request_list().allocator_ready,
            "before restore the UI must be able to say so"
        );
    }

    #[test]
    fn the_captured_project_is_the_selected_one_not_its_journal_directory() {
        // The defect this replaces: admission copied `Shared::dir`, which for a
        // project `/repo` is `/repo/.pantheon/context`. An approved agent was
        // then launched with the journal folder as its working directory, and
        // could fail outright when that folder did not exist yet.
        let (shared, storage) = shared_with_requester();
        let project = tempfile::tempdir().expect("project dir");
        let project_path = project.path().canonicalize().unwrap();
        shared.set_selected_project(Some(project_path.clone()), storage.path().join("context"));
        shared.set_conductor(Some("sess-1".to_string()));

        let request = admit(&shared);
        assert_eq!(
            request.project.as_deref(),
            Some(project_path.to_string_lossy().as_ref()),
            "the request captures the project the human picked"
        );
        assert_ne!(
            request.project,
            shared
                .dir
                .lock()
                .unwrap()
                .to_string_lossy()
                .to_string()
                .into(),
            "and not the directory its journal is written to"
        );
    }

    #[test]
    fn with_no_project_selected_a_request_captures_none() {
        // Not the app data context path dressed up as a project. A request
        // carrying that would launch an agent into the application's own
        // storage.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        assert_eq!(request.project, None);
    }

    // --- startup admission ----------------------------------------------------

    #[test]
    fn a_pane_that_has_not_connected_is_refused_its_first_dispatch() {
        let now = 1_000_000;
        let state = startup_label(None, now, now);
        assert_eq!(state, StartupState::Starting);

        let err = startup_admission("sess-2", state, false, None).unwrap_err();
        assert!(err.contains("has not connected"), "{err}");
    }

    #[test]
    fn a_connected_but_noisy_pane_is_refused_for_a_different_reason() {
        // Two refusals, kept apart because they need different things from the
        // user: one is a wait, the other is a wait for something else.
        let state = startup_label(Some(5), 0, 10);
        assert_eq!(state, StartupState::Connected);

        let err = startup_admission("sess-2", state, false, Some(0)).unwrap_err();
        assert!(err.contains("still producing output"), "{err}");
        let err = startup_admission("sess-2", state, false, None).unwrap_err();
        assert!(err.contains("still producing output"), "{err}");

        startup_admission(
            "sess-2",
            state,
            false,
            Some(crate::headless::HEADLESS_QUIET_MS),
        )
        .expect("quiet for long enough");
    }

    #[test]
    fn a_ready_timeout_never_claims_the_pane_is_dead() {
        let state = startup_label(None, 0, REQUEST_PANE_READY_TIMEOUT_MS);
        assert_eq!(state, StartupState::ReadyTimeout);

        let err = startup_admission("sess-2", state, false, None).unwrap_err();
        assert!(err.contains("Nothing was killed"), "{err}");
        assert!(err.contains("no replacement was started"), "{err}");
        assert!(err.contains("may still connect"), "{err}");
        assert!(!err.contains("failed"), "a timeout is not a failure: {err}");
    }

    #[test]
    fn the_deadline_is_a_deadline_and_not_a_rounding() {
        assert_eq!(
            startup_label(None, 0, REQUEST_PANE_READY_TIMEOUT_MS - 1),
            StartupState::Starting
        );
        assert_eq!(
            startup_label(None, 0, REQUEST_PANE_READY_TIMEOUT_MS),
            StartupState::ReadyTimeout
        );
    }

    #[test]
    fn a_pane_that_connects_late_stops_reading_as_timed_out() {
        // The label is derived, not stored, so a recorded timeout does not
        // become a verdict the pane can never escape.
        let late = REQUEST_PANE_READY_TIMEOUT_MS * 3;
        assert_eq!(startup_label(Some(late), 0, late), StartupState::Connected);
    }

    #[test]
    fn an_already_admitted_pane_is_not_gated_again() {
        // A startup gate, not a permanent restriction. Once a pane has taken a
        // dispatch it behaves like any manual pane, including going quiet
        // mid-task without becoming undispatchable.
        for state in [
            StartupState::Starting,
            StartupState::Connected,
            StartupState::ReadyTimeout,
        ] {
            startup_admission("sess-2", state, true, None)
                .unwrap_or_else(|e| panic!("{state:?} should be admitted once past startup: {e}"));
        }
    }

    #[test]
    fn a_manual_pane_keeps_its_existing_behaviour() {
        // Nothing registered it, so the extra check does not apply to it at
        // all. This increment deliberately leaves manual panes alone.
        let (shared, _dir) = shared_with_requester();
        shared
            .admit_request_pane_dispatch("sess-9")
            .expect("not a request pane");
    }

    #[test]
    fn a_started_launch_registers_the_pane_and_gates_it() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let claimed = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request;
        let pane = claimed.session_id.clone().unwrap();
        shared.settle_session_launch(&request.request_id, Ok(()));

        let record = shared.request_pane_startup(&pane).expect("registered");
        assert_eq!(record.state, StartupState::Starting);
        assert!(!record.admitted);

        let err = shared.admit_request_pane_dispatch(&pane).unwrap_err();
        assert!(err.contains("has not connected"), "{err}");
    }

    #[test]
    fn a_failed_launch_registers_no_pane_to_wait_for() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let claimed = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request;
        let pane = claimed.session_id.clone().unwrap();
        shared.settle_session_launch(&request.request_id, Err("boom".to_string()));

        assert!(
            shared.request_pane_startup(&pane).is_none(),
            "there is no pane, so there is nothing to be Starting"
        );
    }

    #[test]
    fn a_pane_that_connected_before_its_launch_settled_is_not_stuck_starting() {
        // A CLI can reach the endpoint before the spawn call returns. Without
        // seeding from `connected`, that pane would read `Starting` until it
        // timed out, and refuse every dispatch in the meantime.
        let (shared, _dir) = shared_with_requester();
        shared
            .connected
            .lock()
            .unwrap()
            .insert("sess-2".to_string());

        shared.register_request_pane("sess-2");
        let record = shared.request_pane_startup("sess-2").expect("registered");
        assert_eq!(record.state, StartupState::Connected);
    }

    #[test]
    fn a_respawn_restarts_a_request_panes_startup_state_without_dropping_it() {
        // Same id, different process. Whatever the last incarnation earned,
        // this one has not connected and has not taken a dispatch.
        //
        // This test previously asserted the record was gone, which is a
        // different claim and the wrong one: a pane with no record is read as
        // a manual pane and admitted without the startup check. Losing the
        // history and losing the gate are not the same thing, and only the
        // first is wanted here.
        let (shared, _dir) = shared_with_requester();
        shared.register_request_pane("sess-2");
        shared.mark_request_pane_admitted("sess-2");
        assert!(shared.request_pane_startup("sess-2").unwrap().admitted);

        shared.note_session("sess-2", "claude", "opus");
        let record = shared
            .request_pane_startup("sess-2")
            .expect("the pane is still one a request created");
        assert!(!record.admitted, "the new process has taken no dispatch");
        assert_eq!(record.state, StartupState::Starting);
        assert_eq!(record.connected_ms, None);
        assert!(
            shared.admit_request_pane_dispatch("sess-2").is_err(),
            "and it is still gated until it connects"
        );
    }

    #[test]
    fn the_spawn_that_follows_a_claim_does_not_erase_the_startup_gate() {
        // The regression. `spawn_session_inner` calls `note_session` on its way
        // to creating the PTY, so this runs on the FIRST spawn of a requested
        // pane, between the claim that registered it and the process existing.
        // While that call deleted the record, every approved session was
        // dispatchable the instant it was claimed, before it had connected.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let claim = shared
            .claim_session_request(&request.request_id, None)
            .unwrap();
        let pane = claim.request.session_id.clone().expect("claimed an id");
        assert!(shared.request_pane_startup(&pane).is_some());

        // Exactly what the production spawn helper does next.
        shared.note_session(&pane, "claude", "opus");

        assert!(
            shared.request_pane_startup(&pane).is_some(),
            "the pane a request created is still one a request created"
        );
        assert!(
            shared.admit_request_pane_dispatch(&pane).is_err(),
            "a newly requested pane stays blocked until it connects"
        );
    }

    #[test]
    fn a_requester_that_dies_between_validation_and_commitment_is_not_launched() {
        // Astra's probe, kept as written. The seam fires after the staleness
        // check has passed and before anything is committed, and the hook does
        // the same non-gated liveness removal a pane's death does.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let weak = Arc::downgrade(&shared);
        shared.set_test_seam(move |hit| {
            if hit == "request-claim-validated" {
                weak.upgrade().unwrap().mark_request_pane_dead("sess-1");
            }
        });
        let claim = shared
            .claim_session_request(&request.request_id, None)
            .unwrap();
        assert!(!claim.launch_authorized, "requester died before commitment");

        // And the settled shape, which the probe did not reach. Without the
        // rest of this the request could come back unauthorized while still
        // sitting in the store as `Launching`, waiting out a launch that will
        // never be reported either way.
        assert_eq!(claim.request.state, RequestState::Stale);
        assert_eq!(
            claim.request.detail.as_deref(),
            Some("pane sess-1 is no longer running")
        );
        assert_eq!(
            claim.request.session_id, None,
            "a request that never launched must not name a pane"
        );
        assert!(
            shared.request_pane_startups().is_empty(),
            "and no pane was registered for it"
        );
    }

    /// Drive a claim to the named seam, run `during` on another thread while the
    /// claim is parked there, and return the claim.
    ///
    /// The other thread is the point. A removal takes the gate for write, and
    /// the claim is holding it for read on this thread, so calling one inline
    /// from a seam hook would deadlock rather than race. Two threads is the
    /// only shape in which the ordering is a question at all.
    fn claim_while(
        shared: &Arc<Shared>,
        request_id: &str,
        seam: &'static str,
        during: impl FnOnce() + Send + 'static,
    ) -> Result<super::RequestClaim, String> {
        let (reached_tx, reached_rx) = std::sync::mpsc::channel();
        let other = std::thread::spawn(move || {
            reached_rx.recv().expect("seam was never reached");
            during();
        });
        let reached = Mutex::new(Some(reached_tx));
        shared.set_test_seam(move |hit| {
            if hit == seam {
                if let Some(tx) = reached.lock().unwrap().take() {
                    tx.send(()).unwrap();
                }
                // Long enough for the other thread to be waiting on the gate.
                // The assertions do not depend on it: the claim holds the gate
                // for read throughout, so a gated removal cannot complete here
                // however the two threads are scheduled. This only makes the
                // interleaving the realistic one.
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        });
        let claim = shared.claim_session_request(request_id, None);
        other.join().expect("the racing thread panicked");
        claim
    }

    #[test]
    fn a_close_racing_a_commit_is_ordered_after_it() {
        // Commitment wins. The user closes the requester's pane while the claim
        // is between its liveness snapshot and returning authority. The close
        // takes the lifecycle gate for write and the claim holds it for read,
        // so the close lands after, and the already-made decision stands rather
        // than being retroactively invalidated.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let engine = shared.engine.clone();

        let claim = claim_while(&shared, &request.request_id, "request-claim-committed", {
            let engine = engine.clone();
            move || engine.kill("sess-1")
        })
        .unwrap();

        assert!(claim.launch_authorized, "the commit was already decided");
        assert_eq!(claim.request.state, RequestState::Launching);
        // And the close did happen, once the gate was free.
        assert!(!shared.live_request_panes().contains(&"sess-1".to_string()));
    }

    #[test]
    fn a_close_that_completes_first_stops_the_commit() {
        // Removal wins. The same close, finished before the claim starts, and
        // now the claim cannot commit from a snapshot that predates it.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);

        shared.engine.kill("sess-1");
        let claim = shared
            .claim_session_request(&request.request_id, None)
            .unwrap();

        assert!(!claim.launch_authorized);
        assert_eq!(claim.request.state, RequestState::Stale);
        assert_eq!(
            claim.request.detail.as_deref(),
            Some("pane sess-1 is no longer running")
        );
        assert_eq!(claim.request.session_id, None);
        assert!(shared.request_pane_startups().is_empty());
    }

    #[test]
    fn an_agent_exit_racing_a_commit_is_ordered_after_it() {
        // The same two orders for the half a user never triggers: the agent
        // quit or crashed and the forwarding loop is tearing its session down.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let engine = shared.engine.clone();

        let claim = claim_while(&shared, &request.request_id, "request-claim-committed", {
            let engine = engine.clone();
            move || crate::release_exited_session(&engine, "sess-1")
        })
        .unwrap();

        assert!(claim.launch_authorized, "the commit was already decided");
        assert!(!shared.live_request_panes().contains(&"sess-1".to_string()));
    }

    #[test]
    fn an_agent_exit_that_completes_first_stops_the_commit() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);

        crate::release_exited_session(&shared.engine, "sess-1");
        let claim = shared
            .claim_session_request(&request.request_id, None)
            .unwrap();

        assert!(!claim.launch_authorized);
        assert_eq!(claim.request.state, RequestState::Stale);
        assert_eq!(
            claim.request.detail.as_deref(),
            Some("pane sess-1 is no longer running")
        );
    }

    #[test]
    fn a_close_at_the_earlier_seam_is_also_ordered_after_the_commit() {
        // The same guarantee one seam earlier, before reservation rather than
        // after it. Astra's probe fires at this seam with the ungated helper,
        // which stands for a death nothing can order; this is the orderable
        // half at the same point, and it must reach the opposite answer.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let engine = shared.engine.clone();

        let claim = claim_while(&shared, &request.request_id, "request-claim-validated", {
            let engine = engine.clone();
            move || engine.kill("sess-1")
        })
        .unwrap();

        assert!(
            claim.launch_authorized,
            "a close cannot complete inside the gated section"
        );
        assert!(!shared.live_request_panes().contains(&"sess-1".to_string()));
    }

    #[test]
    fn the_liveness_recheck_does_not_withdraw_a_claim_whose_requester_is_alive() {
        // The recheck runs on every authorized claim, so its false-positive
        // behaviour matters as much as its true positives: a claim it withdrew
        // by accident would be an approval the user made and never got.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let claim = shared
            .claim_session_request(&request.request_id, None)
            .unwrap();

        assert!(claim.launch_authorized);
        assert_eq!(claim.request.state, RequestState::Launching);
        let pane = claim.request.session_id.expect("claimed an id");
        assert!(
            shared.request_pane_startup(&pane).is_some(),
            "startup tracking still begins at the claim"
        );
    }

    #[test]
    fn a_manual_pane_is_untouched_by_the_restart() {
        // The other half: `note_session` is the ordinary path for every manual
        // pane too, and none of them has a record. The restart must not invent
        // one, or manual panes would acquire a startup gate this increment
        // deliberately does not give them.
        let (shared, _dir) = shared_with_requester();
        shared.note_session("sess-9", "claude", "opus");
        assert!(shared.request_pane_startup("sess-9").is_none());
        assert!(shared.admit_request_pane_dispatch("sess-9").is_ok());
    }

    #[test]
    fn a_pane_that_reconnected_during_the_restart_is_not_sent_back_to_starting() {
        // `note_session` clears `connected` and then restarts the record. A
        // CLI that reaches its endpoint in between is connected, and the
        // restart reads `connected` rather than assuming its own clear still
        // holds, so that pane is not left waiting out a timeout it already
        // beat.
        let (shared, _dir) = shared_with_requester();
        shared.register_request_pane("sess-2");
        shared.note_session("sess-2", "claude", "opus");
        assert_eq!(
            shared.request_pane_startup("sess-2").unwrap().state,
            StartupState::Starting
        );

        shared.mark_connected("sess-2");
        shared.restart_request_pane("sess-2");
        assert_eq!(
            shared.request_pane_startup("sess-2").unwrap().state,
            StartupState::Connected
        );
    }

    #[test]
    fn two_concurrent_requests_cannot_both_take_the_last_free_slot() {
        // The cap check and the charge are under one lock for this reason. Two
        // agents asking at the same moment is not exotic: a conductor fanning
        // work out is the normal case, and a run that admits four requests
        // when its limit is three has no limit.
        let (shared, _dir) = shared_with_requester();
        for _ in 0..MAX_OUTSTANDING_REQUESTS - 1 {
            admit(&shared);
        }

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let shared = shared.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    shared.admit_session_request("sess-1", "claude", "opus", "race", false, false)
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        let admitted = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(admitted, 1, "exactly one of the two took the slot");
        let list = shared.session_request_list();
        assert_eq!(list.outstanding, MAX_OUTSTANDING_REQUESTS);
        assert_eq!(
            list.admitted, MAX_OUTSTANDING_REQUESTS as u32,
            "the refused one was charged nothing"
        );
    }

    #[test]
    fn two_concurrent_approvals_reserve_exactly_one_id() {
        // The same property at the other end: two windows, or a click racing a
        // keyboard shortcut, must not produce two panes for one request.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let shared = shared.clone();
                let barrier = barrier.clone();
                let id = request.request_id.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    shared.claim_session_request(&id, None)
                })
            })
            .collect();
        let claims: Vec<super::RequestClaim> = handles
            .into_iter()
            .map(|h| h.join().unwrap().expect("both callers get an answer"))
            .collect();

        assert_eq!(
            claims[0].request.session_id, claims[1].request.session_id,
            "the loser reads back the winner's id rather than getting its own"
        );
        assert_eq!(claims[0].request.state, RequestState::Launching);
        // The id is not the property that matters, and asserting only it is how
        // this test used to pass while both callers went on to spawn. Exactly
        // one caller may invoke the launch, and exactly one may settle it.
        assert_eq!(
            claims.iter().filter(|c| c.launch_authorized).count(),
            1,
            "exactly one caller is authorized to launch and to settle"
        );
        // One id consumed whichever way the two threads interleaved.
        assert_eq!(shared.reserve_session_id().unwrap(), "sess-2");
    }

    #[test]
    fn the_ui_list_reports_every_request_panes_startup_state() {
        let (shared, _dir) = shared_with_requester();
        shared.register_request_pane("sess-3");
        shared.register_request_pane("sess-2");

        let startups = shared.session_request_list().startups;
        let panes: Vec<&str> = startups.iter().map(|s| s.pane.as_str()).collect();
        assert_eq!(
            panes,
            vec!["sess-2", "sess-3"],
            "sorted, so the UI does not jump"
        );
        assert!(startups.iter().all(|s| s.state == StartupState::Starting));
    }

    // --- the launch lifecycle -------------------------------------------------

    #[test]
    fn a_claim_registers_its_pane_before_any_process_exists() {
        // Registration used to wait for a successful spawn, which left a real
        // window: a CLI can reach its MCP endpoint before the spawn call that
        // started it has returned. A pane with no startup record is treated as
        // a manual pane, so that window skipped the first-dispatch gate and the
        // connection accounting entirely.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let claim = shared
            .claim_session_request(&request.request_id, None)
            .unwrap();
        let pane = claim.request.session_id.clone().expect("reserved an id");

        let record = shared
            .request_pane_startup(&pane)
            .expect("the pane is tracked from the claim, before anything is spawned");
        assert_eq!(record.state, StartupState::Starting);
        assert!(!record.admitted);
    }

    #[test]
    fn a_just_claimed_pane_must_connect_before_its_first_dispatch() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let pane = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request
            .session_id
            .expect("reserved an id");

        let err = shared
            .admit_request_pane_dispatch(&pane)
            .expect_err("a pane that has not connected cannot be dispatched to");
        assert!(err.contains(&pane), "{err}");
    }

    #[test]
    fn a_started_request_is_recorded_while_its_pane_is_still_starting() {
        // `Started` means the child exists, not that it has finished. The
        // command used to await the whole of the spawn helper, which returns
        // when the *session* ends, so a healthy agent sat in `Launching` for
        // its entire life and three of them held the outstanding cap forever.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let pane = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request
            .session_id
            .expect("reserved an id");

        shared.settle_session_launch(&request.request_id, Ok(()));

        let settled = shared
            .session_request_status(&request.request_id, "sess-1")
            .unwrap();
        assert_eq!(settled.state, RequestState::Started);
        assert_eq!(
            shared.request_pane_startup(&pane).map(|r| r.state),
            Some(StartupState::Starting),
            "started, and still waiting for the agent to connect"
        );
        assert_eq!(
            shared.session_request_list().outstanding,
            0,
            "a started request no longer holds a slot"
        );
    }

    #[test]
    fn a_failed_launch_forgets_the_pane_the_claim_registered() {
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        let pane = shared
            .claim_session_request(&request.request_id, None)
            .unwrap()
            .request
            .session_id
            .expect("reserved an id");
        assert!(shared.request_pane_startup(&pane).is_some());

        shared.settle_session_launch(&request.request_id, Err("no such program".to_string()));
        assert!(
            shared.request_pane_startup(&pane).is_none(),
            "no process exists for this pane and none ever will"
        );
    }

    #[test]
    fn a_repeat_approval_gets_no_authority_and_cannot_overwrite_a_live_launch() {
        // The sequential half of the duplicate-approval defect. The first claim
        // wins; the second used to read back `Launching` and, because the
        // command could not tell that from having just won, went on to call the
        // spawn helper for the same reserved id. The helper's duplicate check
        // refused, and that observed failure settled a request whose first
        // process was running perfectly well as `Failed`.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);

        let first = shared
            .claim_session_request(&request.request_id, None)
            .unwrap();
        assert!(first.launch_authorized);
        let pane = first.request.session_id.clone().unwrap();

        let second = shared
            .claim_session_request(&request.request_id, None)
            .unwrap();
        assert!(
            !second.launch_authorized,
            "a repeat approval starts nothing, so it may settle nothing"
        );
        assert_eq!(second.request.state, RequestState::Launching);
        assert_eq!(second.request.session_id.as_deref(), Some(pane.as_str()));

        // The winner's launch then succeeds, and the record says so. Nothing
        // the loser did could have turned this into `Failed`.
        shared.settle_session_launch(&request.request_id, Ok(()));
        assert_eq!(
            shared
                .session_request_status(&request.request_id, "sess-1")
                .unwrap()
                .state,
            RequestState::Started
        );
    }

    // --- the lifecycle gate ---------------------------------------------------

    #[test]
    fn stop_settles_pending_requests_so_resume_cannot_revive_them() {
        // Consulting `halted` at commitment refuses an approval only while Stop
        // is in force. A request that was pending when the human pressed Stop
        // was made in a world that no longer exists, and resuming for an
        // unrelated reason must not make it launchable again.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);

        shared.set_halted(true);
        let stopped = shared
            .session_request_status(&request.request_id, "sess-1")
            .unwrap();
        assert_eq!(stopped.state, RequestState::Stale);
        assert!(
            stopped
                .detail
                .as_deref()
                .unwrap()
                .contains("Stop was pressed"),
            "{stopped:?}"
        );

        shared.set_halted(false);
        let claim = shared
            .claim_session_request(&request.request_id, None)
            .unwrap();
        assert!(!claim.launch_authorized, "Resume must not resurrect it");
        assert_eq!(claim.request.state, RequestState::Stale);
    }

    #[test]
    fn a_launching_request_survives_stop_because_its_process_may_already_exist() {
        // The other half of the rule. Rewriting a claimed record would claim
        // nothing was started when something was; Stop kills running work
        // through its own path.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        shared
            .claim_session_request(&request.request_id, None)
            .unwrap();

        shared.set_halted(true);
        assert_eq!(
            shared
                .session_request_status(&request.request_id, "sess-1")
                .unwrap()
                .state,
            RequestState::Launching
        );
    }

    /// Run `body` with the claim paused at `label`, and report whether a
    /// world-changing call on another thread was able to complete meanwhile.
    ///
    /// The sleep is deliberate and only ever runs in the direction that makes
    /// an ungated build *fail*: without the gate the mutation completes and the
    /// flag is set. The mutating thread signals before it calls, so a thread
    /// that was simply never scheduled cannot be mistaken for one that blocked.
    fn mutation_lands_while_paused_at(
        label: &'static str,
        pause: impl FnOnce(Arc<Shared>) + Send + 'static,
        mutate: impl FnOnce(Arc<Shared>) + Send + 'static,
        shared: Arc<Shared>,
    ) -> bool {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (paused_tx, paused_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        shared.set_test_seam(move |hit| {
            if hit == label {
                paused_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }
        });

        let paused_thread = {
            let shared = shared.clone();
            std::thread::spawn(move || pause(shared))
        };
        paused_rx.recv().expect("the paused path reached the seam");

        let landed = Arc::new(AtomicBool::new(false));
        let (going_tx, going_rx) = std::sync::mpsc::channel();
        let mutating_thread = {
            let shared = shared.clone();
            let landed = landed.clone();
            std::thread::spawn(move || {
                going_tx.send(()).unwrap();
                mutate(shared);
                landed.store(true, Ordering::SeqCst);
            })
        };
        going_rx.recv().expect("the mutating thread is running");
        std::thread::sleep(std::time::Duration::from_millis(200));
        let observed = landed.load(Ordering::SeqCst);

        release_tx.send(()).unwrap();
        paused_thread.join().unwrap();
        mutating_thread.join().unwrap();
        observed
    }

    #[test]
    fn a_project_switch_cannot_land_between_validation_and_commitment() {
        // Independently atomic epochs let a claim read `halted == false` and
        // matching epochs, then have Stop or a switch complete, and still
        // reserve an id and write `Launching`. The change won the race and a
        // process was authorized anyway.
        let (shared, storage) = shared_with_requester();
        let request = admit(&shared);
        let id = request.request_id.clone();
        let elsewhere = storage.path().join("elsewhere");

        let landed = mutation_lands_while_paused_at(
            "request-claim-validated",
            move |shared| {
                let claim = shared.claim_session_request(&id, None).unwrap();
                assert!(
                    claim.launch_authorized,
                    "the claim commits into the world it validated"
                );
            },
            move |shared| shared.set_selected_project(Some(elsewhere.clone()), elsewhere),
            shared,
        );
        assert!(
            !landed,
            "a project switch completed between validation and commitment"
        );
    }

    #[test]
    fn a_capture_cannot_take_one_projects_path_and_anothers_epoch() {
        // Admission read the project before taking the request lock and stamped
        // the epochs after, so a complete switch in between produced a request
        // holding A's path with B's epoch. Approval then found every epoch
        // matching and launched an agent into the wrong directory.
        let (shared, storage) = shared_with_requester();
        let first = tempfile::tempdir().expect("first project");
        let first_path = first.path().canonicalize().unwrap();
        shared.set_selected_project(Some(first_path.clone()), storage.path().join("one"));
        let second = storage.path().join("two");

        let landed = mutation_lands_while_paused_at(
            "request-capture",
            |shared| {
                admit(&shared);
            },
            move |shared| shared.set_selected_project(Some(second.clone()), second),
            shared.clone(),
        );
        assert!(
            !landed,
            "a project switch completed between the project read and its epoch"
        );

        // Path and epoch agree, so the switch that followed makes this stale
        // rather than launchable. A torn capture would pass this claim.
        let request = shared.session_request_list().requests.pop().unwrap();
        assert_eq!(
            request.project.as_deref(),
            Some(first_path.to_string_lossy().as_ref())
        );
        let claim = shared
            .claim_session_request(&request.request_id, None)
            .unwrap();
        assert!(!claim.launch_authorized);
        assert_eq!(claim.request.state, RequestState::Stale);
        assert!(
            claim
                .request
                .detail
                .as_deref()
                .unwrap()
                .contains("project changed"),
            "{:?}",
            claim.request.detail
        );
    }

    /// A current-thread runtime, because these two exercise an async ordering
    /// and the suite is otherwise synchronous.
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(future)
    }

    #[test]
    fn an_approved_launch_records_started_without_waiting_for_the_session_to_end() {
        // The heart of the first defect. `spawn_session_inner` returns when the
        // *session* ends, so awaiting it meant `Started` was written after the
        // child had exited and its handle had already been removed.
        //
        // `failed` here is never sent and never dropped: it stands for a
        // session that is still running with its output still being forwarded.
        // If `settle_approved_launch` awaited it, this test would hang.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        assert!(
            shared
                .claim_session_request(&request.request_id, None)
                .unwrap()
                .launch_authorized
        );

        let (launched_tx, launched_rx) = tokio::sync::oneshot::channel::<()>();
        let (_failed_tx, failed_rx) = tokio::sync::oneshot::channel::<String>();
        launched_tx.send(()).expect("the child exists");

        block_on(crate::settle_approved_launch(
            &shared,
            &request.request_id,
            launched_rx,
            failed_rx,
        ));

        assert_eq!(
            shared
                .session_request_status(&request.request_id, "sess-1")
                .unwrap()
                .state,
            RequestState::Started,
            "started while the session and its output stream are still alive"
        );
    }

    #[test]
    fn a_launch_that_never_started_is_settled_with_the_error_it_reported() {
        // The other branch: the sender is dropped because the spawn returned an
        // error before insertion, and the observed error follows. `Failed` is
        // never invented, so this waits for the real one rather than racing it.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        shared
            .claim_session_request(&request.request_id, None)
            .unwrap();

        let (launched_tx, launched_rx) = tokio::sync::oneshot::channel::<()>();
        let (failed_tx, failed_rx) = tokio::sync::oneshot::channel::<String>();
        drop(launched_tx);
        failed_tx.send("no such program".to_string()).unwrap();

        block_on(crate::settle_approved_launch(
            &shared,
            &request.request_id,
            launched_rx,
            failed_rx,
        ));

        let settled = shared
            .session_request_status(&request.request_id, "sess-1")
            .unwrap();
        assert_eq!(settled.state, RequestState::Failed);
        assert_eq!(settled.detail.as_deref(), Some("no such program"));
    }

    // --- requester authority --------------------------------------------------

    #[test]
    fn a_demotion_before_admission_is_refused_even_with_a_current_epoch() {
        // The tool layer proves conductor authority before a catalogue probe
        // that can take seconds. A demotion during that probe left admission
        // stamping the *new* conductor's epoch onto the old conductor's
        // request, and every later epoch check then matched.
        let (shared, _dir) = shared_with_requester();
        shared.set_conductor(Some("sess-2".to_string()));

        let err = shared
            .admit_session_request("sess-1", "claude", "opus", "need a hand", false, false)
            .expect_err("a demoted pane cannot admit a request");
        assert!(err.contains("does not hold the role"), "{err}");
    }

    #[test]
    fn a_dead_requester_cannot_admit_a_request() {
        let (shared, _dir) = shared_with_requester();
        shared.mark_request_pane_dead("sess-1");
        let err = shared
            .admit_session_request("sess-1", "claude", "opus", "need a hand", false, false)
            .expect_err("a pane that is not running cannot request a session");
        assert!(err.contains("is not running"), "{err}");
    }

    #[test]
    fn a_requester_that_left_main_cannot_have_its_request_approved() {
        // Status already refuses such a request. Approval did not, so the human
        // could lose all visibility of a request that remained launchable.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        shared.set_room("sess-1", "side");

        let claim = shared
            .claim_session_request(&request.request_id, None)
            .unwrap();
        assert!(!claim.launch_authorized);
        assert_eq!(claim.request.state, RequestState::Stale);
        assert!(
            claim.request.detail.as_deref().unwrap().contains("'side'"),
            "{:?}",
            claim.request.detail
        );
    }

    #[test]
    fn a_requester_that_left_main_and_came_back_cannot_either() {
        // The brain name reads `main` again, so comparing names alone sees no
        // change. Two context changes happened, which is exactly the reasoning
        // the project epoch already applies to an A-to-B-to-A return.
        let (shared, _dir) = shared_with_requester();
        let request = admit(&shared);
        shared.set_room("sess-1", "side");
        shared.set_room("sess-1", "main");
        assert_eq!(shared.room_for("sess-1"), "main");

        let claim = shared
            .claim_session_request(&request.request_id, None)
            .unwrap();
        assert!(!claim.launch_authorized);
        assert_eq!(claim.request.state, RequestState::Stale);
        assert!(
            claim
                .request
                .detail
                .as_deref()
                .unwrap()
                .contains("moved between brains"),
            "{:?}",
            claim.request.detail
        );
    }
}
