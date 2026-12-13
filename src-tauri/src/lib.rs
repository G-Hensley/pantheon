mod agy;
mod fleet;
// Pantheon — multi-session PTY engine.
//
// Each live agent runs on its own pseudo-terminal (ConPTY). Sessions are keyed
// by a client-supplied id so the frontend can address a pane (write/resize/kill)
// the moment it asks to spawn it, while the streaming command keeps running in
// the background. In later milestones this grows a TOML registry + git-worktree
// isolation; here it's the flat, working core.

pub mod headless;
mod mcp;
mod pane_input;
use pane_input::is_codex;
mod worktree;

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, Emitter, Manager, State};

/// One live PTY's non-reader handles (the reader is moved into its own thread).
struct SessionHandle {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    /// Present when this session runs isolated in its own git worktree.
    worktree: Option<worktree::Worktree>,
    /// When this session last produced output, on the `mono_ms` clock. Written by
    /// the reader thread, read by `submit_to` to tell when a target has finished
    /// absorbing a pasted prompt. See `SUBMIT_QUIET_MS`.
    last_output: Arc<AtomicU64>,
    /// The program this session launched, so `submit_to` can tell which CLI it is
    /// typing into. Only Codex gets bracketed-paste framing; see `pane_input::frame`.
    program: String,
    /// The resolved launch inputs retained for headless work in this pane's
    /// checkout and against this pane's MCP endpoint.
    launch: headless::LaunchSpec,
    /// This session's dedicated MCP listener. Present unless the endpoint failed
    /// and the session fell back to the shared one. Aborted on teardown; without
    /// this, one listener leaks per session for the life of the app.
    server: Option<mcp::SessionServer>,
}

#[derive(Clone)]
struct ActiveHeadless {
    pane_id: String,
    tree: Arc<dyn headless::ProcessTree>,
    cancellation: Arc<HeadlessCancellation>,
}

#[derive(Default)]
struct HeadlessCancellation {
    requested: AtomicBool,
    finished: Mutex<bool>,
    done: std::sync::Condvar,
}

impl HeadlessCancellation {
    fn wait(&self) {
        let mut finished = self.finished.lock().unwrap();
        while !*finished {
            finished = self.done.wait(finished).unwrap();
        }
    }

    fn complete(&self) {
        *self.finished.lock().unwrap() = true;
        self.done.notify_all();
    }
}

/// Process-monotonic millisecond clock, used to time the gap between a prompt
/// and the Enter that submits it.
///
/// Deliberately not `SystemTime`: that can step backwards (NTP correction, a DST
/// change), which would make a target's last-output timestamp look arbitrarily
/// far in the past. Quiet would then read as satisfied instantly and Enter would
/// fire early — precisely the failure this module exists to prevent.
static CLOCK: LazyLock<Instant> = LazyLock::new(Instant::now);

fn mono_ms() -> u64 {
    CLOCK.elapsed().as_millis() as u64
}

/// How long a target's output must be quiet before we accept that it has
/// finished receiving the prompt.
///
/// Sized against documented behaviour in the Codex TUI. Codex infers a paste
/// from keystroke burst timing, and suppresses Enter for 120 ms afterwards —
/// but it re-anchors that window on *every* buffered character, so the deadline
/// keeps moving for as long as bytes are still arriving. An Enter that lands
/// inside the window is absorbed into the composer as a newline, and the agent
/// never sees the task: no error, no timeout signal, just a pane sitting idle
/// with the instruction visible but unsent.
///
/// The previous fixed sleep measured from our own `write_all` returning, which
/// is the wrong anchor — that only means the bytes reached the PTY buffer, not
/// that the target consumed them. For a large payload ConPTY is still delivering
/// well after the call returns, so a 1946-character dispatch reliably lost its
/// Enter. Waiting for the target's *output* to stop instead measures the thing
/// that actually matters, and adapts to payload size and machine load for free.
/// 200 ms clears Codex's 120 ms window with room for delivery lag.
const SUBMIT_QUIET_MS: u64 = 200;

/// Never send Enter sooner than this after the write, however quiet the target
/// looks. A CLI that renders nothing in response to input is "quiet" the instant
/// we finish writing, which tells us nothing at all — this floor is what covers
/// that case. It is also the delay the previous implementation used, so short
/// prompts wait exactly as long as they did before and cannot regress.
///
/// This is the floor for a *small* payload; see `submit_floor_ms`, which raises
/// it in proportion to how much there is to deliver.
const SUBMIT_FLOOR_MS: u64 = 300;

/// Give up waiting for quiet and send Enter regardless. An agent that is already
/// mid-task streams output continuously and would never look quiet, so without a
/// ceiling its dispatch would wait forever. This bounds the wait instead.
///
/// Like the floor, this is the allowance for a small payload; `submit_ceiling_ms`
/// extends it by the same delivery estimate so a big paste is not cut off by a
/// bound that was only ever sized for a small one.
const SUBMIT_CEILING_MS: u64 = 4000;

/// Assumed worst-case rate at which a payload reaches the target, in bytes per
/// millisecond, used to size both bounds against the actual payload.
///
/// This is deliberately far below raw pipe throughput, because the quantity that
/// matters is not how fast ConPTY moves bytes but how fast the target *consumes*
/// them — a TUI that re-renders its composer on every chunk ingests far slower
/// than the pipe delivers. The value is anchored to the live repro: a 1946-byte
/// dispatch was still arriving after 300 ms, so the effective rate is below
/// 1946/300 ≈ 6.5 B/ms. Rounding down to 4 B/ms gives that payload a 486 ms
/// delivery allowance — comfortably past the point it was observed to fail —
/// and keeps the estimate conservative for slower machines.
const SUBMIT_BYTES_PER_MS: u64 = 4;

/// Ceiling on the payload-derived delivery allowance. Without it a pathologically
/// large prompt would scale its own timeout without limit; with it the total wait
/// can never exceed `SUBMIT_CEILING_MS + SUBMIT_DELIVERY_CAP_MS`.
const SUBMIT_DELIVERY_CAP_MS: u64 = 10_000;

/// How often to re-check for quiet while waiting.
const SUBMIT_POLL_MS: u64 = 20;

/// How long `payload_len` bytes could plausibly still be in flight to the target.
///
/// Both bounds are built from this, which is what ties the timing policy to the
/// thing that actually varies. The previous constants were fixed, so a 50-byte
/// prompt and a 50 KB one were given identical windows.
fn delivery_allowance_ms(payload_len: usize) -> u64 {
    ((payload_len as u64) / SUBMIT_BYTES_PER_MS).min(SUBMIT_DELIVERY_CAP_MS)
}

/// Earliest an Enter may be sent for a payload of `payload_len` bytes.
///
/// Raising the floor with payload size is what closes the noisy-pane hole. The
/// "has the target reacted" rule infers reaction from the output clock moving,
/// but a pane that was *already* streaming when the dispatch arrived satisfies
/// that instantly with output that has nothing to do with our paste; a lull in
/// that unrelated stream then reads as "done receiving". Holding until the
/// payload could plausibly have been delivered means such a lull can no longer
/// release an Enter into a paste that is still arriving.
fn submit_floor_ms(payload_len: usize) -> u64 {
    SUBMIT_FLOOR_MS.max(delivery_allowance_ms(payload_len))
}

/// Latest an Enter may be withheld for a payload of `payload_len` bytes.
///
/// Extending the ceiling by the same delivery estimate keeps the backstop from
/// expiring *during* delivery of a large paste, which would fire Enter into the
/// middle of it — the exact failure the ceiling is supposed to be a safe fallback
/// from. Adding the allowance to a base that already exceeds `SUBMIT_FLOOR_MS`
/// also keeps this strictly above `submit_floor_ms` for every input, so the
/// backstop can never preempt the floor.
fn submit_ceiling_ms(payload_len: usize) -> u64 {
    SUBMIT_CEILING_MS + delivery_allowance_ms(payload_len)
}

/// Whether `program` is the opencode CLI, normalised the same way as
/// `is_codex`: case-folded and stripped of a Windows `.exe` or `.cmd` suffix.
/// The free-model guard keys on this, so a differently spelled program name
/// must not slip past it.
fn is_opencode(program: &str) -> bool {
    let p = program.to_ascii_lowercase();
    p.trim_end_matches(".exe").trim_end_matches(".cmd") == "opencode"
}

/// The id part of an opencode model string: surrounding whitespace removed and
/// any `#variant` dropped.
///
/// opencode v2 reads `provider/model#variant`. What follows the `#` picks a
/// variant and is not part of the id. The guard's "no model" check and its paid
/// check both judge this one value, so they cannot come to disagree about
/// where an id ends.
fn opencode_model_id(model: &str) -> &str {
    model.trim().split('#').next().unwrap_or("").trim_end()
}

/// Whether a model id is a paid OpenRouter model that must be refused for opencode.
///
/// OpenRouter free-tier models have ids ending in `:free`, or exactly
/// `openrouter/free` / `openrouter/openrouter/free`. Anything else under
/// `openrouter/` is paid. Local providers (ollama, llama.cpp, lmstudio, etc.)
/// never match `openrouter/` and are therefore always allowed.
///
/// The id is trimmed first so a leading or trailing space — the kind of thing a
/// paste or a quoted shell argument leaves behind — cannot silently downgrade a
/// paid id to a free one. Empty model is allowed (the CLI picks its own default).
fn is_paid_openrouter_model(model: &str) -> bool {
    // Case-folded so a re-cased id ("OpenRouter/...") cannot slip past the
    // prefix check; OpenRouter resolves ids case-insensitively.
    //
    // The variant is dropped before judging (see `opencode_model_id`): a
    // `:free` after the `#` says nothing about what the model costs.
    let trimmed = opencode_model_id(model).to_ascii_lowercase();
    let trimmed = trimmed.as_str();
    if trimmed.is_empty() {
        return false;
    }
    if !trimmed.starts_with("openrouter/") {
        return false;
    }
    // Strip the leading "openrouter/" prefix, then check the remainder.
    let stripped = &trimmed["openrouter/".len()..];
    if stripped == "free" {
        return false;
    }
    // Accept "openrouter/free" (stripped == "free") and "openrouter/openrouter/free" (stripped == "openrouter/free")
    if stripped == "openrouter/free" {
        return false;
    }
    if stripped.ends_with(":free") {
        return false;
    }
    true
}

/// Whether `c` may appear in an opencode model id handed to the guard.
///
/// ASCII letters and digits, every punctuation mark `opencode models` printed
/// when this was written (`-./:_~`), the `#` that separates a variant, and the
/// `@` and `+` that version tags use. Anything else is refused rather than
/// guessed at: braces are opencode's placeholder syntax, and whitespace or
/// shell punctuation has no place in an id.
fn is_model_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-./:_~#@+".contains(c)
}

/// The free-model guard for an opencode launch. Returns the refusal message
/// when the launch must not proceed.
///
/// A missing model is refused, not waved through: with none pinned, opencode
/// falls back to its config's `model`, then to whatever model it used last, and
/// this guard cannot see either. Requiring an explicit id is what makes the paid
/// check cover every launch path rather than only the typed one. The judged id
/// is then pinned at launch: by `-m` for a headless run, and by the inline
/// config layer for a pane (see `opencode_model_pin`).
///
/// The id must also be the string opencode will act on. opencode expands
/// `{env:NAME}` and `{file:path}` inside config values, the inline pin
/// included, so a placeholder would be judged here and its expansion launched.
/// An id is therefore held to the characters real ids are made of (see
/// `is_model_id_char`), and a variant with no model before it is treated as no
/// model at all: opencode answers `#x` by choosing a model itself.
fn opencode_model_guard(model: Option<&str>) -> Result<(), String> {
    let model = model.map(str::trim).unwrap_or("");
    if opencode_model_id(model).is_empty() {
        return Err(
            "Refused: opencode needs an explicit model. Without one it falls back to its \
             config or its last-used model, which the free-model guard cannot check. Enter a \
             free OpenRouter id (openrouter/free, or one ending in ':free') or a local \
             provider's model in the launcher."
                .to_string(),
        );
    }
    if let Some(bad) = model.chars().find(|c| !is_model_id_char(*c)) {
        return Err(format!(
            "Refused: model '{model}' contains {bad:?}, which is not allowed in a model id. \
             opencode rewrites placeholders such as {{env:NAME}} in its config, so the \
             free-model guard only accepts ids made of letters, digits and - . _ : / ~ @ + #."
        ));
    }
    if is_paid_openrouter_model(model) {
        return Err(format!(
            "Refused: model '{model}' is a paid OpenRouter model. opencode will only launch \
             with openrouter/* models that end in ':free' or equal 'openrouter/free' (or \
             'openrouter/openrouter/free')."
        ));
    }
    Ok(())
}

/// How long `list_models` waits for `opencode models` before giving up on it.
/// Measured locally at ~2s for 379 ids, so 15s leaves ample room for a slower
/// machine or a cold model cache without leaving the launcher hung indefinitely
/// on a CLI that never returns.
const LIST_MODELS_TIMEOUT: Duration = Duration::from_secs(15);

/// Parse `opencode models` output (one id per line) and drop every id the
/// free-model guard would refuse, so the launcher only ever offers models that
/// can actually be picked. Pulled out of `list_models` so the parsing and
/// filtering is testable without spawning a process.
fn parse_and_filter_models(raw: &str) -> Vec<String> {
    let mut models: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| !is_paid_openrouter_model(line))
        .map(str::to_string)
        .collect();
    models.sort();
    models.dedup();
    models
}

/// Parse `codex debug models` output (one JSON object holding a `models`
/// array) and keep only the slugs the picker may offer: entries whose
/// `visibility` is exactly "list", ordered by ascending `priority`. An entry
/// with no `priority` sorts after every entry that has one; `sort_by_key` is
/// stable, so entries that tie (including two entries both missing priority)
/// keep the catalog's own order. Pulled out of `list_models` so the parsing
/// and filtering is testable without spawning a process, mirroring
/// `parse_and_filter_models` for opencode. Fields other than `slug`,
/// `visibility`, and `priority` (the catalog carries plenty, including long
/// prompt text) are ignored rather than rejected.
fn parse_and_filter_codex_models(raw: &str) -> Result<Vec<String>, String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        slug: String,
        visibility: String,
        #[serde(default)]
        priority: Option<u64>,
    }
    #[derive(serde::Deserialize)]
    struct Catalog {
        models: Vec<Entry>,
    }

    let catalog: Catalog = serde_json::from_str(raw)
        .map_err(|e| format!("failed to parse codex model catalog: {e}"))?;

    let mut listed: Vec<Entry> = catalog
        .models
        .into_iter()
        .filter(|m| m.visibility == "list")
        .collect();
    // (priority.is_none(), priority): entries carrying a priority sort before
    // those without one, and ascend by priority among themselves.
    listed.sort_by_key(|m| (m.priority.is_none(), m.priority));
    Ok(listed.into_iter().map(|m| m.slug).collect())
}

/// How often `run_with_timeout` polls for the child having exited.
const RUN_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Run `cmd` to completion, killing it if it has not exited within `timeout`.
/// Returns its exit status and captured stdout/stderr.
///
/// Reads stdout and stderr on their own threads rather than one after the
/// other: a child that fills one pipe while it is still blocked writing to
/// the other would otherwise deadlock the sequential read waiting on the
/// pipe that is not being drained.
///
/// The deadline is enforced by polling `try_wait` rather than by racing the
/// output reads, so it bounds the child's whole run, not just how long its
/// output takes to arrive. A child that closes both pipes early but keeps
/// running is exactly the case a read-only race would miss: the reads would
/// finish immediately, and a follow-up blocking `wait()` would then have no
/// deadline of its own and could hang forever.
fn run_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> Result<(std::process::ExitStatus, String, String), String> {
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn: {e}"))?;

    let mut stdout = child.stdout.take().expect("stdout was piped");
    let mut stderr = child.stderr.take().expect("stderr was piped");
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout.read_to_string(&mut buf);
        let _ = out_tx.send(buf);
    });
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr.read_to_string(&mut buf);
        let _ = err_tx.send(buf);
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(RUN_POLL_INTERVAL),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timed out after {}s", timeout.as_secs()));
            }
            Err(e) => return Err(format!("failed to wait on child: {e}")),
        }
    };

    // The child itself has exited, but a descendant it spawned (a
    // backgrounded shell job, for example) can inherit the pipe and keep its
    // write end open long after nothing more will ever arrive on it:
    // `read_to_string` then blocks for that descendant's remaining lifetime,
    // not the exited child's. Collecting through a channel with the *same*
    // deadline the exit wait above used, rather than an unbounded thread
    // join, is what keeps this call bounded by `timeout` no matter which
    // process is still holding a pipe open.
    let remaining = deadline.saturating_duration_since(Instant::now());
    let out = out_rx
        .recv_timeout(remaining)
        .map_err(|_| format!("timed out after {}s waiting for output", timeout.as_secs()))?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let err = err_rx
        .recv_timeout(remaining)
        .map_err(|_| format!("timed out after {}s waiting for output", timeout.as_secs()))?;
    Ok((status, out, err))
}

#[tauri::command(rename = "list_models")]
async fn list_launcher_models(program: String) -> Result<Vec<String>, String> {
    // Process startup, output collection and timeout polling are blocking.
    tauri::async_runtime::spawn_blocking(move || list_models(program))
        .await
        .map_err(|e| format!("failed to run model listing: {e}"))?
}

/// Run agy's model listing, given as `cmd` and named `shown` in any error,
/// and read the ids out of it. Split from `list_models` so the failures are
/// testable without an agy on the machine.
fn agy_models_from(cmd: Command, shown: &str) -> Result<Vec<String>, String> {
    let (status, out, err) =
        run_with_timeout(cmd, LIST_MODELS_TIMEOUT).map_err(|e| format!("'{shown}' {e}"))?;
    if !status.success() {
        return Err(format!("'{shown}' failed: {}", err.trim()));
    }
    Ok(agy::parse_models(&out))
}

/// List the models a CLI offers, for the launcher's model picker.
///
/// opencode, codex and agy each have a list command; every other program
/// returns an empty list so the frontend falls back to its static options
/// plus Custom. codex has no `models` subcommand, but `codex debug models`
/// prints its whole catalog as JSON, which `parse_and_filter_codex_models`
/// reduces to the listable slugs. `agy models` prints `id<TAB>label` lines,
/// read by `agy::parse_models`. The child is given `LIST_MODELS_TIMEOUT` to finish
/// and is killed if it overruns, so a hung child cannot hang the launcher
/// with it.
fn list_models(program: String) -> Result<Vec<String>, String> {
    if is_codex(&program) {
        let mut cmd = Command::new(&program);
        cmd.arg("debug").arg("models");
        let (status, out, err) = run_with_timeout(cmd, LIST_MODELS_TIMEOUT)
            .map_err(|e| format!("'{program} debug models' {e}"))?;
        if !status.success() {
            return Err(format!("'{program} debug models' failed: {}", err.trim()));
        }
        return parse_and_filter_codex_models(&out);
    }

    if agy::is_agy(&program) {
        let mut cmd = Command::new(&program);
        cmd.arg("models");
        return agy_models_from(cmd, &format!("{program} models"));
    }

    if !is_opencode(&program) {
        return Ok(Vec::new());
    }

    let mut cmd = Command::new(&program);
    cmd.arg("models");
    let (status, out, err) = run_with_timeout(cmd, LIST_MODELS_TIMEOUT)
        .map_err(|e| format!("'{program} models' {e}"))?;
    if !status.success() {
        return Err(format!("'{program} models' failed: {}", err.trim()));
    }
    Ok(parse_and_filter_models(&out))
}

/// One entry of the Claude Code model row: the alias the launcher passes to
/// `--model`, and the name of the model that alias currently resolves to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct ClaudeModel {
    alias: String,
    name: String,
}

/// Largest catalog cache file `list_claude_models` will read. The real file
/// is about 16 KiB; the cap only keeps a surprise from being read whole.
const CLAUDE_CATALOG_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Whether `alias` is safe to hand to `claude --model`. The value comes from a
/// file on disk, so it is held to the shape a model alias has: it cannot start
/// with `-` and be read as a flag, and it cannot carry whitespace or control
/// characters.
fn is_plain_model_alias(alias: &str) -> bool {
    let mut chars = alias.chars();
    let starts_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    starts_ok
        && alias.len() <= 64
        && chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

/// Reduce Claude Code's model catalog cache to the aliases the launcher
/// offers, each with the name of the model it resolves to today ("fable" ->
/// "Fable 5.2"). The launcher still passes the alias, so a pane always gets
/// the newest model of that family; the name is display only.
///
/// Aliases come out in the order their target models appear in the catalog,
/// which is the order Claude Code's own picker uses. An alias whose target is
/// not listed keeps the target id as its name and sorts last. Anything that
/// does not parse yields an empty list: the cache is another program's
/// internal file with no published format, so the launcher treats "cannot
/// read it" as "no names" and falls back to bare aliases.
fn parse_claude_model_catalog(raw: &str) -> Vec<ClaudeModel> {
    // Read as loose JSON rather than into fixed structs: this file is Claude
    // Code's own and can change shape, so an entry that does not fit is
    // skipped instead of costing every other alias its name.
    let Ok(file) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let config = &file["catalog"]["config"];
    // (id, name) of each listed model, in catalog order.
    let models: Vec<(&str, Option<&str>)> = config["models"]
        .as_array()
        .map(|models| {
            models
                .iter()
                .filter_map(|m| Some((m["id"].as_str()?, m["name"].as_str())))
                .collect()
        })
        .unwrap_or_default();
    // Position of each id's first listing, built once so that naming the
    // aliases is not a scan of the model list per alias.
    let mut position_of: HashMap<&str, usize> = HashMap::with_capacity(models.len());
    for (position, (id, _)) in models.iter().enumerate() {
        position_of.entry(id).or_insert(position);
    }
    let Some(targets) = config["provider_alias_targets"].as_object() else {
        return Vec::new();
    };
    let targets: std::collections::BTreeMap<&str, &serde_json::Value> =
        targets.iter().map(|(k, v)| (k.as_str(), v)).collect();

    // (position of the target in the catalog, alias, name). BTreeMap iteration
    // is already alias-sorted and the sort below is stable, so aliases that
    // tie (two unlisted targets) come out in alias order.
    let mut entries: Vec<(usize, ClaudeModel)> = targets
        .into_iter()
        .filter(|(alias, _)| is_plain_model_alias(alias))
        .filter_map(|(alias, target)| {
            let id = target["default"]
                .as_str()
                .filter(|id| !id.trim().is_empty())?;
            let found = position_of.get(id).copied();
            let name = found
                .and_then(|i| models[i].1)
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .unwrap_or(id);
            Some((
                found.unwrap_or(usize::MAX),
                ClaudeModel {
                    alias: alias.to_string(),
                    name: name.to_string(),
                },
            ))
        })
        .collect();
    entries.sort_by_key(|(position, _)| *position);
    entries.into_iter().map(|(_, model)| model).collect()
}

/// Claude Code's config directory: `CLAUDE_CONFIG_DIR` when set, otherwise
/// `.claude` under the user's home.
fn claude_config_dir() -> Option<PathBuf> {
    claude_config_dir_from(|name| std::env::var_os(name), cfg!(windows))
}

/// `claude_config_dir` over a given environment lookup. An empty value
/// counts as unset; the home variable is `USERPROFILE` on Windows and `HOME`
/// elsewhere.
fn claude_config_dir_from(
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
    windows: bool,
) -> Option<PathBuf> {
    let set = |name: &str| var(name).filter(|value| !value.is_empty());
    if let Some(dir) = set("CLAUDE_CONFIG_DIR") {
        return Some(PathBuf::from(dir));
    }
    set(if windows { "USERPROFILE" } else { "HOME" }).map(|h| PathBuf::from(h).join(".claude"))
}

/// The most recently written Claude Code CLI catalog cache in `dir`, if any.
/// Claude Code keeps one `<account>-cc.json` per signed-in account and
/// rewrites it whenever it refreshes its model list; `-ccd.json` and
/// `published-*.json` beside it belong to other surfaces and are skipped.
fn newest_claude_catalog(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with("-cc.json"))
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            if !meta.is_file() || meta.len() > CLAUDE_CATALOG_MAX_BYTES {
                return None;
            }
            Some((meta.modified().ok()?, entry.path()))
        })
        // Path breaks a tie in write time, so the choice never depends on
        // the order the directory happens to list its entries in.
        .max()
        .map(|(_, path)| path)
}

/// The Claude Code aliases the launcher offers and what each resolves to,
/// read from the newest catalog cache under `config_dir`.
fn claude_models_in(config_dir: &Path) -> Vec<ClaudeModel> {
    newest_claude_catalog(&config_dir.join("cache").join("model-catalog"))
        .and_then(|path| {
            // The size was checked when the file was chosen; `take` holds the
            // read to the same bound if it has grown since.
            let mut raw = String::new();
            std::fs::File::open(path)
                .ok()?
                .take(CLAUDE_CATALOG_MAX_BYTES)
                .read_to_string(&mut raw)
                .ok()?;
            Some(raw)
        })
        .map(|raw| parse_claude_model_catalog(&raw))
        .unwrap_or_default()
}

/// The switches that move Claude Code off Anthropic's own API, as named in
/// Claude Code 2.1. Matched by name, not by the `CLAUDE_CODE_USE_` prefix:
/// that prefix also carries unrelated switches (`..._POWERSHELL_TOOL`).
const CLAUDE_PROVIDER_SWITCHES: &[&str] = &[
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
];

/// Whether the environment points Claude Code at something other than
/// Anthropic's own API: one of `CLAUDE_PROVIDER_SWITCHES` turned on, or a
/// custom `ANTHROPIC_BASE_URL`. The catalog gives a different target per
/// provider for some aliases ("opus" is an older model on a gateway), and
/// only the default target is read here, so under another provider the names
/// could be wrong. A wrong version is worse than none. A provider chosen in
/// Claude Code's own settings file, or by a switch added after this list, is
/// not visible here.
fn claude_uses_another_provider<K, V>(env: impl IntoIterator<Item = (K, V)>) -> bool
where
    K: AsRef<std::ffi::OsStr>,
    V: AsRef<std::ffi::OsStr>,
{
    env.into_iter().any(|(key, value)| {
        let key = key.as_ref().to_string_lossy();
        let value = value.as_ref().to_string_lossy();
        let value = value.trim();
        if key == "ANTHROPIC_BASE_URL" {
            return !value.is_empty();
        }
        CLAUDE_PROVIDER_SWITCHES.contains(&key.as_ref())
            && !matches!(
                value.to_ascii_lowercase().as_str(),
                "" | "0" | "false" | "no" | "off"
            )
    })
}

/// The Claude Code model row for the launcher. `claude` has no command that
/// lists models, so this reads the catalog Claude Code itself caches on disk.
/// Read only, and never an error: with no cache (Claude Code not yet run on
/// this machine), an unreadable one, or an environment that selects another
/// provider (see `claude_uses_another_provider`) the list is empty and the
/// launcher shows its built-in aliases without versions.
#[tauri::command]
async fn list_claude_models() -> Vec<ClaudeModel> {
    tauri::async_runtime::spawn_blocking(|| {
        if claude_uses_another_provider(std::env::vars_os()) {
            return Vec::new();
        }
        claude_config_dir()
            .map(|dir| claude_models_in(&dir))
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default()
}

/// Whether the Enter that submits a prompt can be sent yet.
///
/// Split out from the waiting loop so the policy is testable without a live PTY.
///
/// `baseline` is the target's output clock sampled *before* the prompt was
/// written, and comparing against it is what makes this correct. The previous
/// version asked only "has output been quiet for a while", which a target that
/// stays silent while it buffers a paste satisfies trivially — its last output
/// predates the write, so the gap is already enormous and Enter fires the moment
/// the floor elapses. That is exactly the original bug wearing a new hat, and it
/// is what a large dispatch to Codex hit: it echoes nothing until its burst
/// flushes, so "quiet" meant "has not started yet" rather than "has finished".
///
/// Silence before the target has produced anything therefore counts as still
/// receiving. Only once it has actually said something does going quiet mean it
/// is done, and the ceiling still bounds the wait if it never speaks at all.
///
/// `payload_len` is the size of what was written, in bytes, and scales both
/// bounds — see `submit_floor_ms` and `submit_ceiling_ms`. Reacting to output
/// alone is not sufficient when the target was already talking before we wrote,
/// so the floor carries the part of the decision that output cannot.
fn ready_to_submit(
    now: u64,
    started: u64,
    last_output: u64,
    baseline: u64,
    payload_len: usize,
) -> bool {
    let waited = now.saturating_sub(started);
    // Checked first so a silent target is always released eventually.
    if waited >= submit_ceiling_ms(payload_len) {
        return true;
    }
    if waited < submit_floor_ms(payload_len) {
        return false;
    }
    if last_output == baseline {
        return false;
    }
    now.saturating_sub(last_output) >= SUBMIT_QUIET_MS
}

#[derive(Default)]
pub struct SessionManager {
    sessions: Mutex<HashMap<String, SessionHandle>>,
    headless: Mutex<HashMap<String, ActiveHeadless>>,
    /// Only the first window-close request starts graceful cleanup. Later close
    /// events wait for that cleanup's exit callback instead of starting an empty
    /// second pass that could exit the app before the first pass kills its trees.
    shutting_down: AtomicBool,
    /// Serialize ConPTY openpty+spawn: concurrent spawns can stall a PTY pipe on
    /// Windows, so only one session is created at a time.
    spawn_lock: Mutex<()>,
    /// The one lifecycle gate, ordering every change to the world a session
    /// request captured against the moment that request commits to a launch.
    ///
    /// It lives here rather than on `mcp::Shared` because both sides of that
    /// ordering have to reach it and only one of them owns the other: `Shared`
    /// holds an `Arc<SessionManager>`, never the reverse. `Shared::gate`
    /// borrows this, so there is one boundary rather than two that agree by
    /// convention. Writers are the world changes (`set_selected_project`,
    /// `try_set_room`, `set_conductor`, `set_halted`, `note_session`) plus the
    /// two observed session removals below; the reader is the claim, which
    /// holds it across its coherent capture and its commit transition.
    ///
    /// Lock order, and the whole of it: `lifecycle` is taken before `sessions`,
    /// before `requests`, and before every other state lock. Nothing takes it
    /// while holding any of them. `admit_request_pane_dispatch` releasing
    /// `request_panes` before touching the engine is the same rule seen from
    /// the other end.
    pub(crate) lifecycle: RwLock<()>,
    /// Which panes a test says are running.
    ///
    /// Here rather than on `mcp::Shared` so that `kill` below removes from the
    /// same table a claim reads, under the same gate, in the same order. A
    /// table the tests could edit without passing through this removal would
    /// prove the ordering of a code path that does not exist.
    #[cfg(test)]
    pub(crate) test_live_panes: Mutex<std::collections::HashSet<String>>,
    // Per-engine observation seam: exercise long quiet periods without sleeping
    // or changing the global monotonic clock used by concurrent tests.
    #[cfg(test)]
    pub(crate) test_output_ages: Mutex<HashMap<String, u64>>,
}

fn report_worktree_cleanup(worktree: &worktree::Worktree) {
    match worktree::remove(worktree) {
        Ok(worktree::RemoveOutcome::RefusedDirty) => eprintln!(
            "[pantheon] preserved dirty worktree at {}",
            worktree.path.display()
        ),
        Ok(_) => {}
        Err(error) => eprintln!(
            "[pantheon] worktree cleanup failed for {}: {error}",
            worktree.path.display()
        ),
    }
}

/// Release everything a live session owns. Shared by explicit kill and by the
/// natural-exit path so the two cannot drift apart — they previously cleaned up
/// slightly different sets of resources.
fn release_session(session_id: &str, handle: SessionHandle) {
    if let Some(server) = handle.server {
        server.shutdown();
    }
    if let Some(worktree) = &handle.worktree {
        report_worktree_cleanup(worktree);
    }
    let _ = std::fs::remove_dir_all(session_config_dir(session_id));
}

/// Owns what a spawn creates before a `SessionHandle` exists to own it: the
/// worktree, the per-session config dir, and the dedicated MCP listener.
/// `spawn_session` can still return early after those are in place (opening the
/// PTY or spawning the child can fail), and dropping this guard tears them back
/// down. Without it a failed spawn strands a worktree, a branch, a config
/// directory, and a live loopback listener with no session attached to any of it.
///
/// Disarmed by `into_session` at the moment the `SessionHandle` takes over.
struct SpawnRollback {
    session_id: String,
    worktree: Option<worktree::Worktree>,
    server: Option<mcp::SessionServer>,
    armed: bool,
}

impl SpawnRollback {
    fn new(session_id: String) -> Self {
        Self {
            session_id,
            worktree: None,
            server: None,
            armed: true,
        }
    }

    /// Hand the resources to the session that now owns them, cancelling cleanup.
    fn into_session(mut self) -> (Option<worktree::Worktree>, Option<mcp::SessionServer>) {
        self.armed = false;
        (self.worktree.take(), self.server.take())
    }
}

impl Drop for SpawnRollback {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        eprintln!(
            "[pantheon] spawn failed for {}, rolling back",
            self.session_id
        );
        if let Some(server) = self.server.take() {
            server.shutdown();
        }
        if let Some(worktree) = &self.worktree {
            report_worktree_cleanup(worktree);
        }
        let _ = std::fs::remove_dir_all(session_config_dir(&self.session_id));
    }
}

impl SessionManager {
    fn kill(&self, id: &str) {
        // Removing the handle is what makes this pane stop counting as live, so
        // it is a change to the world a pending request captured and it is
        // ordered like every other one. A claim reads liveness and commits
        // under the same gate, so an explicit close lands either entirely
        // before that read or entirely after the request has committed, and
        // never in between where the claim would authorize a launch for a pane
        // the user had already closed.
        //
        // Scoped to the map removal alone. The kill, the headless cleanup and
        // the worktree teardown below are slow and must not run under a gate
        // every claim needs.
        let handle = {
            let _gate = self.lifecycle.write().unwrap();
            #[cfg(test)]
            self.test_live_panes.lock().unwrap().remove(id);
            self.sessions.lock().unwrap().remove(id)
        };
        let cleanup = self.kill_headless_for_pane(id);
        if let Some(mut h) = handle {
            let _ = h.child.kill();
            release_after_headless(id.to_string(), h, cleanup);
        }
    }

    /// Type text into a session's terminal. This is how the conductor dispatches
    /// work: the task lands visibly in the target agent's pane.
    pub fn write_to(&self, id: &str, data: &str) -> bool {
        let mut map = self.sessions.lock().unwrap();
        if let Some(h) = map.get_mut(id) {
            if h.writer.write_all(data.as_bytes()).is_ok() {
                let _ = h.writer.flush();
                return true;
            }
        }
        false
    }

    /// Current target capability, never inferred from a task's original target.
    pub fn prompt_limit(&self, id: &str) -> usize {
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|h| pane_input::max_prompt_bytes(&h.program))
            .unwrap_or(pane_input::LEGACY_MAX_BYTES)
    }

    /// Submit a prompt to a terminal UI as typing followed by a distinct Enter
    /// keypress. Codex and Claude Code deliberately distinguish pasted text
    /// containing a carriage return from an interactive Enter event; writing
    /// both in one PTY operation can leave the prompt sitting in the editor.
    ///
    /// The prompt is written synchronously, so an unreachable session is still
    /// reported to the caller. The Enter is not: it waits for the target to stop
    /// producing output (see `SUBMIT_QUIET_MS`) on a thread of its own, because
    /// that wait is open-ended and dispatch is specifically documented to return
    /// immediately so a conductor can fan work out. Blocking here would serialize
    /// a fan-out into one round trip per target, which is the property dispatch
    /// exists to provide.
    ///
    /// A `true` return therefore means "delivered to the terminal", not "already
    /// submitted".
    pub fn submit_to(self: &Arc<Self>, id: &str, prompt: &str) -> bool {
        // Resolve the program, clock and final size guard under the same lock
        // as the write. A queued/retargeted task cannot borrow another host's
        // larger allowance. The probe uses this exact write/framing helper.
        let (clock, baseline, payload_len) = {
            let mut sessions = self.sessions.lock().unwrap();
            let Some(h) = sessions.get_mut(id) else {
                return false;
            };
            let baseline = h.last_output.load(Ordering::Relaxed);
            let Ok(payload_len) = pane_input::write_prompt(h.writer.as_mut(), &h.program, prompt)
            else {
                return false;
            };
            (h.last_output.clone(), baseline, payload_len)
        };

        let engine = self.clone();
        let id = id.to_string();
        thread::spawn(move || {
            let started = mono_ms();
            while !ready_to_submit(
                mono_ms(),
                started,
                clock.load(Ordering::Relaxed),
                baseline,
                payload_len,
            ) {
                thread::sleep(Duration::from_millis(SUBMIT_POLL_MS));
            }
            engine.write_to(&id, "\r");
        });
        true
    }

    /// Ids of every session the manager still holds.
    ///
    /// Membership is not liveness. A session leaves this map when its reader
    /// loop sees the PTY close, and on Windows that can lag the agent process
    /// exiting, so an id here may name a pane whose child is already gone. Ask
    /// `liveness` when the answer has to be true rather than merely current.
    pub fn ids(&self) -> Vec<String> {
        self.sessions.lock().unwrap().keys().cloned().collect()
    }

    /// Every held session paired with whether its child process is still
    /// running.
    ///
    /// This exists because presence in the map was the only signal the MCP
    /// server had, and presence answers the wrong question. A conductor asking
    /// "who can take this work" was told about panes whose agent had already
    /// died, dispatched into them, and then waited on a result that could never
    /// arrive.
    ///
    /// `try_wait` reaps without blocking: `Ok(Some(_))` means the child has
    /// exited, `Ok(None)` means it is still running. A probe that errors is
    /// reported as alive on purpose. Declaring a pane dead is what abandons its
    /// task, and doing that on the strength of a failed syscall would throw away
    /// work that is still being done. Being slow to notice a death costs a wait;
    /// being wrong about one costs the result.
    pub fn liveness(&self) -> Vec<(String, bool)> {
        let mut map = self.sessions.lock().unwrap();
        map.iter_mut()
            .map(|(id, handle)| {
                let alive = !matches!(handle.child.try_wait(), Ok(Some(_)));
                (id.clone(), alive)
            })
            .collect()
    }

    /// The program a live session launched, if it's still live — lets a
    /// caller (here, `human_dispatch`) tell an agent CLI target from a plain
    /// shell without going through the MCP-side session list, which may not
    /// have an entry yet if the session's dedicated endpoint failed to bind
    /// (see the fallback path in `spawn_session`).
    pub fn program_of(&self, id: &str) -> Option<String> {
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|h| h.program.clone())
    }

    /// The launch inputs for a live session, if it is still held.
    pub fn launch_of(&self, id: &str) -> Option<headless::LaunchSpec> {
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|handle| handle.launch.clone())
    }

    /// Run one Claude print-mode child with the live pane's cwd, model, MCP
    /// endpoint, and identity. Dispatch lifecycle and quiet-gate policy remain
    /// with the caller.
    pub fn run_headless(
        &self,
        id: &str,
        brief: &str,
        budget_usd: f64,
        timeout: Duration,
    ) -> Result<headless::HeadlessOutcome, headless::HeadlessError> {
        self.run_headless_registered(id, brief, budget_usd, timeout, |_| {})
    }

    /// How long since this session last produced output, if it is live.
    ///
    /// Not headless-specific despite where it started: `last_output` is kept
    /// for every session, and the startup admission check for a
    /// request-created interactive pane needs exactly this number.
    pub(crate) fn output_age_ms(&self, id: &str) -> Option<u64> {
        #[cfg(test)]
        if let Some(age) = self.test_output_ages.lock().unwrap().get(id).copied() {
            return Some(age);
        }
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|h| mono_ms().saturating_sub(h.last_output.load(Ordering::Acquire)))
    }

    pub(crate) fn headless_activity_age_ms(&self, id: &str) -> Option<u64> {
        self.output_age_ms(id)
    }

    pub(crate) fn run_headless_registered(
        &self,
        id: &str,
        brief: &str,
        budget_usd: f64,
        timeout: Duration,
        registered: impl FnOnce(&str),
    ) -> Result<headless::HeadlessOutcome, headless::HeadlessError> {
        let (child, cli_session, cancellation) = {
            // Hold the session map through registration so pane close cannot
            // remove the worktree between lookup and child tracking.
            let sessions = self.sessions.lock().unwrap();
            let launch = sessions
                .get(id)
                .map(|handle| handle.launch.clone())
                .ok_or_else(|| headless::HeadlessError::SessionNotFound(id.to_string()))?;
            let child = headless::HeadlessChild::spawn(id, &launch, brief, budget_usd)?;
            let cli_session = child.cli_session().to_string();
            let cancellation = Arc::new(HeadlessCancellation::default());
            self.headless.lock().unwrap().insert(
                cli_session.clone(),
                ActiveHeadless {
                    pane_id: id.to_string(),
                    tree: child.process_tree(),
                    cancellation: cancellation.clone(),
                },
            );
            (child, cli_session, cancellation)
        };
        registered(&cli_session);
        let result = child.wait(timeout);
        // Decide exit versus cancellation under the registry lock: cancellation
        // marks its latch under the same lock. Retain cancelled entries until
        // cleanup completes so a concurrent pane close also waits before
        // removing its worktree and endpoint.
        let cancelled = {
            let mut active = self.headless.lock().unwrap();
            let cancelled = cancellation.requested.load(Ordering::Acquire);
            if !cancelled {
                active.remove(&cli_session);
            }
            cancelled
        };
        if cancelled {
            cancellation.wait();
            self.headless.lock().unwrap().remove(&cli_session);
        }
        if cancelled || self.shutting_down.load(Ordering::Acquire) {
            return cancelled_headless_result(result);
        }
        result
    }

    pub(crate) fn kill_headless_for_pane(&self, pane_id: &str) -> Option<thread::JoinHandle<()>> {
        let children = {
            let active = self.headless.lock().unwrap();
            active
                .values()
                .filter(|child| child.pane_id == pane_id)
                .map(|child| {
                    let newly_cancelled =
                        !child.cancellation.requested.swap(true, Ordering::AcqRel);
                    (child.clone(), newly_cancelled)
                })
                .collect::<Vec<_>>()
        };
        if children.is_empty() {
            return None;
        }
        for (child, newly_cancelled) in &children {
            if *newly_cancelled {
                let _ = child.tree.terminate();
            }
        }
        Some(thread::spawn(move || {
            if children.iter().any(|(_, newly_cancelled)| *newly_cancelled) {
                thread::sleep(headless::HEADLESS_TERMINATION_GRACE);
                for (child, newly_cancelled) in &children {
                    if *newly_cancelled {
                        let _ = child.tree.kill();
                        child.cancellation.complete();
                    }
                }
            }
            for (child, _) in children {
                child.cancellation.wait();
            }
        }))
    }

    /// Start graceful cleanup away from the event-loop thread. Returns the one
    /// cleanup thread to the caller so it can exit the app only after the final
    /// kill pass finishes. A repeated close request returns `None`; the first
    /// request's thread and exit callback remain authoritative.
    fn kill_all(&self) -> Option<thread::JoinHandle<()>> {
        if self.shutting_down.swap(true, Ordering::AcqRel) {
            return None;
        }
        let mut handles = self.sessions.lock().unwrap().drain().collect::<Vec<_>>();
        let trees = self
            .headless
            .lock()
            .unwrap()
            .values()
            .map(|child| child.tree.clone())
            .collect::<Vec<_>>();
        // These calls are non-blocking syscalls. Send both kinds of child their
        // first shutdown signal before returning, so even an unusually prompt OS
        // exit does not depend on the cleanup thread having been scheduled yet.
        for tree in &trees {
            let _ = tree.terminate();
        }
        for (_, handle) in &mut handles {
            let _ = handle.child.kill();
        }
        Some(thread::spawn(move || {
            thread::sleep(headless::HEADLESS_CLOSE_GRACE);
            for tree in trees {
                let _ = tree.kill();
            }
            kill_session_handles(handles);
        }))
    }

    /// App exit cannot wait for a grace period: kill every retained process tree
    /// immediately. The Windows Job Object's kill-on-close setting remains the
    /// final backstop if the process exits before this callback completes.
    fn kill_all_immediate(&self) {
        self.shutting_down.store(true, Ordering::Release);
        let handles = self.sessions.lock().unwrap().drain().collect::<Vec<_>>();
        let trees = self
            .headless
            .lock()
            .unwrap()
            .drain()
            .map(|(_, child)| child.tree)
            .collect::<Vec<_>>();
        for tree in trees {
            let _ = tree.kill();
        }
        kill_session_handles(handles);
    }
}

fn kill_session_handles(handles: Vec<(String, SessionHandle)>) {
    for (id, mut handle) in handles {
        let _ = handle.child.kill();
        release_session(&id, handle);
    }
}

fn cancelled_headless_result(
    result: Result<headless::HeadlessOutcome, headless::HeadlessError>,
) -> Result<headless::HeadlessOutcome, headless::HeadlessError> {
    let (exit_code, usage) = match result {
        Ok(o) => (o.exit_code, o.usage.map(Box::new)),
        Err(headless::HeadlessError::Exited {
            exit_code, usage, ..
        }) => (exit_code, usage),
        Err(headless::HeadlessError::InvalidJson { exit_code, .. }) => (exit_code, None),
        _ => (None, None),
    };
    Err(headless::HeadlessError::Cancelled { exit_code, usage })
}

// A pane's worktree and endpoint outlive the child termination grace. Cleanup
// is off the event-loop thread, but never races the child still using them.
fn release_after_headless(
    id: String,
    handle: SessionHandle,
    cleanup: Option<thread::JoinHandle<()>>,
) {
    if let Some(cleanup) = cleanup {
        thread::spawn(move || {
            let _ = cleanup.join();
            release_session(&id, handle);
        });
    } else {
        release_session(&id, handle);
    }
}

/// Decide how to launch `program` (see the M1 note). On Windows real shells
/// launch directly, and everything else (claude/codex/opencode `.cmd` shims) is
/// routed through `cmd.exe /c <bare-name>` so PATH — not our quoting — resolves
/// it. On Unix there are no shims: the agent CLIs are real executables that
/// `execvp` resolves on PATH, so everything launches directly and a wrapper
/// would only add a shell to misquote through.
fn build_command(
    program: &str,
    args: &[String],
    cwd: &Path,
    extra_env: &[(String, String)],
) -> CommandBuilder {
    let is_native_shell = matches!(
        program.to_ascii_lowercase().trim_end_matches(".exe"),
        "powershell" | "pwsh" | "cmd" | "bash" | "sh" | "zsh" | "fish" | "wsl"
    );

    let mut cmd = if is_native_shell || !cfg!(windows) {
        let mut c = CommandBuilder::new(program);
        for a in args {
            c.arg(a);
        }
        c
    } else {
        let mut c = CommandBuilder::new("cmd.exe");
        c.arg("/c");
        c.arg(program);
        for a in args {
            c.arg(a);
        }
        c
    };

    // Launch in the session's directory — the project repo, or its own worktree
    // when isolated. This also decides which git root the agent resolves to,
    // which is what Claude keys its local-scope MCP registration by.
    cmd.cwd(cwd);

    for (k, v) in std::env::vars() {
        cmd.env(k, v);
    }

    // Pantheon is the terminal emulator here, so Pantheon declares the terminal
    // type. portable-pty sets none of its own, and the inherited value is
    // whatever launched the app: nothing at all from the desktop entry (which
    // runs `bash -lc`, a non-interactive shell that never sets TERM), or the
    // host terminal's own type when launched from a shell. Both are wrong.
    //
    // An absent TERM is the damaging case. A CLI on a PTY sees isTTY, then
    // reads TERM to decide how much color it may emit, and with TERM unset the
    // answer is none: Claude Code renders entirely in the default foreground,
    // its status icon included. `xterm-256color` plus COLORTERM is what
    // xterm.js actually implements, so it is what the pane advertises.
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");

    // Applied after the inherited environment so per-session wiring wins.
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd
}

/// Root for everything Pantheon stores per machine: worktrees, per-session agent
/// config, and the fallback context dir.
///
/// Keyed by bundle identifier rather than product name on purpose. A per-user
/// install puts the app itself in `%LOCALAPPDATA%\Pantheon`, and Windows paths are
/// case-insensitive — so a plain "pantheon" here would mix runtime data in with
/// the installed binaries, and an uninstall could take an agent's worktree with it.
/// The identifier is kept on Unix too, so a repo cloned on both platforms keeps
/// one layout rather than two that drift.
pub fn app_data_dir() -> PathBuf {
    let root = if cfg!(windows) {
        std::env::var("LOCALAPPDATA").ok()
    } else {
        std::env::var("XDG_DATA_HOME")
            .ok()
            .filter(|p| !p.is_empty())
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .filter(|h| !h.is_empty())
                    .map(|h| format!("{h}/.local/share"))
            })
    };
    let root = root
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| std::env::temp_dir().to_string_lossy().to_string());
    compatible_app_data_dir(PathBuf::from(root))
}

/// Keep the pre-rename machine directory when it exists. Worktree registrations
/// and saved pane records contain absolute paths beneath this root, so moving it
/// would make preserved work unreachable even if every byte moved successfully.
fn compatible_app_data_dir(root: PathBuf) -> PathBuf {
    let current = root.join("com.gavinhensley.pantheon");
    let legacy = root.join("com.gavinhensley.mosaic");
    if legacy.exists() {
        if current.exists() {
            eprintln!(
                "[pantheon] both {} and {} exist; using the legacy directory to preserve worktree paths",
                legacy.display(),
                current.display()
            );
        }
        legacy
    } else {
        current
    }
}

/// Move a pre-rename project context directory when possible, and keep using
/// the legacy path when the filesystem will not permit the move. If both
/// identities exist, prefer the legacy one so existing decisions never silently
/// disappear: preserved sessions and context matter more than making the new
/// path appear immediately.
fn migrate_legacy_dir(current: PathBuf, legacy: PathBuf) -> PathBuf {
    if !legacy.exists() {
        return current;
    }
    if current.exists() {
        eprintln!(
            "[pantheon] both {} and {} exist; using the legacy directory so existing context stays visible",
            legacy.display(),
            current.display()
        );
        return legacy;
    }

    if let Some(parent) = current.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::rename(&legacy, &current) {
        Ok(()) => current,
        Err(error) => {
            eprintln!(
                "[pantheon] could not migrate {} to {}: {error}; using the legacy path",
                legacy.display(),
                current.display()
            );
            legacy
        }
    }
}

/// Per-session scratch dir for the config files we hand an agent CLI at launch.
fn session_config_dir(session_id: &str) -> PathBuf {
    app_data_dir().join("sessions").join(session_id)
}

/// Whether a session's program is an agent CLI that gets wired to the shared
/// brain. Kept in step with the match in `agent_mcp_wiring`.
///
/// A Shell pane can be promoted to conductor like any other, but it has no MCP
/// connection and so can never dispatch. Typing a briefing into it would just
/// hand PowerShell a paragraph of prose to run.
pub fn is_agent_cli(program: &str) -> bool {
    let p = program.to_ascii_lowercase();
    let p = p.trim_end_matches(".exe").trim_end_matches(".cmd");
    matches!(p, "claude" | "codex" | "opencode" | "agy")
}

/// Trim and validate the `human_dispatch` inputs, so the rule is the same
/// whether the emptiness comes from the UI or a caller invoking the command
/// directly. Pure and separate from the Tauri command so it's testable
/// without constructing app state.
fn validate_human_dispatch(target: &str, task: &str) -> Result<(String, String), String> {
    let target = target.trim();
    let task = task.trim();
    if target.is_empty() {
        return Err("target is required.".to_string());
    }
    if task.is_empty() {
        return Err("task text is required.".to_string());
    }
    Ok((target.to_string(), task.to_string()))
}

/// Point ONE agent CLI at ONE dedicated MCP endpoint, entirely through launch
/// arguments and environment — we never touch the user's global config.
///
/// That matters twice over. It keeps identity honest (a session's port is only
/// ever registered to that session, so Pantheon knows the caller from the
/// connection alone), and it leaves no stale `pantheon` server behind pointing at
/// a random port that died with the app.
///
/// Config is written to a file rather than passed inline because these commands
/// are routed through `cmd.exe /c` — a JSON blob on that command line would be
/// at the mercy of Windows quoting.
///
/// Returns `(extra_args, extra_env)` to fold into the launch.
/// Env var carrying the bearer token to Codex. Codex takes the NAME of the
/// variable in its config, not the value, which is what we want: the secret
/// travels in the environment while only its label appears in `-c` on the
/// command line. Command lines are readable by any local process; environments
/// are not, and putting the token in an argument would hand it to exactly the
/// observer the token exists to stop.
const CODEX_TOKEN_ENV: &str = "PANTHEON_MCP_TOKEN";

/// The approval mode a Codex session is started with for the tools of the
/// `pantheon` server, passed as a `-c` override and so never written to the
/// owner's `config.toml`.
///
/// Codex 0.172.0 and 0.177.3 reject any value here but `auto`, `prompt`,
/// `writes` and `approve`, and the documentation pages read for this change
/// define only `writes`. What `approve` does was therefore
/// observed, on 2026-12-13 with Codex 0.177.3 in `codex exec` against a
/// one-tool test server whose tool, like Pantheon's, carries no read-only
/// marking: with the key absent or set to `prompt` the call was cancelled
/// for want of an approval; with `approve` it ran; and with `approve` on one
/// server, a second server's tool was still cancelled. `codex mcp get` shows
/// the same override accepted by 0.172.0. An interactive pane has not been
/// watched with it.
///
/// The override is keyed by server name. If the owner's own Codex config also
/// defines a server called `pantheon`, this mode applies to that entry merged
/// with Pantheon's endpoint; that case is untested.
const CODEX_PANTHEON_TOOLS_APPROVAL: &str = "approve";

/// Write a token-bearing session config. Unix permissions are forced to 0600.
/// Windows still uses the containing directory's default ACL; explicit ACL
/// hardening is pending operator policy and is not implemented here.
fn write_private_file(path: &Path, body: &str) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(body.as_bytes())
}

/// The inline opencode config that keeps a session on the model the free-model
/// guard judged, as the `OPENCODE_CONFIG_CONTENT` pair, or `None` without a model.
///
/// opencode v2 dropped the top-level `-m`, so a pane's model has to arrive as
/// config, and v2 layers config. Measured on v2.3.0:
///
/// - A project's own `opencode.json` loads after `OPENCODE_CONFIG` and replaces
///   its `model`. The inline layer loads last, after the project's.
/// - An agent-level model beats a top-level `model` from every layer, and so
///   does a custom default agent that carries one.
///
/// Pinning the model, the default agent and both visible built-in primary
/// agents in the inline layer held against all of those, which is what `-m`
/// did for a pane and still does for `opencode run`. Setting the variable also
/// replaces one inherited from the shell that started Pantheon.
///
/// What it does not reach: a custom agent the user switches to by hand, a
/// subagent or hidden agent given its own model, and `small_model`. Nor does it
/// decide where an id is routed: a config layer can redefine a provider's
/// endpoint, so the guard judges an id and not the service behind it. `-m`
/// never reached any of those either.
///
/// A headless run receives the same variable beside its `-m`, so a project's
/// own default agent is set aside there too. The value holds no secret,
/// because an environment variable is readable more widely than the 0600
/// session file.
fn opencode_model_pin(model: Option<&str>) -> Option<(String, String)> {
    let model = model.map(str::trim).filter(|m| !m.is_empty())?;
    let pin = serde_json::json!({
        "model": model,
        "default_agent": "build",
        "agents": {"build": {"model": model}, "plan": {"model": model}},
    });
    Some(("OPENCODE_CONFIG_CONTENT".to_string(), pin.to_string()))
}

fn agent_mcp_wiring(
    program: &str,
    session_id: &str,
    url: &str,
    token: Option<&str>,
    // Only opencode reads this: v2 has no launch flag for a pane's model, so
    // it travels in the inline config layer. The other CLIs take a flag.
    model: Option<&str>,
) -> (Vec<String>, Vec<(String, String)>) {
    let prog = program.to_ascii_lowercase();
    let prog = prog.trim_end_matches(".exe").trim_end_matches(".cmd");
    let dir = session_config_dir(session_id);
    let _ = std::fs::create_dir_all(&dir);

    match prog {
        // Additive on purpose: `--strict-mcp-config` would suppress every other
        // MCP server the user has configured, so a Pantheon pane would silently
        // lose the rest of their toolkit.
        //
        // `--mcp-config` is VARIADIC — it keeps eating following arguments as
        // further config paths. These are appended last for that reason. Any
        // argument added after this one would be swallowed as a config file.
        "claude" => {
            let path = dir.join("claude-mcp.json");
            let headers = match token {
                Some(t) => format!(r#","headers":{{"Authorization":"Bearer {t}"}}"#),
                None => String::new(),
            };
            let body = format!(
                r#"{{"mcpServers":{{"pantheon":{{"type":"http","url":"{url}"{headers}}}}}}}"#
            );
            match write_private_file(&path, &body) {
                Ok(_) => (
                    vec![
                        "--mcp-config".to_string(),
                        path.to_string_lossy().to_string(),
                    ],
                    vec![],
                ),
                Err(e) => {
                    eprintln!("[pantheon] claude mcp config write failed: {e}");
                    (vec![], vec![])
                }
            }
        }
        // A bare value fails TOML parsing, at which point Codex documents that it
        // falls back to the raw string — which sidesteps nested quoting.
        //
        // The second override is the one permission Pantheon asks of Codex: the
        // approval mode for the tools of the `pantheon` server, for this run
        // only. Without it a Codex pane can stop at its own approval prompt
        // before `complete_task` or `review_task`, and a pane that waits for a
        // person there cannot work unattended (#160). It names this one server,
        // so a tool from any other server is still governed by the owner's own
        // Codex config. See `CODEX_PANTHEON_TOOLS_APPROVAL` for what is and is
        // not established about the value.
        "codex" => {
            let mut args = vec![
                "-c".to_string(),
                format!("mcp_servers.pantheon.url={url}"),
                "-c".to_string(),
                format!(
                    "mcp_servers.pantheon.default_tools_approval_mode={CODEX_PANTHEON_TOOLS_APPROVAL}"
                ),
            ];
            let mut env = vec![];
            if let Some(t) = token {
                args.push("-c".to_string());
                args.push(format!(
                    "mcp_servers.pantheon.bearer_token_env_var={CODEX_TOKEN_ENV}"
                ));
                env.push((CODEX_TOKEN_ENV.to_string(), t.to_string()));
            }
            (args, env)
        }
        // agy has no flag, variable or per-run file for an MCP server, so the
        // endpoint and token go in the pane's environment and a bridge the
        // owner installed once reads them there. The one argument is a
        // session-only allow rule for Pantheon's own tools. See `agy.rs`.
        "agy" => agy::wiring(url, token),
        // OPENCODE_CONFIG is merged over the global config, not swapped for it.
        //
        // opencode v2 runs sessions on a shared background service by default,
        // and that service does not read a per-process OPENCODE_CONFIG, so
        // without `--standalone` the pane never sees its own endpoint or
        // token. The flag is valid before a subcommand and after `run` alike,
        // which is why one value serves the pane and the headless child.
        //
        // The file holds the endpoint and token and nothing else. The model is
        // pinned separately, in OPENCODE_CONFIG_CONTENT: see `opencode_model_pin`.
        // That variable is set whether or not the file could be written, so a
        // failed write costs the pane its MCP wiring, as for the other CLIs,
        // but never its model.
        "opencode" => {
            let path = dir.join("opencode.json");
            let mut server = serde_json::json!({"type": "remote", "url": url});
            if let Some(t) = token {
                server["headers"] = serde_json::json!({"Authorization": format!("Bearer {t}")});
            }
            let config = serde_json::json!({
                "$schema": "https://opencode.ai/config.json",
                "mcp": {"pantheon": server},
            });
            let mut env: Vec<(String, String)> = opencode_model_pin(model).into_iter().collect();
            match write_private_file(&path, &config.to_string()) {
                Ok(_) => env.push((
                    "OPENCODE_CONFIG".to_string(),
                    path.to_string_lossy().to_string(),
                )),
                Err(e) => eprintln!("[pantheon] opencode config write failed: {e}"),
            }
            (vec!["--standalone".to_string()], env)
        }
        // Plain shells get no wiring — nothing to connect.
        _ => (vec![], vec![]),
    }
}

/// Why isolation could not be provided. Separate from the message so the
/// frontend can branch on the cause rather than parse prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum IsolationReason {
    /// The directory the session would run in is not inside a git repository, so
    /// there is nothing to cut a worktree from. Previously this path did not even
    /// log — the `if let Some(root)` simply fell through and the session ran
    /// shared.
    NotARepository,
    /// The repository was found but `git worktree add` failed.
    WorktreeCreateFailed,
}

/// The detail behind a refused isolated spawn. Carries what a user needs to
/// decide between retrying and deliberately continuing without isolation, which
/// is the choice this error exists to put in front of them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IsolationFailure {
    pub reason: IsolationReason,
    /// The session that was refused, so the frontend can match this to the pane
    /// that asked.
    pub session_id: String,
    /// The directory isolation was requested for.
    pub project: String,
    /// The underlying git/IO error, verbatim. Empty for `NotARepository`, which
    /// has no underlying failure — the precondition simply is not met.
    pub detail: String,
    /// Whether retrying could plausibly succeed. A worktree creation failure is
    /// often transient (a stale lock, a full disk); a non-repository will not
    /// become one by retrying, so offering "retry" there would be a dead end.
    pub retryable: bool,
}

/// Discriminates the one error the frontend must treat specially from every
/// other way a spawn can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SpawnErrorKind {
    /// An ordinary spawn failure.
    Failed,
    /// Isolation was requested and could not be provided, so nothing was
    /// spawned. Distinct because the remedy is a user decision, not a retry.
    IsolationUnavailable,
}

/// A spawn failure as the frontend receives it.
///
/// `message` is always populated, so any generic error path still has something
/// to show; `kind` and `isolation` are what let the launcher offer retry or
/// continue-unisolated instead of a dead end.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnError {
    pub kind: SpawnErrorKind,
    pub message: String,
    /// Present only when `kind` is `IsolationUnavailable`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolation: Option<IsolationFailure>,
}

impl SpawnError {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            kind: SpawnErrorKind::Failed,
            message: message.into(),
            isolation: None,
        }
    }

    fn isolation(
        reason: IsolationReason,
        session_id: &str,
        project: &Path,
        detail: impl Into<String>,
    ) -> Self {
        let detail = detail.into();
        let project = project.to_string_lossy().to_string();
        let message = match reason {
            IsolationReason::NotARepository => format!(
                "Isolation was requested for session {session_id}, but {project} is not inside a \
                 git repository, so no worktree could be created. The session was not started."
            ),
            IsolationReason::WorktreeCreateFailed => format!(
                "Isolation was requested for session {session_id}, but creating a git worktree in \
                 {project} failed: {detail}. The session was not started."
            ),
        };
        Self {
            kind: SpawnErrorKind::IsolationUnavailable,
            message,
            isolation: Some(IsolationFailure {
                reason,
                session_id: session_id.to_string(),
                project,
                detail,
                retryable: matches!(reason, IsolationReason::WorktreeCreateFailed),
            }),
        }
    }
}

/// Lets the existing `.map_err(|e| e.to_string())?` sites keep working, so the
/// structured type is additive rather than a rewrite of every failure path.
impl From<String> for SpawnError {
    fn from(message: String) -> Self {
        Self::failed(message)
    }
}

/// Decide where a session runs, refusing to start at all if isolation was asked
/// for and cannot be delivered.
///
/// This used to fall back to the shared project directory and note it with an
/// `eprintln!` that never reaches the app, so a user who asked for isolation got
/// a session running directly in their project while the UI showed it as
/// isolated. Isolation is a safety property the user explicitly requested; the
/// one thing it must not do is quietly become nothing. Downgrading it is now the
/// user's decision to make, which means it has to reach them as an error.
///
/// Split from `spawn_session` so the policy is testable without a Tauri command:
/// `create` is injected so a test can force the failure branch and keep real
/// worktrees out of the user's app-data directory.
fn resolve_isolation<F>(
    isolate: bool,
    session_id: &str,
    project: &Path,
    create: F,
) -> Result<(PathBuf, Option<worktree::Worktree>), SpawnError>
where
    F: FnOnce(&Path, &str) -> Result<worktree::Worktree, String>,
{
    if !isolate {
        return Ok((project.to_path_buf(), None));
    }
    let Some(root) = worktree::repo_root(project) else {
        return Err(SpawnError::isolation(
            IsolationReason::NotARepository,
            session_id,
            project,
            "",
        ));
    };
    match create(&root, session_id) {
        Ok(w) => Ok((w.path.clone(), Some(w))),
        Err(e) => Err(SpawnError::isolation(
            IsolationReason::WorktreeCreateFailed,
            session_id,
            project,
            e,
        )),
    }
}

/// Which worktree an isolated session should run in: the one it was already
/// working in, or a new one.
///
/// Restoring a pane must not quietly duplicate its worktree. The one from the
/// last run can hold uncommitted agent work — `worktree::remove` refuses to
/// delete a dirty worktree for exactly that reason — and a worktree no pane
/// points at is work the app can no longer lead the user back to. So a fresh one
/// is cut only when the old one is genuinely gone (or belonged to a different
/// project); a directory that is still on disk but unusable refuses the spawn
/// instead, naming the path so the user can recover it.
///
/// `create` is injected so a test can assert it was *not* called.
fn choose_worktree<F>(
    root: &Path,
    session_id: &str,
    saved: Option<&worktree::Saved>,
    create: F,
) -> Result<worktree::Worktree, String>
where
    F: FnOnce(&Path, &str) -> Result<worktree::Worktree, String>,
{
    if let Some(saved) = saved {
        match worktree::reattach(root, saved) {
            worktree::Reattach::Reused(w) => return Ok(w),
            worktree::Reattach::Unusable(why) => {
                return Err(format!(
                    "the worktree {session_id} was working in is still on disk at {} but {why}. \
                     Pantheon will not create a second one, because the first may hold uncommitted \
                     work — recover or delete it, then start the session again",
                    saved.path
                ))
            }
            // Nothing left to strand: cut a fresh one below.
            worktree::Reattach::Missing | worktree::Reattach::Foreign => {}
        }
    }
    create(root, session_id)
}

/// Which worktree a session ended up in, pushed to the frontend so it can
/// remember it and put the session back there after a restart.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionWorktree {
    session_id: String,
    repo: String,
    path: String,
    branch: String,
    base: String,
}

/// Spawn a session under `session_id` and stream its output over `channel` until
/// the child exits. Returns as soon as streaming ends; the frontend fires it
/// without awaiting and addresses the session by the id it supplied.
///
/// Fails closed on isolation: if `isolate` was requested and no worktree could be
/// created, this returns `SpawnErrorKind::IsolationUnavailable` and starts
/// nothing, rather than silently running the session in the shared project dir.
/// The Tauri entry point for a manual launch from the launcher.
///
/// Thin on purpose: the whole implementation lives in `spawn_session_inner` so
/// an approved session request reaches exactly the same process setup, worktree
/// isolation and rollback behavior rather than a second copy of it. See
/// `approve_session_request`.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn spawn_session(
    app: AppHandle,
    state: State<'_, Arc<SessionManager>>,
    mcp: State<'_, McpInfo>,
    shared: State<'_, Arc<mcp::Shared>>,
    session_id: String,
    // `Vec<u8>` rather than `&[u8]`: `Channel<TSend>` holds `PhantomData<TSend>`,
    // so a borrowed element type ties the channel to the command's input
    // lifetime and it cannot then be moved into the background task an approved
    // launch needs. Both serialize identically, so the wire format is unchanged.
    channel: Channel<Vec<u8>>,
    program: String,
    args: Vec<String>,
    rows: u16,
    cols: u16,
    cwd: Option<String>,
    isolate: Option<bool>,
    reuse_worktree: Option<worktree::Saved>,
    model: Option<String>,
    model_flag: Option<String>,
) -> Result<(), SpawnError> {
    spawn_session_inner(
        app,
        state.inner().clone(),
        mcp.inner().clone(),
        shared.inner().clone(),
        session_id,
        channel,
        program,
        args,
        rows,
        cols,
        cwd,
        isolate,
        reuse_worktree,
        model,
        model_flag,
        // A manual launch has nobody to tell: its caller *is* the frontend that
        // asked for it, and it already knows.
        None,
    )
    .await
}

/// The one launch implementation, shared by the manual and approved paths.
///
/// Returns when the session ends, not when it starts, which is what the manual
/// path wants: the command's completion is the session's exit. An approved
/// launch cannot use that as its success signal, because the request would sit
/// in `Launching` for the agent's entire life and its pane would never be
/// registered in time to be gated. `launched` is that earlier signal.
#[allow(clippy::too_many_arguments)]
async fn spawn_session_inner(
    app: AppHandle,
    state: Arc<SessionManager>,
    mcp: McpInfo,
    shared: Arc<mcp::Shared>,
    session_id: String,
    channel: Channel<Vec<u8>>,
    program: String,
    args: Vec<String>,
    rows: u16,
    cols: u16,
    cwd: Option<String>,
    isolate: Option<bool>,
    // The worktree this session used before the app was last closed, when the
    // frontend is restoring a remembered pane. See `choose_worktree`.
    reuse_worktree: Option<worktree::Saved>,
    // Optional model override (e.g., "openrouter/free"). If provided, the
    // corresponding flag is prepended to args, except for an opencode pane:
    // v2 has no top-level model flag, so its model is pinned by config instead
    // (see `opencode_model_pin`).
    model: Option<String>,
    // The model flag to use (e.g., "--model" for claude, "-m" for codex, and
    // "-m" for opencode's headless `run`).
    // Comes from the frontend's SessionType definition so there's a single
    // source of truth for which CLI uses which flag.
    model_flag: Option<String>,
    // Fired once the child exists and its handle is inserted, before output
    // forwarding begins. Everything after that point is the session's lifetime.
    launched: Option<tokio::sync::oneshot::Sender<()>>,
) -> Result<(), SpawnError> {
    // Refuse a session id that is already live. Inserting over one would replace
    // the handle without killing the process or removing its worktree, orphaning
    // both. This early check only saves work — it cannot be authoritative,
    // because nothing stops a second spawn passing it before the first inserts.
    // The binding check is inside the spawn lock below.
    if state.sessions.lock().unwrap().contains_key(&session_id) {
        return Err(SpawnError::failed(format!(
            "session {session_id} is already running"
        )));
    }

    // Free-model guard for opencode: an explicit model is required, and only
    // free-tier openrouter/* ids or local providers (ollama, lmstudio, etc.)
    // pass. See `opencode_model_guard` for why a missing model is refused.
    if is_opencode(&program) {
        if let Err(reason) = opencode_model_guard(model.as_deref()) {
            return Err(SpawnError::failed(reason));
        }
    }

    // Decide where this session runs: the project dir, or its own git worktree
    // when isolated. Done before taking the spawn lock — creating a worktree and
    // registering MCP takes seconds and shouldn't serialize other spawns.
    let project = cwd
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    // agy as a snap cannot read every directory, and where it cannot it starts
    // somewhere else without saying so. Refused before a worktree exists, so
    // there is nothing to unwind.
    if agy::is_agy(&program) {
        if let Some(reason) = agy::snap_refusal(&program, &project, isolate.unwrap_or(false)) {
            return Err(SpawnError::failed(reason));
        }
    }
    // Everything created from here until the SessionHandle exists is owned by this
    // guard, so any early return below unwinds it instead of stranding it. That
    // includes the isolation refusal below, which is why it is armed first.
    let mut rollback = SpawnRollback::new(session_id.clone());
    let (session_cwd, worktree) = resolve_isolation(
        isolate.unwrap_or(false),
        &session_id,
        &project,
        |root, id| choose_worktree(root, id, reuse_worktree.as_ref(), worktree::create),
    )?;
    // Captured before the worktree is handed to the rollback guard, and emitted
    // only once the session is actually live — see below.
    let session_worktree = worktree.as_ref().map(|w| SessionWorktree {
        session_id: session_id.clone(),
        repo: w.repo.to_string_lossy().to_string(),
        path: w.path.to_string_lossy().to_string(),
        branch: w.branch.clone(),
        base: w.base.clone(),
    });
    rollback.worktree = worktree;

    // EVERY session gets its own endpoint, isolated or not. Because that port is
    // only ever handed to this one session, any request arriving on it is
    // provably from it — so identity needs no handshake and can't be spoofed or
    // forgotten. Sessions sharing one endpoint would all authenticate as
    // "unknown", which silently breaks brain assignment and the conductor.
    let (mcp_args, mcp_env, endpoint) =
        match mcp::start_session_server(shared.clone(), session_id.clone()) {
            Ok(server) => {
                let url = format!("http://127.0.0.1:{}/mcp", server.port);
                let token = server.token.clone();
                rollback.server = Some(server);
                let model_str = model.as_deref().unwrap_or("");
                shared.note_session(&session_id, &program, model_str);
                let (args, env) =
                    agent_mcp_wiring(&program, &session_id, &url, Some(&token), model.as_deref());
                (
                    args,
                    env,
                    headless::LaunchEndpoint::Dedicated { url, token },
                )
            }
            // Endpoint failed: fall back to the shared one. The agent can still reach
            // the brain, it just has to declare who it is.
            //
            // No token here: the shared endpoint is not per-session, so there is
            // nothing session-specific to prove. That endpoint is exactly the
            // self-declared-identity path audit finding #6 also covers, and it is
            // still open.
            Err(e) => {
                eprintln!("[pantheon] session endpoint failed, using shared: {e}");
                let model_str = model.as_deref().unwrap_or("");
                shared.note_session(&session_id, &program, model_str);
                let (args, env) =
                    agent_mcp_wiring(&program, &session_id, &mcp.url, None, model.as_deref());
                (args, env, headless::LaunchEndpoint::Shared)
            }
        };
    let launch = headless::LaunchSpec::for_session(
        session_cwd.clone(),
        program.clone(),
        args,
        model.as_deref(),
        model_flag.as_deref(),
        mcp_args,
        mcp_env,
        &session_id,
        endpoint,
    );

    // Starts "active now" so a session that never writes anything is governed by
    // SUBMIT_FLOOR_MS rather than looking quiet since the epoch.
    let activity = Arc::new(AtomicU64::new(mono_ms()));

    // Create the PTY + child under the spawn lock (serialize ConPTY spawns). The
    // lock guard is confined to this block so it never crosses the .await below.
    let mut reader = {
        let _guard = state.spawn_lock.lock().unwrap();
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| e.to_string())?;

        // Take the reader and writer BEFORE spawning. Both can fail, and spawning
        // is the one step here that is not undoable — doing it last means a
        // failure never leaves a live child process behind for the guard to
        // reap, so the rollback only ever has inert resources to clean up.
        let reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let writer = pair.master.take_writer().map_err(|e| e.to_string())?;

        // The authoritative duplicate check. `spawn_lock` serializes this whole
        // block, so no other spawn can insert between here and the insertion
        // below — which makes check-then-insert atomic against them. It sits
        // before the spawn deliberately: losing this race must not leave a live
        // child behind, and the rollback guard only handles inert resources.
        if state.sessions.lock().unwrap().contains_key(&session_id) {
            return Err(SpawnError::failed(format!(
                "session {session_id} is already running"
            )));
        }

        let cmd = build_command(&launch.program, &launch.args, &launch.cwd, &launch.env);
        let child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
        drop(pair.slave); // so the reader hits EOF when the child exits

        // The session owns the worktree and listener from here on, so the guard
        // stands down. Nothing below this point can fail before insertion.
        let (worktree, server) = rollback.into_session();
        state.sessions.lock().unwrap().insert(
            session_id.clone(),
            SessionHandle {
                master: pair.master,
                writer,
                child,
                worktree,
                last_output: activity.clone(),
                program: program.clone(),
                launch,
                server,
            },
        );
        reader
    };

    // Now that the session is live, tell the frontend which worktree it got, so a
    // restart can put this pane back into it. Deliberately after insertion: a
    // spawn that failed earlier has had its worktree rolled back, and the
    // frontend must not be left remembering one that no longer exists.
    if let Some(event) = session_worktree {
        let _ = app.emit("session-worktree", event);
    }

    // The child is running and its handle is in the map: the launch has
    // succeeded, whatever the session goes on to do. Reported here rather than
    // by returning, because everything below is the session's whole life. A
    // dropped sender means this function is about to return an error instead,
    // and the receiver reads that as the failure it is.
    if let Some(tx) = launched {
        let _ = tx.send(());
    }

    // Blocking reads on their own thread → async forward loop via mpsc.
    // Bound each session's pending output to roughly 512 KiB. Backpressure here
    // is preferable to six unbounded queues consuming memory when WebView2 is
    // busy or minimized; ConPTY naturally blocks the child until we catch up.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    // Stamped on arrival rather than after the send, which can
                    // block on a full channel and would misreport the target as
                    // quiet while it is in fact still talking.
                    activity.store(mono_ms(), Ordering::Relaxed);
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    while let Some(mut bytes) = rx.recv().await {
        // Drain queued bursts into fewer IPC messages without adding latency to
        // interactive output. Keep batches modest so one noisy agent cannot
        // monopolize the WebView event loop.
        while bytes.len() < 64 * 1024 {
            match rx.try_recv() {
                Ok(next) => bytes.extend_from_slice(&next),
                Err(_) => break,
            }
        }
        if channel.send(bytes).is_err() {
            break;
        }
    }

    // Session ended on its own (agent quit or crashed). Tear down exactly what
    // an explicit kill would: dropping the handle alone would discard the
    // Worktree without removing it and leave the session's MCP listener serving,
    // stranding a directory, a branch, and a port for every session that wasn't
    // closed by hand.
    release_exited_session(&state, &session_id);
    // If an explicit kill removed the handle, it owns cleanup, possibly after
    // a headless child's termination grace. Do not remove its config early.
    let _ = app.emit("session-exited", &session_id);
    Ok(())
}

/// Tear down a session that ended on its own.
///
/// A named function rather than a tail of the forwarding loop because the
/// ordering it performs has to be testable, and the loop needs a real PTY. An
/// agent that quits or crashes stops being live here, which is a change to the
/// world a pending request captured, so the removal takes the lifecycle gate
/// exactly as `SessionManager::kill` does: a request captured before it must
/// not commit a launch for the pane afterwards.
///
/// Gate scope is the map removal alone. The headless cleanup and the worktree
/// teardown below it are slow and must not run under a gate every claim needs.
fn release_exited_session(state: &SessionManager, session_id: &str) {
    let handle = {
        let _gate = state.lifecycle.write().unwrap();
        #[cfg(test)]
        state.test_live_panes.lock().unwrap().remove(session_id);
        state.sessions.lock().unwrap().remove(session_id)
    };
    let cleanup = state.kill_headless_for_pane(session_id);
    if let Some(h) = handle {
        release_after_headless(session_id.to_string(), h, cleanup);
    }
}

/// How a requested host is launched: program, fixed arguments, and the flag it
/// takes a model with.
///
/// The frontend has its own copy of this in `SESSION_TYPES` (src/lib/ipc.ts)
/// and passes it in for a manual launch. An approved request cannot work that
/// way: the packet requires the backend to own the launch so the UI never
/// re-resolves the host after approval, and a caller-supplied program would
/// turn a bounded request for one of a few agent CLIs into arbitrary process
/// execution. So the hosts are named here, and
/// `requested_host_matches_frontend_definitions` pins this table against the
/// frontend's so the two cannot drift apart silently.
///
/// agy is in this table and not yet in `mcp::REQUESTABLE_KINDS`: an agent
/// cannot ask for an agy pane until one has been seen working end to end.
fn requested_host(kind: &str) -> Option<(&'static str, Vec<String>, &'static str)> {
    match kind {
        "claude" => Some(("claude", Vec::new(), "--model")),
        "codex" => Some(("codex", Vec::new(), "-m")),
        "opencode" => Some(("opencode", Vec::new(), "-m")),
        "agy" => Some(("agy", Vec::new(), "--model")),
        _ => None,
    }
}

/// Read the queue and its bounds for the request panel.
#[tauri::command]
fn list_session_requests(shared: State<'_, Arc<mcp::Shared>>) -> mcp::SessionRequestList {
    shared.session_request_list()
}

/// Complete the restore barrier.
///
/// The frontend calls this once, at mount, with every pane id it put on screen,
/// including ones whose spawn then failed. Until it returns, no launch of
/// either kind may proceed, because a restored pane and a new launch could
/// otherwise be handed the same `sess-N`.
#[tauri::command]
fn initialize_sessions(
    shared: State<'_, Arc<mcp::Shared>>,
    restored_ids: Vec<String>,
) -> mcp::SessionRequestList {
    shared.initialize_sessions(&restored_ids)
}

/// Reserve an id for a manual launch, from the same allocator the approved path
/// uses so the two cannot collide.
#[tauri::command]
fn reserve_session_id(shared: State<'_, Arc<mcp::Shared>>) -> Result<String, String> {
    shared.reserve_session_id()
}

/// Resolve a request without starting anything.
#[tauri::command]
fn deny_session_request(
    shared: State<'_, Arc<mcp::Shared>>,
    request_id: String,
) -> Result<mcp::SessionRequest, String> {
    shared.deny_session_request(&request_id)
}

/// Clear the run's request allowance, keeping pending and launching work.
#[tauri::command]
fn reset_session_requests(shared: State<'_, Arc<mcp::Shared>>) -> mcp::SessionRequestList {
    shared.reset_session_requests()
}

/// Record an approved launch's outcome as soon as the child exists.
///
/// Split out from the command so this ordering can be tested without a PTY or
/// an `AppHandle`, because the ordering is the whole fix. On success it records
/// `Started` having awaited only the launch signal and never the forwarding
/// that follows it. Awaiting the spawn helper instead, as this used to, meant
/// waiting for the *session* to end: an approved agent stayed `Launching` for
/// its entire life, its pane was registered only after its handle had already
/// been removed, and three healthy agents held the outstanding cap forever.
async fn settle_approved_launch(
    shared: &Arc<mcp::Shared>,
    request_id: &str,
    launched: tokio::sync::oneshot::Receiver<()>,
    failed: tokio::sync::oneshot::Receiver<String>,
) {
    match launched.await {
        // The child is running. Everything still to come is its lifetime.
        Ok(()) => shared.settle_session_launch(request_id, Ok(())),
        // The sender was dropped, so the launch failed before insertion. Wait
        // for the observed error rather than inventing one: `Failed` is only
        // ever written from a failure that actually happened.
        Err(_) => {
            let detail = failed
                .await
                .unwrap_or_else(|_| "the launch ended without reporting a result".to_string());
            shared.settle_session_launch(request_id, Err(detail));
        }
    }
}

/// Approve one request and perform its single launch.
///
/// The human's Approve action is the only thing that starts a session, and this
/// is the only command that can start one from a request. The frontend creates
/// the PTY output `Channel` and passes it in, exactly as it already does for
/// `spawn_session`, so no second launch command or post-approval attach is
/// needed.
///
/// Order matters here and is deliberate:
///
/// 1. A model the human edited is revalidated *before* commitment, outside any
///    state lock, because a catalogue probe can be slow.
/// 2. `claim_session_request` then makes the one atomic transition under the
///    lifecycle gate, rechecking the captured project, conductor identity and
///    epoch, brain, requester generation, liveness and Stop at that moment. A
///    second Approve, or an Approve racing a Deny, reads back the settled
///    record *without* the launch capability and cannot reach the spawn below.
/// 3. Only the caller holding `launch_authorized` spawns, and it spawns with
///    the parameters captured in the request rather than anything read now.
/// 4. `Started` is recorded when the child exists, not when it exits. The
///    forwarding of its output outlives this command, in a task of its own.
///
/// The returned record is authoritative: the UI installs pane state from it and
/// never re-resolves the project, host or session id afterwards.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn approve_session_request(
    app: AppHandle,
    state: State<'_, Arc<SessionManager>>,
    mcp_info: State<'_, McpInfo>,
    shared: State<'_, Arc<mcp::Shared>>,
    request_id: String,
    edited_model: Option<String>,
    // See `spawn_session`: `Vec<u8>` so the channel is not tied to this
    // command's input lifetime and can move into the forwarding task.
    channel: Channel<Vec<u8>>,
    rows: u16,
    cols: u16,
) -> Result<mcp::SessionRequest, String> {
    let shared = shared.inner().clone();
    let shared_for_launch = shared.clone();
    let state = state.inner().clone();
    let mcp_info = mcp_info.inner().clone();
    let pending = shared.session_request_list();
    let Some(request) = pending
        .requests
        .iter()
        .find(|r| r.request_id == request_id)
        .cloned()
    else {
        return Err(format!("{request_id}: NotFoundOrExpired"));
    };
    let Some((program, args, model_flag)) = requested_host(&request.kind) else {
        return Err(format!("unknown host '{}'", request.kind));
    };

    // A human edit has not been through admission's validation, so it is
    // checked here, before commitment and outside every state lock.
    if let Some(model) = edited_model.as_deref() {
        if model.trim().is_empty() || model.len() > 256 || model.chars().any(|c| c.is_control()) {
            return Err(
                "the edited model is empty, oversized or contains control characters".to_string(),
            );
        }
        if request.kind == "opencode" {
            opencode_model_guard(Some(model))?;
        }
        if request.kind != "claude" {
            match list_models(request.kind.clone()) {
                Ok(models) if models.iter().any(|m| m == model) => {}
                Ok(_) => {
                    return Err(format!(
                        "{} does not list a model called '{model}'",
                        request.kind
                    ))
                }
                Err(e) => {
                    return Err(format!(
                        "could not read {}'s model catalogue: {e}",
                        request.kind
                    ))
                }
            }
        }
    }

    let claim = shared.claim_session_request(&request_id, edited_model.as_deref())?;
    if !claim.launch_authorized {
        // Denied, stale, or already claimed by another Approve. Nothing to do
        // and, importantly, nothing started and nothing settled. A repeat
        // Approve that reached the spawn helper used to collide with the first
        // launch's reserved id, and that observed duplicate settled a request
        // whose process was running perfectly well as `Failed`.
        return Ok(claim.request);
    }
    let claimed = claim.request;
    let Some(session_id) = claimed.session_id.clone() else {
        return Err(format!(
            "{request_id} was claimed without a reserved session id"
        ));
    };

    // Two signals rather than one return value, because the helper returns when
    // the *session* ends. `launched` fires once the child exists and its handle
    // is inserted; `failed` carries the real error when it never got that far.
    let (launched_tx, launched_rx) = tokio::sync::oneshot::channel::<()>();
    let (failed_tx, failed_rx) = tokio::sync::oneshot::channel::<String>();

    // Output forwarding and teardown outlive this command deliberately. The
    // frontend already has the channel, and the session's exit is reported the
    // way it always has been, by `session-exited`.
    tauri::async_runtime::spawn(async move {
        if let Err(e) = spawn_session_inner(
            app,
            state,
            mcp_info,
            shared_for_launch,
            session_id,
            channel,
            program.to_string(),
            args,
            rows,
            cols,
            // The project captured when the request was made, never a selection
            // read again now.
            claimed.project.clone(),
            Some(claimed.isolate),
            None,
            Some(claimed.model.clone()),
            Some(model_flag.to_string()),
            Some(launched_tx),
        )
        .await
        {
            let _ = failed_tx.send(format!("{e:?}"));
        }
    });

    // Settling runs in a task of its own, and this command waits for it rather
    // than doing it. The difference matters when the command's future is
    // dropped, which a frontend disconnect or a window closing can do at any
    // await: settling inline would leave a running session recorded as
    // `Launching` for the rest of the run, holding a slot against the
    // outstanding cap, which is the same shape as the defect this replaces.
    //
    // `Failed` is written only from an observed backend failure. A frontend RPC
    // timeout never reaches that path, which is why the UI is told to poll the
    // request rather than resubmit it. The launch failure is recorded on the
    // request and reported through it, not raised as a command error: the
    // request is the authoritative account of what happened.
    let (settled_tx, settled_rx) = tokio::sync::oneshot::channel::<()>();
    let shared_for_settle = shared.clone();
    let request_for_settle = request_id.clone();
    tauri::async_runtime::spawn(async move {
        settle_approved_launch(
            &shared_for_settle,
            &request_for_settle,
            launched_rx,
            failed_rx,
        )
        .await;
        let _ = settled_tx.send(());
    });
    let _ = settled_rx.await;
    shared
        .session_request_list()
        .requests
        .into_iter()
        .find(|r| r.request_id == request_id)
        .ok_or_else(|| format!("{request_id}: NotFoundOrExpired"))
}

#[tauri::command]
fn write_session(
    state: State<'_, Arc<SessionManager>>,
    session_id: String,
    data: String,
) -> Result<(), String> {
    let mut map = state.sessions.lock().unwrap();
    if let Some(h) = map.get_mut(&session_id) {
        h.writer
            .write_all(data.as_bytes())
            .map_err(|e| e.to_string())?;
        h.writer.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn resize_session(
    state: State<'_, Arc<SessionManager>>,
    session_id: String,
    rows: u16,
    cols: u16,
) -> Result<(), String> {
    let map = state.sessions.lock().unwrap();
    if let Some(h) = map.get(&session_id) {
        h.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn kill_session(state: State<'_, Arc<SessionManager>>, session_id: String) {
    state.kill(&session_id);
}

/// Where the shared brain writes its markdown before a project is chosen.
/// App-local, so it is never at the mercy of the launch directory.
fn default_context_dir() -> PathBuf {
    app_data_dir().join("context")
}

/// Point the shared brain's markdown at the project the user picked, so a
/// project's decisions live with that project instead of in a global pile.
/// Called by the frontend on startup (from the remembered project) and on pick.
#[tauri::command]
fn set_project(shared: State<'_, Arc<mcp::Shared>>, path: Option<String>) {
    // Both values, together, and never one derived from the other. The storage
    // directory for `/repo` is `/repo/.pantheon/context`, or the migrated
    // `.mosaic` equivalent, and with nothing selected it is a folder under the
    // app's own data. Those layouts differ, so the project cannot be recovered
    // from the storage path by stripping segments -- which is why capturing
    // storage as the project launched approved agents into the journal folder.
    match path {
        Some(p) if !p.is_empty() => {
            let root = PathBuf::from(p);
            let storage =
                migrate_legacy_dir(root.join(".pantheon"), root.join(".mosaic")).join("context");
            shared.set_selected_project(Some(root), storage);
        }
        // No project selected. The app data context directory is where the
        // brain writes, not a project, and a request made now captures `None`.
        _ => shared.set_selected_project(None, default_context_dir()),
    }
}

#[tauri::command]
fn project_is_repo(dir: String) -> bool {
    worktree::repo_root(Path::new(&dir)).is_some()
}

#[tauri::command]
fn init_project_repo(dir: String) -> Result<(), String> {
    let output = Command::new("git")
        .arg("init")
        .current_dir(&dir)
        .output()
        .map_err(|e| format!("failed to run git init in {dir}: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(format!("git init failed in {dir}: {detail}"))
    }
}

/// Loopback URL + port of the in-process MCP server, for per-session registration.
#[derive(Clone, Serialize)]
struct McpInfo {
    url: String,
    port: u16,
}

#[tauri::command]
fn mcp_info(info: State<'_, McpInfo>) -> McpInfo {
    info.inner().clone()
}

/// A snapshot of the shared brain for the sidebar.
#[derive(Serialize)]
struct ContextSnapshot {
    entries: Vec<mcp::Entry>,
    sessions: Vec<mcp::AgentSession>,
}

#[tauri::command]
fn get_context(shared: State<'_, Arc<mcp::Shared>>) -> ContextSnapshot {
    ContextSnapshot {
        entries: shared.entries_snapshot(),
        sessions: shared.sessions_snapshot(),
    }
}

/// Assign an agent (by the name it declared) to a brain. The frontend calls this
/// when a pane is created and whenever you drag it into a different brain.
#[tauri::command]
fn set_agent_brain(shared: State<'_, Arc<mcp::Shared>>, name: String, brain: String) {
    shared.set_room(&name, &brain);
}

/// Conductor role + halt state + the task feed, for the ConductorBar.
#[derive(Serialize)]
struct ConductorState {
    conductor: Option<String>,
    halted: bool,
    tasks: Vec<mcp::Task>,
    activity: Vec<fleet::TaskActivity>,
    dispatch_capacity: mcp::DispatchCapacity,
}

#[tauri::command]
fn conductor_state(shared: State<'_, Arc<mcp::Shared>>) -> ConductorState {
    let tasks = shared.observed_tasks_snapshot();
    let activity = shared.task_activity_snapshot(&tasks);
    // From the same snapshot the bar renders its task counts from, so the
    // two can never disagree within one read.
    let dispatch_capacity = mcp::DispatchCapacity::of(&tasks);
    ConductorState {
        conductor: shared.conductor(),
        halted: shared.is_halted(),
        tasks,
        activity,
        dispatch_capacity,
    }
}

/// Promote a pane to conductor (or pass null to clear). The app owns this role —
/// an agent can never claim it for itself.
#[tauri::command]
fn set_conductor(shared: State<'_, Arc<mcp::Shared>>, name: Option<String>) {
    shared.set_conductor(name);
}

/// The global Stop: halts all dispatch and cancels pending tasks.
#[tauri::command]
fn halt_conductor(shared: State<'_, Arc<mcp::Shared>>, halted: bool) {
    shared.set_halted(halted);
}

/// Let a human dispatch a task to a live agent session directly from the UI,
/// instead of only through an agent calling the MCP `dispatch` tool. Reuses
/// the exact submit machinery and task store that tool uses — see
/// `mcp::Shared::dispatch_task` — so the ConductorBar and get_task_result see
/// one ledger regardless of which path started the task.
///
/// Attributed to the current conductor rather than to some "user" identity:
/// the app is what decides who holds that role, and a task the human triggers
/// through the UI is still work the conductor is orchestrating, so it belongs
/// on the same ledger the conductor's own dispatches land on.
#[tauri::command]
fn human_dispatch(
    state: State<'_, Arc<SessionManager>>,
    shared: State<'_, Arc<mcp::Shared>>,
    target: String,
    task: String,
) -> Result<mcp::DispatchOutcome, String> {
    let (target, task) = validate_human_dispatch(&target, &task)?;

    let from = shared
        .conductor()
        .ok_or_else(|| "no conductor is set — promote a pane first.".to_string())?;

    // Only a live agent CLI can act on a dispatch: it needs the MCP
    // connection to read the task and call complete_task back. A Shell pane
    // has neither, so a dispatch to one would just sit pending until it
    // timed out.
    match state.program_of(&target) {
        Some(p) if is_agent_cli(&p) => {}
        Some(_) => {
            return Err(format!(
                "'{target}' is a shell session and cannot receive a dispatch."
            ))
        }
        None => return Err(format!("no live session '{target}'.")),
    }

    // No reviewer: this is a human typing into the UI, and a human dispatching
    // work directly is already the second pair of eyes the gate exists to
    // provide. Give this a reviewer field when the UI grows somewhere to pick
    // one, rather than guessing a session on the user's behalf.
    shared.dispatch_task(&from, &target, &task, "")
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            // The session engine is shared with the MCP server so the conductor's
            // dispatch can write straight into a target session's terminal.
            let sessions = Arc::new(SessionManager::default());
            app.manage(sessions.clone());

            // Start the in-process MCP "shared brain" on a random loopback port.
            // Sessions each get their own endpoint; this one is the fallback and
            // the address shown in the sidebar.
            //
            // No agent CLI is registered here. Wiring happens per session, at
            // launch, through arguments and environment only — see
            // agent_mcp_wiring.
            let handle = app.handle().clone();
            // Placeholder until the frontend reports its project. Deriving this
            // from the working directory made the brain's files land wherever
            // the app happened to be started from, which for a packaged build is
            // wherever Explorer felt like.
            let dir = default_context_dir();
            let (port, shared) = mcp::start(handle, dir, sessions)?;
            let url = format!("http://127.0.0.1:{port}/mcp");
            app.manage(McpInfo { url, port });
            app.manage(shared);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            spawn_session,
            write_session,
            resize_session,
            kill_session,
            mcp_info,
            get_context,
            set_agent_brain,
            conductor_state,
            set_conductor,
            halt_conductor,
            set_project,
            project_is_repo,
            init_project_repo,
            list_launcher_models,
            list_claude_models,
            human_dispatch,
            list_session_requests,
            initialize_sessions,
            reserve_session_id,
            approve_session_request,
            deny_session_request,
            reset_session_requests
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let manager = window.state::<Arc<SessionManager>>().inner().clone();
                if let Some(cleanup) = manager.kill_all() {
                    let app = window.app_handle().clone();
                    thread::spawn(move || {
                        let _ = cleanup.join();
                        app.exit(0);
                    });
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application");
    app.run(|app, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            app.state::<Arc<SessionManager>>().kill_all_immediate();
        }
    });
}

#[cfg(test)]
mod tests {
    /// A real session handle with a recording writer for dispatch-policy tests.
    /// This is not CLI fidelity evidence; cli_composer supplies that separately.
    #[cfg(target_os = "linux")]
    pub(crate) struct RecordingPane {
        engine: std::sync::Arc<SessionManager>,
        id: String,
        pub bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }

    #[cfg(target_os = "linux")]
    impl RecordingPane {
        pub fn new(engine: &std::sync::Arc<SessionManager>, id: &str, program: &str) -> Self {
            use super::*;
            struct Recorder(Arc<Mutex<Vec<u8>>>);
            impl Write for Recorder {
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(bytes);
                    Ok(bytes.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let pair = native_pty_system().openpty(PtySize::default()).unwrap();
            let bytes = Arc::new(Mutex::new(Vec::new()));
            // Finite lifetime even if the test process itself is interrupted.
            let child = Command::new("sleep").arg("60").spawn().unwrap();
            engine.sessions.lock().unwrap().insert(
                id.into(),
                SessionHandle {
                    master: pair.master,
                    writer: Box::new(Recorder(bytes.clone())),
                    child: Box::new(child),
                    worktree: None,
                    last_output: Arc::new(AtomicU64::new(mono_ms())),
                    program: program.into(),
                    launch: headless::LaunchSpec {
                        cwd: std::env::temp_dir(),
                        program: program.into(),
                        args: vec![],
                        model_args: vec![],
                        mcp_args: vec![],
                        env: vec![],
                        endpoint: headless::LaunchEndpoint::Shared,
                    },
                    server: None,
                },
            );
            Self {
                engine: engine.clone(),
                id: id.into(),
                bytes,
            }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for RecordingPane {
        fn drop(&mut self) {
            if let Some(mut handle) = self.engine.sessions.lock().unwrap().remove(&self.id) {
                let _ = handle.child.kill();
                let _ = handle.child.wait();
            }
        }
    }

    use super::{
        agent_mcp_wiring, build_command, choose_worktree, claude_config_dir_from, claude_models_in,
        claude_uses_another_provider, compatible_app_data_dir, delivery_allowance_ms, is_agent_cli,
        is_codex, is_opencode, is_paid_openrouter_model, list_models, migrate_legacy_dir,
        opencode_model_guard, parse_and_filter_codex_models, parse_and_filter_models,
        parse_claude_model_catalog, ready_to_submit, requested_host, resolve_isolation,
        run_with_timeout, submit_ceiling_ms, submit_floor_ms, validate_human_dispatch, worktree,
        ActiveHeadless, ClaudeModel, IsolationReason, SessionManager, SpawnErrorKind,
        SpawnRollback, CLAUDE_CATALOG_MAX_BYTES, CODEX_TOKEN_ENV, SUBMIT_BYTES_PER_MS,
        SUBMIT_CEILING_MS, SUBMIT_DELIVERY_CAP_MS, SUBMIT_FLOOR_MS, SUBMIT_QUIET_MS,
    };
    use std::fs;
    use std::process::Command;
    use std::time::{Duration, Instant};

    #[cfg(unix)]
    #[test]
    fn externally_killed_headless_result_keeps_exit_and_usage() {
        use crate::headless::{HeadlessError, HeadlessOutcome, HeadlessUsage};
        let result = super::cancelled_headless_result(Ok(HeadlessOutcome {
            result: "partial".into(),
            cli_session: "uuid".into(),
            stderr: String::new(),
            exit_code: Some(143),
            usage: Some(HeadlessUsage {
                input_tokens: Some(9),
                ..Default::default()
            }),
        }));
        match result {
            Err(HeadlessError::Cancelled { exit_code, usage }) => {
                assert_eq!(exit_code, Some(143));
                assert_eq!(usage.unwrap().input_tokens, Some(9));
            }
            other => panic!("unexpected result: {other:?}"),
        }
        // The live SessionHandle/PTY registration path cannot be built by the
        // shared-store fixture. This is the exact conversion used after its
        // cancellation latch fires; process-tree termination is tested separately.
    }

    #[test]
    fn run_headless_registered_drops_an_uninvoked_callbacks_captured_guard_on_session_not_found() {
        use crate::headless::HeadlessError;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::RwLock;

        // mcp.rs's run_headless_task moves a store_gate/delivery/pane-lock
        // guard into the `registered` callback and relies on that callback
        // being the thing that drops it. A pre-review flagged the path where
        // the callback never runs at all (the session is gone before
        // `run_headless_registered` reaches its own lookup) as a possible
        // guard leak into `headless_exited_at`, which re-acquires one of the
        // same guards. This reproduces that shape directly: no live session
        // exists here at all, so the callback below can never run, yet the
        // guard it would have dropped must still be free the moment this
        // call returns, because dropping an un-invoked `FnOnce` drops
        // whatever it captured by move; there is no code path in
        // `run_headless_registered` that holds `registered` open past its
        // own early return. Nothing needed changing to make this pass; it
        // pins the guarantee mcp.rs's comment at that call site now relies on.
        let manager = SessionManager::default();
        let held = std::sync::Arc::new(RwLock::new(()));
        let guard = held.read().unwrap();
        let called = std::sync::Arc::new(AtomicBool::new(false));
        let called_from_closure = called.clone();
        let result = manager.run_headless_registered(
            "no-such-session",
            "brief",
            5.0,
            Duration::from_secs(1),
            move |_session| {
                called_from_closure.store(true, Ordering::SeqCst);
                drop(guard);
            },
        );
        assert!(
            matches!(&result, Err(HeadlessError::SessionNotFound(id)) if id == "no-such-session"),
            "unexpected result: {result:?}"
        );
        assert!(
            !called.load(Ordering::SeqCst),
            "the callback must not run when the session is gone"
        );
        assert!(
            held.try_write().is_ok(),
            "the callback's captured guard leaked past a call that never invoked it"
        );
    }

    #[cfg(unix)]
    #[test]
    fn kill_all_returns_quickly_then_kills_an_active_headless_tree() {
        let manager = SessionManager::default();
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "sleep 60 & sleep 60"]);
        let mut process = crate::headless::spawn_process_tree(&mut command).unwrap();
        let process_group = process.child.id() as libc::pid_t;
        manager.headless.lock().unwrap().insert(
            "shutdown-test".to_string(),
            ActiveHeadless {
                pane_id: "sess-test".to_string(),
                tree: process.tree.clone(),
                cancellation: std::sync::Arc::new(super::HeadlessCancellation::default()),
            },
        );

        let started = std::time::Instant::now();
        let cleanup = manager.kill_all().expect("first close starts cleanup");
        // This is well below HEADLESS_CLOSE_GRACE (500 ms), so moving that
        // sleep back onto the caller thread makes this assertion fail.
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "kill_all blocked the caller for {:?}",
            started.elapsed()
        );
        cleanup.join().unwrap();
        process.child.wait().unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let result = unsafe { libc::kill(-process_group, 0) };
            if result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "process group {process_group} survived app cleanup"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn legacy_data_directory_moves_to_the_pantheon_identity() {
        let tmp = TempDir::new().unwrap();
        let legacy = tmp.path().join(".mosaic");
        let current = tmp.path().join(".pantheon");
        fs::create_dir_all(legacy.join("context")).unwrap();
        fs::write(legacy.join("context/brain.jsonl"), "remember me").unwrap();

        let chosen = migrate_legacy_dir(current.clone(), legacy.clone());

        assert_eq!(chosen, current);
        assert!(!legacy.exists());
        assert_eq!(
            fs::read_to_string(chosen.join("context/brain.jsonl")).unwrap(),
            "remember me"
        );
    }

    #[test]
    fn coexisting_project_directories_keep_legacy_context_visible() {
        let tmp = TempDir::new().unwrap();
        let legacy = tmp.path().join(".mosaic");
        let current = tmp.path().join(".pantheon");
        fs::create_dir_all(legacy.join("context")).unwrap();
        fs::create_dir_all(current.join("context")).unwrap();
        fs::write(legacy.join("context/brain.jsonl"), "legacy work").unwrap();

        let chosen = migrate_legacy_dir(current, legacy.clone());

        assert_eq!(chosen, legacy);
        assert_eq!(
            fs::read_to_string(chosen.join("context/brain.jsonl")).unwrap(),
            "legacy work"
        );
    }

    #[test]
    fn existing_machine_data_keeps_its_absolute_worktree_root() {
        let tmp = TempDir::new().unwrap();
        let legacy = tmp.path().join("com.gavinhensley.mosaic");
        fs::create_dir_all(legacy.join("worktrees/session-1")).unwrap();

        assert_eq!(compatible_app_data_dir(tmp.path().to_path_buf()), legacy);
    }

    #[test]
    fn a_machine_carrying_both_identities_still_reads_the_legacy_one() {
        // What a machine that ran Mosaic and then a Pantheon build actually
        // looks like. The Pantheon directory exists because Tauri creates it
        // from the bundle identifier on first launch, which says nothing about
        // where the worktrees and sessions went.
        let tmp = TempDir::new().unwrap();
        let legacy = tmp.path().join("com.gavinhensley.mosaic");
        fs::create_dir_all(legacy.join("sessions/sess-1")).unwrap();
        fs::create_dir_all(tmp.path().join("com.gavinhensley.pantheon")).unwrap();

        assert_eq!(compatible_app_data_dir(tmp.path().to_path_buf()), legacy);
    }

    #[test]
    fn a_machine_that_never_ran_mosaic_uses_the_pantheon_identity() {
        let tmp = TempDir::new().unwrap();

        assert_eq!(
            compatible_app_data_dir(tmp.path().to_path_buf()),
            tmp.path().join("com.gavinhensley.pantheon")
        );
    }
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    /// A temp repo plus one worktree created inside it, standing in for the state
    /// a spawn has already built when a later step fails.
    fn worktree_fixture(tmp: &TempDir, session_id: &str) -> worktree::Worktree {
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        worktree::init_test_repo(&repo).unwrap();
        worktree::create_with_base_dir(&repo, session_id, tmp.path()).unwrap()
    }

    #[test]
    fn an_armed_rollback_removes_the_worktree_a_failed_spawn_left_behind() {
        let tmp = TempDir::new().unwrap();
        let wt = worktree_fixture(&tmp, "sess-rollback-armed");
        let path = wt.path.clone();
        assert!(path.exists(), "fixture should start on disk");

        {
            let mut rollback = SpawnRollback::new("sess-rollback-armed".into());
            rollback.worktree = Some(wt);
            // Dropped here, standing in for an early return from spawn_session.
        }

        assert!(!path.exists(), "rollback should remove the worktree");
    }

    #[test]
    fn a_rollback_disarmed_by_into_session_leaves_the_worktree_alone() {
        let tmp = TempDir::new().unwrap();
        let wt = worktree_fixture(&tmp, "sess-rollback-disarmed");
        let path = wt.path.clone();

        let handed_over = {
            let mut rollback = SpawnRollback::new("sess-rollback-disarmed".into());
            rollback.worktree = Some(wt);
            let (worktree, _server) = rollback.into_session();
            worktree
        };

        assert!(
            path.exists(),
            "a session that spawned successfully must keep its worktree"
        );
        assert!(
            handed_over.is_some(),
            "the worktree should be handed to the SessionHandle, not dropped"
        );
    }

    #[test]
    fn rollback_preserves_a_worktree_that_already_has_uncommitted_work() {
        let tmp = TempDir::new().unwrap();
        let wt = worktree_fixture(&tmp, "sess-rollback-dirty");
        let path = wt.path.clone();
        fs::write(path.join("in-progress.txt"), "unsaved").unwrap();

        {
            let mut rollback = SpawnRollback::new("sess-rollback-dirty".into());
            rollback.worktree = Some(wt);
        }

        assert!(
            path.join("in-progress.txt").exists(),
            "rollback must not discard uncommitted work"
        );
    }

    // ---- Restoring an isolated pane ----
    //
    // The failure these guard against is silent: a restored session cuts itself a
    // second worktree, and the one holding the agent's uncommitted work is left
    // with nothing pointing at it.

    fn saved_from(wt: &worktree::Worktree) -> worktree::Saved {
        worktree::Saved {
            repo: wt.repo.to_string_lossy().to_string(),
            path: wt.path.to_string_lossy().to_string(),
            branch: wt.branch.clone(),
            base: wt.base.clone(),
        }
    }

    /// Stands in for `worktree::create` where creating one would be the bug.
    fn create_must_not_be_called(
        _repo: &Path,
        _session_id: &str,
    ) -> Result<worktree::Worktree, String> {
        panic!("a second worktree must not be created while the first is on disk");
    }

    #[test]
    fn a_restored_session_goes_back_into_its_own_worktree() {
        let tmp = TempDir::new().unwrap();
        let wt = worktree_fixture(&tmp, "sess-restore");
        let repo = wt.repo.clone();
        fs::write(wt.path.join("in-progress.txt"), "unsaved").unwrap();

        let chosen = choose_worktree(
            &repo,
            "sess-restore",
            Some(&saved_from(&wt)),
            create_must_not_be_called,
        )
        .expect("an intact worktree should be reused");

        assert_eq!(chosen.path, wt.path);
        assert!(
            chosen.path.join("in-progress.txt").exists(),
            "the restored session must land on the work it left behind"
        );
    }

    #[test]
    fn a_restored_session_gets_a_new_worktree_only_when_the_old_one_is_gone() {
        let tmp = TempDir::new().unwrap();
        let wt = worktree_fixture(&tmp, "sess-clean-exit");
        let repo = wt.repo.clone();
        let saved = saved_from(&wt);
        // Last run ended clean, so cleanup took the worktree with it.
        worktree::remove(&wt).unwrap();

        let base = tmp.path().join("fresh");
        let chosen = choose_worktree(&repo, "sess-clean-exit", Some(&saved), |r, s| {
            worktree::create_with_base_dir(r, s, &base)
        })
        .expect("a vanished worktree should be replaced");

        assert!(chosen.path.exists());
        assert_ne!(chosen.path, wt.path);
    }

    #[test]
    fn an_unusable_worktree_refuses_the_spawn_rather_than_stranding_it() {
        let tmp = TempDir::new().unwrap();
        let wt = worktree_fixture(&tmp, "sess-unusable");
        let repo = wt.repo.clone();

        // On disk, holding work, but not registered with this repo any more.
        let orphan = tmp.path().join("orphan");
        fs::create_dir_all(&orphan).unwrap();
        fs::write(orphan.join("in-progress.txt"), "unsaved").unwrap();
        let saved = worktree::Saved {
            repo: repo.to_string_lossy().to_string(),
            path: orphan.to_string_lossy().to_string(),
            branch: "pantheon/sess-unusable".to_string(),
            base: wt.base.clone(),
        };

        // `Worktree` has no Debug, so `expect_err` is unavailable here.
        let err = match choose_worktree(
            &repo,
            "sess-unusable",
            Some(&saved),
            create_must_not_be_called,
        ) {
            Err(e) => e,
            Ok(_) => panic!("a worktree still on disk must not be silently abandoned"),
        };

        assert!(
            err.contains(&orphan.to_string_lossy().to_string()),
            "the message must name the path so the work can be recovered: {err}"
        );
        assert!(orphan.join("in-progress.txt").exists());
    }

    #[test]
    fn switching_projects_leaves_the_old_project_worktree_alone() {
        let tmp = TempDir::new().unwrap();
        let wt = worktree_fixture(&tmp, "sess-moved");

        // A different repo is now the project; the saved worktree belongs to the
        // old one, which still tracks it.
        let other = tmp.path().join("other");
        fs::create_dir_all(&other).unwrap();
        worktree::init_test_repo(&other).unwrap();

        let base = tmp.path().join("fresh");
        let chosen = choose_worktree(&other, "sess-moved", Some(&saved_from(&wt)), |r, s| {
            worktree::create_with_base_dir(r, s, &base)
        })
        .expect("a session in a new project gets a worktree of that project");

        assert_ne!(chosen.path, wt.path);
        assert!(
            wt.path.exists(),
            "the other project's worktree is untouched"
        );
    }

    // Isolation must fail closed. It used to fall back to the shared project
    // directory and note it with an eprintln! that never reaches the app, so a
    // user who asked for isolation got a session running loose in their project
    // while the UI showed it as isolated — a safety property they explicitly
    // asked for, silently downgraded to nothing.

    /// Stands in for `worktree::create` when a test needs the failure branch.
    /// Injected rather than provoked so the case is deterministic and no real
    /// worktree is created in the user's app-data directory.
    fn create_fails(_repo: &Path, _session_id: &str) -> Result<worktree::Worktree, String> {
        Err("fatal: could not lock ref: File exists".into())
    }

    /// `worktree::Worktree` deliberately has no `Debug`, so `expect_err` cannot be
    /// used on what `resolve_isolation` returns.
    fn expect_refusal(
        result: Result<(PathBuf, Option<worktree::Worktree>), super::SpawnError>,
        context: &str,
    ) -> super::SpawnError {
        match result {
            Ok(_) => panic!("{context}"),
            Err(e) => e,
        }
    }

    #[test]
    fn isolation_requested_but_unavailable_refuses_to_spawn() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        worktree::init_test_repo(&repo).unwrap();

        let err = expect_refusal(
            resolve_isolation(true, "sess-iso-fail", &repo, create_fails),
            "a session that asked for isolation must not start without it",
        );

        assert_eq!(err.kind, SpawnErrorKind::IsolationUnavailable);
        let detail = err.isolation.expect("the frontend needs the cause");
        assert_eq!(detail.reason, IsolationReason::WorktreeCreateFailed);
        assert_eq!(detail.session_id, "sess-iso-fail");
        assert!(
            detail.retryable,
            "a lock failure is transient, so retry must be offered"
        );
        // The underlying git error has to survive to the user, otherwise the
        // dialog can only say that something went wrong.
        assert!(
            detail.detail.contains("could not lock ref"),
            "underlying error must reach the frontend, got {:?}",
            detail.detail
        );
        assert!(
            err.message.contains("not started"),
            "the message must say nothing was spawned, got {:?}",
            err.message
        );
    }

    // The path that did not even log: `repo_root` returning None skipped the
    // whole isolation block and the session ran shared in silence.
    #[test]
    fn isolation_requested_outside_a_repository_refuses_to_spawn() {
        let tmp = TempDir::new().unwrap();
        let plain = tmp.path().join("not-a-repo");
        fs::create_dir_all(&plain).unwrap();

        let err = expect_refusal(
            resolve_isolation(true, "sess-iso-norepo", &plain, |_, _| {
                panic!("must not attempt to create a worktree outside a repository")
            }),
            "no repository means no isolation, so no spawn",
        );

        assert_eq!(err.kind, SpawnErrorKind::IsolationUnavailable);
        let detail = err.isolation.expect("the frontend needs the cause");
        assert_eq!(detail.reason, IsolationReason::NotARepository);
        assert!(
            !detail.retryable,
            "a directory will not become a repository by retrying"
        );
    }

    #[test]
    fn project_repo_check_distinguishes_repo_from_plain_directory() {
        let tmp = TempDir::new().unwrap();
        let plain = tmp.path().join("plain");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&plain).unwrap();
        fs::create_dir_all(&repo).unwrap();
        worktree::init_test_repo(&repo).unwrap();

        assert!(!super::project_is_repo(
            plain.to_string_lossy().into_owned()
        ));
        assert!(super::project_is_repo(repo.to_string_lossy().into_owned()));
    }

    #[test]
    fn isolation_requested_and_available_runs_in_the_worktree() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        worktree::init_test_repo(&repo).unwrap();
        let base = tmp.path().to_path_buf();

        let (cwd, worktree) = resolve_isolation(true, "sess-iso-ok", &repo, |r, s| {
            worktree::create_with_base_dir(r, s, &base)
        })
        .expect("isolation that can be provided must still spawn");

        let wt = worktree.expect("the session must own its worktree for cleanup");
        assert_eq!(cwd, wt.path, "the session must run inside its worktree");
        assert_ne!(cwd, repo, "an isolated session must not run in the project");
        assert!(cwd.exists());
    }

    #[test]
    fn a_session_that_did_not_ask_for_isolation_is_unaffected() {
        let tmp = TempDir::new().unwrap();
        let plain = tmp.path().join("plain");
        fs::create_dir_all(&plain).unwrap();

        // Not a repository, and no worktree may be attempted — an unisolated
        // session must not acquire a git requirement it never had.
        let (cwd, worktree) = resolve_isolation(false, "sess-plain", &plain, |_, _| {
            panic!("must not create a worktree when isolation was not requested")
        })
        .expect("an unisolated session must still spawn");

        assert_eq!(cwd, plain, "it runs in the project directory, as before");
        assert!(worktree.is_none());
    }

    // Pins the wire contract the launcher UI is being built against.
    #[test]
    fn the_isolation_error_serializes_with_the_fields_the_frontend_branches_on() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        worktree::init_test_repo(&repo).unwrap();

        let err = expect_refusal(
            resolve_isolation(true, "sess-wire", &repo, create_fails),
            "isolation must be refused here",
        );
        let json = serde_json::to_value(&err).unwrap();

        assert_eq!(json["kind"], "isolationUnavailable");
        assert!(json["message"].is_string());
        assert_eq!(json["isolation"]["reason"], "worktreeCreateFailed");
        assert_eq!(json["isolation"]["sessionId"], "sess-wire");
        assert_eq!(json["isolation"]["retryable"], true);
        assert!(json["isolation"]["project"].is_string());
        assert!(json["isolation"]["detail"].is_string());

        // An ordinary failure stays distinguishable, so the launcher only offers
        // the isolation choice when isolation is actually what went wrong.
        let ordinary = serde_json::to_value(super::SpawnError::failed("boom")).unwrap();
        assert_eq!(ordinary["kind"], "failed");
        assert_eq!(ordinary["message"], "boom");
        assert!(
            ordinary.get("isolation").is_none(),
            "a non-isolation failure must not carry an isolation payload"
        );
    }

    // A dispatch is only lost in one direction: an Enter sent too early is
    // swallowed silently, while one sent late costs nothing but a pause. Every
    // case below is therefore written from the "hold unless certain" side.
    //
    // `baseline` is the output clock as of the write. Cases where it still equals
    // `last_output` are the target not having reacted yet.

    // Stands in for the output clock as of the write. Kept below the `now` values
    // used here so the cases stay arithmetically honest.
    const BASE: u64 = 100;

    // A payload small enough to add no delivery allowance, so the cases below
    // exercise the quiet/reacted rules against the unscaled base bounds. Size
    // scaling is covered separately further down.
    const SMALL: usize = 0;

    // The payload from the live repro: a ~1900-character dispatch that sat in
    // Codex's composer as "[Pasted Content 1946 chars]", unsubmitted.
    const REPRO: usize = 1946;

    #[test]
    fn holds_below_the_floor() {
        assert!(!ready_to_submit(
            SUBMIT_FLOOR_MS - 1,
            0,
            BASE + 1,
            BASE,
            SMALL
        ));
    }

    // The regression that shipped: a target which stays silent while it buffers a
    // paste has a last-output timestamp predating the write, so "quiet for long
    // enough" was true the instant the floor elapsed and Enter fired straight into
    // the paste. Silence before the target has said anything must not count.
    #[test]
    fn holds_while_a_silent_target_has_not_reacted_to_the_write_yet() {
        // Inside the ceiling window, so this isolates the has-it-reacted rule
        // rather than the backstop that eventually overrides it.
        let now = SUBMIT_FLOOR_MS + 500;
        assert!(now < SUBMIT_CEILING_MS);
        // Stale by design: the target has produced nothing since before the write,
        // so an elapsed-quiet check alone would read this as "finished" and fire.
        assert!(now - BASE >= SUBMIT_QUIET_MS);
        assert!(!ready_to_submit(now, 0, BASE, BASE, SMALL));
    }

    #[test]
    fn submits_once_the_target_has_spoken_and_then_gone_quiet() {
        let now = SUBMIT_FLOOR_MS + SUBMIT_QUIET_MS;
        let last_output = now - SUBMIT_QUIET_MS;
        assert!(last_output != BASE);
        assert!(ready_to_submit(now, 0, last_output, BASE, SMALL));
    }

    #[test]
    fn holds_while_the_target_is_still_producing_output() {
        let now = SUBMIT_FLOOR_MS + 500;
        assert!(!ready_to_submit(now, 0, now - 10, BASE, SMALL));
    }

    #[test]
    fn submits_at_the_ceiling_even_if_the_target_never_speaks() {
        // Backstop for a CLI that echoes nothing at all: without this the
        // has-it-reacted rule would hold the Enter forever.
        assert!(ready_to_submit(SUBMIT_CEILING_MS, 0, BASE, BASE, SMALL));
    }

    #[test]
    fn quiet_is_measured_from_the_last_output_not_from_the_write() {
        let now = SUBMIT_FLOOR_MS + 1_000;
        assert!(ready_to_submit(now, 0, now - SUBMIT_QUIET_MS, BASE, SMALL));
        assert!(!ready_to_submit(
            now,
            0,
            now - (SUBMIT_QUIET_MS - 1),
            BASE,
            SMALL
        ));
    }

    // Size scaling. Both bounds were fixed constants, so a 50-byte prompt and a
    // 50 KB one were given identical windows — the payload is the one input that
    // actually varies between dispatches.

    #[test]
    fn a_small_payload_keeps_the_original_bounds() {
        // Nothing that fit comfortably before may start waiting longer now.
        assert_eq!(submit_floor_ms(SMALL), SUBMIT_FLOOR_MS);
        assert_eq!(submit_ceiling_ms(SMALL), SUBMIT_CEILING_MS);
        // Anything under the floor's worth of bytes is still governed by the floor.
        let below = (SUBMIT_FLOOR_MS * SUBMIT_BYTES_PER_MS) as usize;
        assert_eq!(submit_floor_ms(below), SUBMIT_FLOOR_MS);
    }

    #[test]
    fn the_repro_payload_is_held_past_the_delay_it_was_seen_to_lose_enter_at() {
        // The dispatch that failed live was still arriving after 300 ms, so a
        // payload that size must not be released at 300 ms.
        let floor = submit_floor_ms(REPRO);
        assert!(
            floor > SUBMIT_FLOOR_MS,
            "a {REPRO}-byte payload must outwait the small-payload floor, got {floor}"
        );
        assert!(!ready_to_submit(SUBMIT_FLOOR_MS, 0, BASE + 1, BASE, REPRO));
    }

    // The hole that survived the quiet-detection fix. A pane that was already
    // streaming when the dispatch arrived moves its output clock off `baseline`
    // immediately, with output that has nothing to do with our paste — so the
    // has-it-reacted rule is satisfied by noise. A lull in that unrelated stream
    // then looks exactly like "finished receiving", and before the floor scaled
    // with size it would have fired an Enter into a paste still in delivery.
    #[test]
    fn a_lull_in_an_already_noisy_pane_cannot_release_a_large_paste_early() {
        // Sampled between the two floors, where the old fixed bound would have
        // released and the scaled one still holds. Derived rather than hardcoded
        // so retuning the rate cannot quietly empty this window.
        let now = SUBMIT_FLOOR_MS + (submit_floor_ms(REPRO) - SUBMIT_FLOOR_MS) / 2;
        assert!(now >= SUBMIT_FLOOR_MS && now < submit_floor_ms(REPRO));
        let last_output = now - SUBMIT_QUIET_MS;
        // The two rules that are supposed to protect us both read as satisfied:
        // the target has "reacted", and it has been quiet long enough.
        assert!(last_output != BASE);
        assert!(now - last_output >= SUBMIT_QUIET_MS);
        // Same instant, same clocks: a small payload goes, a large one is held.
        assert!(ready_to_submit(now, 0, last_output, BASE, SMALL));
        assert!(!ready_to_submit(now, 0, last_output, BASE, REPRO));
        // And it does go once the payload could actually have been delivered.
        let after = submit_floor_ms(REPRO) + SUBMIT_QUIET_MS;
        assert!(ready_to_submit(
            after,
            0,
            after - SUBMIT_QUIET_MS,
            BASE,
            REPRO
        ));
    }

    #[test]
    fn the_ceiling_never_expires_while_a_large_payload_is_still_arriving() {
        // The backstop is a fallback from the bug, so it must not reproduce it by
        // firing mid-delivery. It has to outlast the floor for every payload.
        for len in [SMALL, 1, REPRO, 64 * 1024, 8 * 1024 * 1024] {
            assert!(
                submit_ceiling_ms(len) > submit_floor_ms(len),
                "ceiling must outlast the floor at {len} bytes"
            );
        }
    }

    #[test]
    fn the_wait_stays_bounded_however_large_the_payload() {
        // Scaling must not become an unbounded timeout: a pathological prompt
        // still has to release Enter, and dispatch must not hang on it.
        let huge = usize::MAX;
        assert_eq!(delivery_allowance_ms(huge), SUBMIT_DELIVERY_CAP_MS);
        assert_eq!(
            submit_ceiling_ms(huge),
            SUBMIT_CEILING_MS + SUBMIT_DELIVERY_CAP_MS
        );
        assert!(ready_to_submit(
            SUBMIT_CEILING_MS + SUBMIT_DELIVERY_CAP_MS,
            0,
            BASE,
            BASE,
            huge
        ));
    }

    #[test]
    fn only_codex_is_framed_as_a_bracketed_paste() {
        assert!(is_codex("codex"));
        assert!(is_codex("Codex.cmd"));
        assert!(is_codex("CODEX.EXE"));
        // Claude Code already submits reliably and must keep its plain path.
        assert!(!is_codex("claude"));
        assert!(!is_codex("opencode"));
        assert!(!is_codex("powershell.exe"));
    }

    #[test]
    fn is_opencode_normalizes_case_and_windows_suffixes() {
        // The free-model guard keys on this, so every spelling a PATH lookup or
        // a custom command could produce has to be recognised.
        assert!(is_opencode("opencode"));
        assert!(is_opencode("OpenCode"));
        assert!(is_opencode("opencode.cmd"));
        assert!(is_opencode("OPENCODE.EXE"));
        assert!(!is_opencode("opencode-cli"));
        assert!(!is_opencode("codex"));
        assert!(!is_opencode("claude"));
    }

    #[test]
    fn is_agent_cli_recognizes_the_wired_clis_and_excludes_shells() {
        assert!(is_agent_cli("claude"));
        assert!(is_agent_cli("Codex.cmd"));
        assert!(is_agent_cli("OPENCODE.EXE"));
        assert!(is_agent_cli("agy"));
        assert!(!is_agent_cli("powershell.exe"));
        assert!(!is_agent_cli("cmd"));
        assert!(!is_agent_cli("bash"));
    }

    #[test]
    fn validate_human_dispatch_trims_and_requires_both_fields() {
        assert_eq!(
            validate_human_dispatch("  sess-2  ", "  do the thing  ").unwrap(),
            ("sess-2".to_string(), "do the thing".to_string())
        );
        assert!(validate_human_dispatch("", "task").is_err());
        assert!(validate_human_dispatch("sess-2", "   ").is_err());
        assert!(validate_human_dispatch("   ", "").is_err());
    }

    // The token is useless if it never reaches the agent, and each CLI takes it
    // a different way. These pin the three shapes so a config-format change
    // fails here rather than silently at runtime, where the symptom is a
    // session that connects and then 401s on every tool call.

    #[test]
    fn claude_carries_the_token_as_an_authorization_header() {
        let (args, env) = agent_mcp_wiring(
            "claude",
            "sess-tok-claude",
            "http://127.0.0.1:1/mcp",
            Some("secret123"),
            None,
        );
        let path = args
            .iter()
            .position(|a| a == "--mcp-config")
            .map(|i| args[i + 1].clone())
            .expect("claude gets a --mcp-config path");
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(
            body.contains(r#""Authorization":"Bearer secret123""#),
            "{body}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(
                file_mode & 0o777,
                0o600,
                "token file mode was {file_mode:o}"
            );
        }
        assert!(
            env.is_empty(),
            "claude reads the token from its config file"
        );
    }

    #[test]
    fn codex_passes_the_token_by_env_var_name_not_by_value() {
        let (args, env) = agent_mcp_wiring(
            "codex",
            "sess-tok-codex",
            "http://127.0.0.1:1/mcp",
            Some("secret123"),
            None,
        );
        let joined = args.join(" ");
        assert!(
            joined.contains(&format!("bearer_token_env_var={CODEX_TOKEN_ENV}")),
            "{joined}"
        );
        // The whole point: the secret is in the environment, never on the
        // command line, which any local process can read.
        assert!(
            !joined.contains("secret123"),
            "token leaked into argv: {joined}"
        );
        assert!(env.contains(&(CODEX_TOKEN_ENV.to_string(), "secret123".to_string())));
    }

    #[test]
    fn opencode_carries_the_token_as_an_authorization_header() {
        let (_, env) = agent_mcp_wiring(
            "opencode",
            "sess-tok-oc",
            "http://127.0.0.1:1/mcp",
            Some("secret123"),
            None,
        );
        let path = env
            .iter()
            .find(|(k, _)| k == "OPENCODE_CONFIG")
            .map(|(_, v)| v.clone())
            .expect("opencode gets OPENCODE_CONFIG");
        let body = std::fs::read_to_string(path).unwrap();
        assert!(
            body.contains(r#""Authorization":"Bearer secret123""#),
            "{body}"
        );
    }

    #[test]
    fn opencode_runs_standalone_so_its_session_config_is_read() {
        // opencode v2 runs sessions on a shared background service by default,
        // and that service does not read a per-process OPENCODE_CONFIG: the
        // pane would never see its own endpoint or token. `--standalone` gives
        // the pane a private server that does read it.
        let (args, env) = agent_mcp_wiring(
            "opencode",
            "sess-standalone-oc",
            "http://127.0.0.1:1/mcp",
            Some("secret123"),
            None,
        );
        assert_eq!(args, ["--standalone"]);
        assert!(env.iter().any(|(k, _)| k == "OPENCODE_CONFIG"));
    }

    #[test]
    fn opencode_session_file_carries_the_endpoint_and_token_and_no_model() {
        // The model is pinned in the inline layer alone (see the next test),
        // so there is one place that decides it. The file holds what must stay
        // private: the endpoint and its token.
        let (_, env) = agent_mcp_wiring(
            "opencode",
            "sess-model-oc",
            "http://127.0.0.1:1/mcp",
            Some("secret123"),
            Some("ollama/llama3"),
        );
        let path = env
            .iter()
            .find(|(k, _)| k == "OPENCODE_CONFIG")
            .map(|(_, v)| v.clone())
            .expect("opencode gets OPENCODE_CONFIG");
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(config.get("model").is_none(), "{config}");
        assert_eq!(config["mcp"]["pantheon"]["url"], "http://127.0.0.1:1/mcp");
        assert_eq!(
            config["mcp"]["pantheon"]["headers"]["Authorization"],
            "Bearer secret123"
        );
    }

    #[test]
    fn opencode_model_pin_rides_the_inline_layer_that_loads_last() {
        // Measured on v2.3.0. A project's own opencode.json loads after
        // OPENCODE_CONFIG and replaces its `model`. An agent-level model, or a
        // custom default agent that carries one, beats a top-level `model`
        // from every layer. The inline layer loads last, and pinning the
        // model, the default agent and both visible built-in primary agents
        // there held against all of those, which is what `-m` used to do for
        // a pane. The guard judged one model; this keeps the pane on it.
        let (_, env) = agent_mcp_wiring(
            "opencode",
            "sess-pin-oc",
            "http://127.0.0.1:1/mcp",
            Some("secret123"),
            Some(r#" ollama/we"ird "#),
        );
        let inline = env
            .iter()
            .find(|(k, _)| k == "OPENCODE_CONFIG_CONTENT")
            .map(|(_, v)| v.clone())
            .expect("opencode gets an inline model pin");
        let pin: serde_json::Value = serde_json::from_str(&inline).unwrap();
        // Trimmed like the guard trims it, and escaped rather than spliced:
        // the id reaches here from a text field.
        let model = r#"ollama/we"ird"#;
        assert_eq!(pin["model"], model);
        assert_eq!(pin["default_agent"], "build");
        assert_eq!(pin["agents"]["build"]["model"], model);
        assert_eq!(pin["agents"]["plan"]["model"], model);
        // An environment variable is readable more widely than the 0600 file,
        // so the endpoint and token never ride in it.
        assert!(!inline.contains("secret123"), "{inline}");
        assert!(pin.get("mcp").is_none(), "{inline}");
    }

    #[test]
    fn opencode_keeps_its_model_pin_and_standalone_flag_when_the_session_file_cannot_be_written() {
        // A directory sitting where the session file belongs makes the write
        // fail on every platform, without depending on permissions that a
        // privileged test run would ignore.
        // The process id keeps two test runs on one machine, which share the
        // app data directory, from removing each other's blocker.
        let session = &format!("sess-oc-write-fails-{}", std::process::id());
        let dir = super::session_config_dir(session);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("opencode.json")).unwrap();

        let (args, env) = agent_mcp_wiring(
            "opencode",
            session,
            "http://127.0.0.1:1/mcp",
            Some("secret123"),
            Some("ollama/llama3"),
        );
        // The pane loses its MCP wiring, as the other CLIs do on a failed
        // write, so nothing points opencode at a file that is not there.
        assert!(env.iter().all(|(k, _)| k != "OPENCODE_CONFIG"), "{env:?}");
        // It keeps the model the guard judged. Without the pin opencode would
        // start on its config's model or the one it used last, which the
        // free-model guard never saw.
        let inline = env
            .iter()
            .find(|(k, _)| k == "OPENCODE_CONFIG_CONTENT")
            .map(|(_, v)| v.clone())
            .expect("the model pin survives a failed write");
        let pin: serde_json::Value = serde_json::from_str(&inline).unwrap();
        assert_eq!(pin["model"], "ollama/llama3");
        assert_eq!(pin["agents"]["build"]["model"], "ollama/llama3");
        assert_eq!(pin["agents"]["plan"]["model"], "ollama/llama3");
        assert_eq!(args, vec!["--standalone".to_string()]);
        // The token belonged in the file only. It must not fall back into the
        // environment when the file cannot be written.
        assert!(env.iter().all(|(_, v)| !v.contains("secret123")), "{env:?}");

        // With no model there is nothing to pin, so nothing is set at all.
        let (args, env) = agent_mcp_wiring(
            "opencode",
            session,
            "http://127.0.0.1:1/mcp",
            Some("secret123"),
            None,
        );
        assert_eq!(args, vec!["--standalone".to_string()]);
        assert!(env.is_empty(), "{env:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_pane_argv_built_from_the_real_wiring_has_no_model_flag() {
        // The wiring and the launch spec normalize the program name
        // separately. A Windows shim name must reach the opencode case in
        // both, or the pane would get a `-m` that v2 rejects.
        for program in ["opencode", "OpenCode.CMD", "opencode.exe"] {
            let (args, env) = agent_mcp_wiring(
                program,
                "sess-argv-oc",
                "http://127.0.0.1:1/mcp",
                Some("secret123"),
                Some("ollama/llama3"),
            );
            let spec = crate::headless::LaunchSpec::for_session(
                std::path::PathBuf::from("/tmp"),
                program.to_string(),
                Vec::new(),
                Some("ollama/llama3"),
                Some("-m"),
                args,
                env,
                "sess-argv-oc",
                crate::headless::LaunchEndpoint::Dedicated {
                    url: "http://127.0.0.1:1/mcp".to_string(),
                    token: "secret123".to_string(),
                },
            );
            assert_eq!(spec.args, ["--standalone"], "{program}");
            assert_eq!(spec.model_args, ["-m", "ollama/llama3"], "{program}");
        }
    }

    #[test]
    fn opencode_session_config_without_a_model_or_token_stays_loadable() {
        let (args, env) = agent_mcp_wiring(
            "opencode",
            "sess-bare-oc",
            "http://127.0.0.1:1/mcp",
            None,
            None,
        );
        assert_eq!(args, ["--standalone"]);
        assert!(
            !env.iter().any(|(k, _)| k == "OPENCODE_CONFIG_CONTENT"),
            "nothing to pin without a model"
        );
        let path = env
            .iter()
            .find(|(k, _)| k == "OPENCODE_CONFIG")
            .map(|(_, v)| v.clone())
            .expect("opencode gets OPENCODE_CONFIG");
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(config.get("model").is_none(), "{config}");
        assert!(
            config["mcp"]["pantheon"].get("headers").is_none(),
            "{config}"
        );
    }

    #[test]
    fn no_token_means_no_auth_stanza_anywhere() {
        // The shared-endpoint fallback has no per-session secret to present.
        // It must still produce a config the agent can load, not one with an
        // empty or malformed Authorization header.
        let (args, _) = agent_mcp_wiring(
            "claude",
            "sess-tok-none",
            "http://127.0.0.1:1/mcp",
            None,
            None,
        );
        let path = args
            .iter()
            .position(|a| a == "--mcp-config")
            .map(|i| args[i + 1].clone())
            .unwrap();
        let body = std::fs::read_to_string(path).unwrap();
        assert!(!body.contains("Authorization"), "{body}");
        serde_json::from_str::<serde_json::Value>(&body).expect("still valid JSON without a token");

        let (args, env) = agent_mcp_wiring(
            "codex",
            "sess-tok-none2",
            "http://127.0.0.1:1/mcp",
            None,
            None,
        );
        assert!(!args.join(" ").contains("bearer_token_env_var"));
        assert!(env.is_empty());
    }

    #[test]
    fn a_codex_session_sets_an_approval_mode_for_pantheons_server_only() {
        // A Codex pane that stops at its own approval prompt before
        // `complete_task` cannot work unattended (#160). The override must
        // name the one server Pantheon adds: an approval mode for anything
        // else is the owner's to set, not Pantheon's.
        let approve = "mcp_servers.pantheon.default_tools_approval_mode=approve";
        let url = "mcp_servers.pantheon.url=http://127.0.0.1:1/mcp";

        let (with_token, _) = agent_mcp_wiring(
            "codex",
            "sess-approve-codex",
            "http://127.0.0.1:1/mcp",
            Some("secret123"),
            None,
        );
        assert_eq!(
            with_token,
            [
                "-c",
                url,
                "-c",
                approve,
                "-c",
                "mcp_servers.pantheon.bearer_token_env_var=PANTHEON_MCP_TOKEN",
            ]
        );

        // The mode does not depend on the token: a session without one is
        // still a dispatch target.
        let (without_token, _) = agent_mcp_wiring(
            "codex",
            "sess-approve-codex2",
            "http://127.0.0.1:1/mcp",
            None,
            None,
        );
        assert_eq!(without_token, ["-c", url, "-c", approve]);
    }

    #[test]
    fn an_agy_pane_is_wired_through_its_environment_and_one_allow_rule() {
        // agy reads no MCP flag and no per-run file, so its wiring is two
        // variables a bridge reads, plus a session-only rule that lets it
        // call Pantheon's tools without asking. The token must be in neither
        // the arguments nor a file: an argument is readable by every local
        // process, and agy has no file it would read it from.
        let allow = r#"{"permissions":{"allow":["mcp(pantheon/*)"]}}"#;
        for program in ["agy", "AGY.exe"] {
            let (args, env) = agent_mcp_wiring(
                program,
                "sess-argv-agy",
                "http://127.0.0.1:1/mcp",
                Some("secret123"),
                Some("gemini-4-neon-high"),
            );
            assert_eq!(args, ["--settings", allow], "{program}");
            assert_eq!(
                env,
                vec![
                    (
                        "PANTHEON_MCP_URL".to_string(),
                        "http://127.0.0.1:1/mcp".to_string()
                    ),
                    (CODEX_TOKEN_ENV.to_string(), "secret123".to_string()),
                ],
                "{program}"
            );
            let written = std::fs::read_dir(crate::session_config_dir("sess-argv-agy"))
                .map(|entries| entries.count())
                .unwrap_or(0);
            assert_eq!(written, 0, "{program}: nothing is written for an agy pane");

            let spec = crate::headless::LaunchSpec::for_session(
                std::path::PathBuf::from("/tmp"),
                program.to_string(),
                Vec::new(),
                Some("gemini-4-neon-high"),
                Some("--model"),
                args,
                env,
                "sess-argv-agy",
                crate::headless::LaunchEndpoint::Dedicated {
                    url: "http://127.0.0.1:1/mcp".to_string(),
                    token: "secret123".to_string(),
                },
            );
            // The whole command line of the pane: the model and the allow
            // rule, and no secret.
            assert_eq!(
                spec.args,
                ["--model", "gemini-4-neon-high", "--settings", allow],
                "{program}"
            );
            assert_eq!(spec.mcp_args, ["--settings", allow], "{program}");
        }
    }

    #[test]
    fn panes_advertise_a_color_capable_terminal() {
        // Without this the desktop entry's environment reaches the agent with
        // no TERM at all, and a CLI that checks TERM before emitting color
        // emits none: monochrome output in a pane that renders 24-bit fine.
        let cmd = build_command("bash", &[], Path::new("."), &[]);
        assert_eq!(cmd.get_env("TERM").unwrap(), "xterm-256color");
        assert_eq!(cmd.get_env("COLORTERM").unwrap(), "truecolor");
    }

    #[test]
    fn per_session_env_still_overrides_the_terminal_type() {
        // Per-session wiring is applied last on purpose, so a caller that has a
        // reason to declare a different terminal is not silently overruled.
        let extra = vec![("TERM".to_string(), "xterm-kitty".to_string())];
        let cmd = build_command("bash", &[], Path::new("."), &extra);
        assert_eq!(cmd.get_env("TERM").unwrap(), "xterm-kitty");
    }

    // Free-model guard tests: paid id, :free id, both router spellings,
    // local id, empty model.
    #[test]
    fn free_model_guard_refuses_paid_openrouter_id() {
        assert!(is_paid_openrouter_model("openrouter/claude-sonnet-4"));
        assert!(is_paid_openrouter_model("openrouter/gpt-4o"));
        assert!(is_paid_openrouter_model(
            "openrouter/anthropic/claude-3-5-sonnet"
        ));
    }

    #[test]
    fn free_model_guard_allows_free_openrouter_ids() {
        assert!(!is_paid_openrouter_model("openrouter/free"));
        assert!(!is_paid_openrouter_model("openrouter/openrouter/free"));
        assert!(!is_paid_openrouter_model(
            "openrouter/anthropic/claude-3-5-sonnet:free"
        ));
        assert!(!is_paid_openrouter_model("openrouter/any-model:free"));
    }

    #[test]
    fn free_model_guard_allows_local_and_empty_models() {
        assert!(!is_paid_openrouter_model("ollama/llama3"));
        assert!(!is_paid_openrouter_model("llama"));
        assert!(!is_paid_openrouter_model("lmstudio/mistral"));
        assert!(!is_paid_openrouter_model(""));
    }

    #[test]
    fn free_model_guard_ignores_case_in_the_prefix_and_suffix() {
        // OpenRouter resolves ids case-insensitively, so a re-cased id must be
        // judged the same as its lower-case form.
        assert!(is_paid_openrouter_model(
            "OpenRouter/anthropic/claude-3-5-sonnet"
        ));
        assert!(is_paid_openrouter_model("OPENROUTER/GPT-4O"));
        assert!(!is_paid_openrouter_model("OpenRouter/Free"));
        assert!(!is_paid_openrouter_model("OpenRouter/any-model:FREE"));
    }

    #[test]
    fn free_model_guard_judges_the_model_and_not_its_variant() {
        // opencode v2 reads `provider/model#variant`. Everything after the `#`
        // selects a variant of the model and is not part of its id, so a
        // `:free` there says nothing about what the model costs.
        assert!(is_paid_openrouter_model("openrouter/openai/gpt-4o#:free"));
        assert!(is_paid_openrouter_model("openrouter/openai/gpt-4o#free"));
        assert!(is_paid_openrouter_model("openrouter/openai/gpt-4o#x:free"));
        assert!(!is_paid_openrouter_model("openrouter/any-model:free#high"));
        assert!(!is_paid_openrouter_model("openrouter/free#high"));
        assert!(!is_paid_openrouter_model("ollama/llama3#high"));
        assert!(opencode_model_guard(Some("openrouter/openai/gpt-4o#:free")).is_err());
    }

    #[test]
    fn opencode_guard_requires_an_explicit_model() {
        // Without -m opencode falls back to config or its last-used model,
        // neither of which the guard can see, so the launch is refused.
        for missing in [None, Some(""), Some("   "), Some("\t\n")] {
            let err = opencode_model_guard(missing).unwrap_err();
            assert!(err.contains("needs an explicit model"), "{err}");
        }
    }

    #[test]
    fn opencode_guard_refuses_an_id_opencode_would_rewrite() {
        // opencode expands `{env:NAME}` and `{file:path}` inside config values,
        // the inline pin included (observed on v2.3.0: a pinned model of
        // `{env:PM}` ran on whatever PM held). The guard would be judging a
        // placeholder and the pane would start on its expansion, so an id is
        // held to the characters real ids are made of.
        for id in [
            "{env:PM}",
            "{file:~/m}",
            "ollama/{env:PM}",
            "ollama/llama3}",
            "ollama/llama 3",
            "ollama/$(id)",
            "ollama/ll\u{e4}ma",
        ] {
            let err = opencode_model_guard(Some(id)).unwrap_err();
            assert!(err.contains("not allowed in a model id"), "{id}: {err}");
        }
        // Every punctuation mark `opencode models` printed here (-./:_~), plus
        // the variant separator and the usual version marks.
        for id in [
            "llama-small/gemma-4-12B-it-qat-UD-Q4_K_XL",
            "openrouter/meta-llama/llama-3.3-70b-instruct:free",
            "ollama/llama3:latest#high",
            "local/a~b",
            "local/m@v1+x",
            "  ollama/llama3  ",
        ] {
            assert!(opencode_model_guard(Some(id)).is_ok(), "{id}");
        }
    }

    #[test]
    fn opencode_guard_refuses_a_variant_with_no_model_before_it() {
        // `#x` names a variant of no model. Observed on v2.3.0: opencode then
        // ran on a model of its own choosing, which the guard never saw.
        for id in ["#openrouter/openai/gpt-4o", " #high", "#"] {
            let err = opencode_model_guard(Some(id)).unwrap_err();
            assert!(err.contains("needs an explicit model"), "{id}: {err}");
        }
    }

    #[test]
    fn opencode_guard_judges_the_supplied_model() {
        let err = opencode_model_guard(Some("openrouter/gpt-4o")).unwrap_err();
        assert!(err.contains("paid OpenRouter model"), "{err}");
        assert!(opencode_model_guard(Some("openrouter/free")).is_ok());
        assert!(opencode_model_guard(Some("openrouter/x:free")).is_ok());
        assert!(opencode_model_guard(Some("ollama/llama3")).is_ok());
        assert!(opencode_model_guard(Some(" lmstudio/mistral ")).is_ok());
    }

    #[test]
    fn free_model_guard_trims_whitespace_before_check() {
        // A pasted or quoted model id with surrounding whitespace must not be
        // silently downgraded from paid to free.
        assert!(is_paid_openrouter_model(" openrouter/claude-sonnet-4"));
        assert!(is_paid_openrouter_model("openrouter/claude-sonnet-4 "));
        assert!(is_paid_openrouter_model("\topenrouter/gpt-4o\n"));
        // Free-tier with whitespace is still free.
        assert!(!is_paid_openrouter_model(" openrouter/free "));
    }

    #[test]
    fn parse_and_filter_models_drops_paid_openrouter_ids() {
        let raw = "openrouter/free\n\
                    openrouter/gpt-4o\n\
                    openrouter/anthropic/claude-3-5-sonnet:free\n\
                    ollama/llama3\n";
        assert_eq!(
            parse_and_filter_models(raw),
            vec![
                "ollama/llama3",
                "openrouter/anthropic/claude-3-5-sonnet:free",
                "openrouter/free"
            ]
        );
    }

    #[test]
    fn parse_and_filter_models_trims_dedupes_and_sorts() {
        // Blank lines, surrounding whitespace, a duplicate id, and out-of-order
        // input are all things real CLI output can contain; none of them should
        // survive into the launcher's list.
        let raw = "\n  opencode/gpt-oss-120b-free  \nllama-3.1-8b\nllama-3.1-8b\n\topencode/gpt-oss-120b-free\t\n";
        assert_eq!(
            parse_and_filter_models(raw),
            vec!["llama-3.1-8b", "opencode/gpt-oss-120b-free"]
        );
    }

    #[test]
    fn parse_and_filter_models_of_empty_input_is_empty() {
        assert!(parse_and_filter_models("").is_empty());
        assert!(parse_and_filter_models("\n\n   \n").is_empty());
    }

    #[test]
    fn list_models_skips_programs_with_no_list_command() {
        // These must not spawn anything: an empty Ok is returned immediately so
        // the frontend falls back to Custom for CLIs with no list command.
        // codex does have one now (`codex debug models`), so it needs a real
        // binary and is covered via `parse_and_filter_codex_models` instead.
        assert_eq!(
            list_models("claude".to_string()).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            list_models("bash".to_string()).unwrap(),
            Vec::<String>::new()
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_agy_model_listing_reads_ids_and_reports_each_way_it_can_fail() {
        // `sh` stands in for agy, so nothing is written and then executed.
        let sh = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(script);
            cmd
        };

        assert_eq!(
            super::agy_models_from(
                sh(r"printf 'gemini-a\tGemini A\nnot a model line\ngemini-b\tGemini B\n'"),
                "agy models"
            )
            .unwrap(),
            ["gemini-a", "gemini-b"]
        );

        // A listing that fails says so with what agy printed, and offers no
        // models from whatever reached stdout first.
        let failed = super::agy_models_from(
            sh(r"printf 'gemini-a\tGemini A\n'; echo 'not signed in' >&2; exit 3"),
            "agy models",
        )
        .unwrap_err();
        assert_eq!(failed, "'agy models' failed: not signed in");

        // No agy on the machine.
        let missing =
            super::agy_models_from(Command::new("/nonexistent/pantheon-test/agy"), "agy models")
                .unwrap_err();
        assert!(missing.starts_with("'agy models' "), "{missing}");
    }

    /// The shape Claude Code 2.1.341 writes, cut down to the fields read here
    /// plus a few it carries that must be ignored.
    const CLAUDE_CATALOG: &str = r#"{
        "version": 2, "fetchedAt": 1, "staleAt": 2,
        "catalog": {"surface": "cc", "state": {"model": "claude-opus-5-5"}, "config": {
            "id": "x",
            "models": [
                {"id": "claude-opus-5-5", "name": "Opus 5.5", "short_name": "Opus", "section": "main"},
                {"id": "claude-fable-5-2", "name": "Fable 5.2", "runtime": {"a": 1}},
                {"id": "claude-sonnet-5-5", "name": "Sonnet 5.5"},
                {"id": "claude-haiku-5-5", "name": "Haiku 5.5"},
                {"id": "claude-fable-5-1", "name": "Fable 5.1", "section": "overflow"}
            ],
            "provider_alias_targets": {
                "fable": {"default": "claude-fable-5-2", "per_provider": {"gateway": "claude-fable-5"}},
                "haiku": {"default": "claude-haiku-5-5"},
                "opus": {"default": "claude-opus-5-5"},
                "sonnet": {"default": "claude-sonnet-5-5"}
            }
        }}
    }"#;

    fn claude_model(alias: &str, name: &str) -> ClaudeModel {
        ClaudeModel {
            alias: alias.to_string(),
            name: name.to_string(),
        }
    }

    #[test]
    fn parse_claude_model_catalog_names_each_alias_in_catalog_order() {
        assert_eq!(
            parse_claude_model_catalog(CLAUDE_CATALOG),
            vec![
                claude_model("opus", "Opus 5.5"),
                claude_model("fable", "Fable 5.2"),
                claude_model("sonnet", "Sonnet 5.5"),
                claude_model("haiku", "Haiku 5.5"),
            ]
        );
    }

    #[test]
    fn parse_claude_model_catalog_keeps_an_alias_whose_target_is_unlisted_or_unnamed() {
        let raw = r#"{"catalog": {"config": {
            "models": [{"id": "claude-opus-9"}, {"id": "claude-sonnet-9", "name": "  "}],
            "provider_alias_targets": {
                "zeta": {"default": "claude-zeta-1"},
                "sonnet": {"default": "claude-sonnet-9"},
                "opus": {"default": "claude-opus-9"},
                "alpha": {"default": "claude-alpha-1"},
                "empty": {"default": " "},
                "none": {}
            }
        }}}"#;
        assert_eq!(
            parse_claude_model_catalog(raw),
            vec![
                claude_model("opus", "claude-opus-9"),
                claude_model("sonnet", "claude-sonnet-9"),
                claude_model("alpha", "claude-alpha-1"),
                claude_model("zeta", "claude-zeta-1"),
            ]
        );
    }

    #[test]
    fn parse_claude_model_catalog_uses_the_first_listing_of_a_repeated_id() {
        let raw = r#"{"catalog": {"config": {
            "models": [
                {"id": "claude-sonnet-9", "name": "Sonnet 9"},
                {"id": "claude-opus-9", "name": "Opus 9"},
                {"id": "claude-sonnet-9", "name": "Sonnet 9 again"}
            ],
            "provider_alias_targets": {
                "opus": {"default": "claude-opus-9"},
                "sonnet": {"default": "claude-sonnet-9"}
            }
        }}}"#;
        assert_eq!(
            parse_claude_model_catalog(raw),
            vec![
                claude_model("sonnet", "Sonnet 9"),
                claude_model("opus", "Opus 9"),
            ]
        );
    }

    #[test]
    fn parse_claude_model_catalog_drops_aliases_that_are_not_plain_ids() {
        let raw = r#"{"catalog": {"config": {
            "models": [],
            "provider_alias_targets": {
                "--dangerously-skip-permissions": {"default": "m"},
                "two words": {"default": "m"},
                "Opus": {"default": "m"},
                "": {"default": "m"},
                "opus-4.8_x": {"default": "m"}
            }
        }}}"#;
        assert_eq!(
            parse_claude_model_catalog(raw),
            vec![claude_model("opus-4.8_x", "m")]
        );
    }

    #[test]
    fn parse_claude_model_catalog_of_unreadable_input_is_empty() {
        assert!(parse_claude_model_catalog("").is_empty());
        assert!(parse_claude_model_catalog("{not json").is_empty());
        assert!(parse_claude_model_catalog(r#"{"catalog": {}}"#).is_empty());
        assert!(parse_claude_model_catalog(r#"{"catalog": {"config": {}}}"#).is_empty());
        assert!(parse_claude_model_catalog(r#"{"catalog": {"config": []}}"#).is_empty());
        assert!(parse_claude_model_catalog(
            r#"{"catalog": {"config": {"provider_alias_targets": ["opus"]}}}"#
        )
        .is_empty());
    }

    #[test]
    fn parse_claude_model_catalog_skips_entries_that_do_not_fit() {
        let raw = r#"{"catalog": {"config": {
            "models": [
                {"name": "no id"},
                "a section marker",
                {"id": "claude-opus-9", "name": "Opus 9"},
                {"id": "claude-haiku-9", "name": 9}
            ],
            "provider_alias_targets": {
                "opus": {"default": "claude-opus-9"},
                "haiku": {"default": "claude-haiku-9"},
                "sonnet": "claude-sonnet-9",
                "fable": {"default": 7}
            }
        }}}"#;
        assert_eq!(
            parse_claude_model_catalog(raw),
            vec![
                claude_model("opus", "Opus 9"),
                claude_model("haiku", "claude-haiku-9"),
            ]
        );
    }

    #[test]
    fn claude_models_in_reads_the_newest_cli_catalog_and_skips_other_surfaces() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache").join("model-catalog");
        std::fs::create_dir_all(&cache).unwrap();
        let older = r#"{"catalog": {"config": {"models": [{"id": "a", "name": "Old 1"}],
            "provider_alias_targets": {"opus": {"default": "a"}}}}}"#;
        let stamp = |name: &str, body: &str, age_secs: u64| {
            let path = cache.join(name);
            std::fs::write(&path, body).unwrap();
            let when = std::time::SystemTime::now() - Duration::from_secs(age_secs);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        };
        stamp("acct-one-cc.json", older, 3600);
        stamp("acct-two-cc.json", CLAUDE_CATALOG, 60);
        // Newer than both, but not the CLI's catalog.
        stamp("acct-two-ccd.json", older, 1);
        stamp("published-abc.json", older, 1);
        stamp("acct-two-cc.badges.json", older, 1);

        let models = claude_models_in(dir.path());
        assert_eq!(models.first(), Some(&claude_model("opus", "Opus 5.5")));
        assert_eq!(models.len(), 4);
    }

    #[test]
    fn claude_models_in_breaks_a_write_time_tie_by_path() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache").join("model-catalog");
        std::fs::create_dir_all(&cache).unwrap();
        let when = std::time::SystemTime::now() - Duration::from_secs(120);
        for (name, model) in [("b-cc.json", "From B"), ("a-cc.json", "From A")] {
            let path = cache.join(name);
            let body = format!(
                r#"{{"catalog": {{"config": {{"models": [{{"id": "m", "name": "{model}"}}],
                    "provider_alias_targets": {{"opus": {{"default": "m"}}}}}}}}}}"#
            );
            std::fs::write(&path, body).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
        assert_eq!(
            claude_models_in(dir.path()),
            vec![claude_model("opus", "From B")]
        );
    }

    #[test]
    fn claude_models_in_skips_an_oversized_catalog_and_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache").join("model-catalog");
        std::fs::create_dir_all(&cache).unwrap();
        let catalog = |name: &str| {
            format!(
                r#"{{"catalog": {{"config": {{"models": [{{"id": "m", "name": "{name}"}}],
                    "provider_alias_targets": {{"opus": {{"default": "m"}}}}}}}}}}"#
            )
        };
        // Valid JSON, one byte over the cap once padded, and the newest file.
        let mut oversized = catalog("Too Big");
        let padding = CLAUDE_CATALOG_MAX_BYTES as usize + 1 - oversized.len();
        oversized.push_str(&" ".repeat(padding));
        std::fs::write(cache.join("z-big-cc.json"), oversized).unwrap();
        // A directory with a catalog's name is not a catalog.
        std::fs::create_dir(cache.join("zz-dir-cc.json")).unwrap();

        let small = cache.join("a-small-cc.json");
        std::fs::write(&small, catalog("Small")).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&small)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
            .unwrap();

        assert_eq!(
            claude_models_in(dir.path()),
            vec![claude_model("opus", "Small")]
        );

        // With only the oversized file and the directory left, there are no names.
        std::fs::remove_file(&small).unwrap();
        assert!(claude_models_in(dir.path()).is_empty());
    }

    #[test]
    fn claude_config_dir_from_prefers_the_override_then_the_home_directory() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| std::ffi::OsString::from(value))
            }
        };
        assert_eq!(
            claude_config_dir_from(
                env(&[
                    ("CLAUDE_CONFIG_DIR", "/elsewhere"),
                    ("HOME", "/home/someone")
                ]),
                false
            ),
            Some(PathBuf::from("/elsewhere"))
        );
        // An empty override is no override.
        assert_eq!(
            claude_config_dir_from(
                env(&[("CLAUDE_CONFIG_DIR", ""), ("HOME", "/home/someone")]),
                false
            ),
            Some(Path::new("/home/someone").join(".claude"))
        );
        // Each platform reads its own home variable and ignores the other's.
        let both: &[(&str, &str)] = &[("HOME", "/unix-home"), ("USERPROFILE", "/windows-home")];
        assert_eq!(
            claude_config_dir_from(env(both), false),
            Some(Path::new("/unix-home").join(".claude"))
        );
        assert_eq!(
            claude_config_dir_from(env(both), true),
            Some(Path::new("/windows-home").join(".claude"))
        );
        assert_eq!(
            claude_config_dir_from(env(&[("HOME", "/unix-home")]), true),
            None
        );
        assert_eq!(claude_config_dir_from(env(&[("HOME", "")]), false), None);
        assert_eq!(claude_config_dir_from(env(&[]), false), None);
    }

    #[test]
    fn claude_uses_another_provider_reads_the_provider_switches() {
        let none: [(&str, &str); 0] = [];
        assert!(!claude_uses_another_provider(none));
        assert!(!claude_uses_another_provider([
            ("HOME", "/home/someone"),
            ("ANTHROPIC_API_KEY", "set"),
            ("CLAUDE_CONFIG_DIR", "/elsewhere"),
            ("CLAUDE_CODE_USE_BEDROCK", "0"),
            ("CLAUDE_CODE_USE_VERTEX", " false "),
            ("CLAUDE_CODE_USE_FOUNDRY", ""),
            ("ANTHROPIC_BASE_URL", "  "),
            // Same prefix, not a provider.
            ("CLAUDE_CODE_USE_POWERSHELL_TOOL", "1"),
        ]));
        for (key, value) in [
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("CLAUDE_CODE_USE_VERTEX", "true"),
            ("CLAUDE_CODE_USE_FOUNDRY", "1"),
            ("CLAUDE_CODE_USE_GATEWAY", "yes"),
            ("ANTHROPIC_BASE_URL", "https://gateway.example"),
        ] {
            assert!(
                claude_uses_another_provider([("HOME", "/home/someone"), (key, value)]),
                "{key}={value} should count as another provider"
            );
        }
    }

    #[test]
    fn claude_models_in_is_empty_without_a_cache() {
        let dir = tempfile::tempdir().unwrap();
        assert!(claude_models_in(dir.path()).is_empty());
        std::fs::create_dir_all(dir.path().join("cache").join("model-catalog")).unwrap();
        assert!(claude_models_in(dir.path()).is_empty());
    }

    #[test]
    fn parse_and_filter_codex_models_keeps_list_entries_ordered_by_priority() {
        let raw = r#"{"models":[
            {"slug":"gpt-reserve","display_name":"hidden","visibility":"hide","priority":3},
            {"slug":"gpt-5.6-sol","visibility":"list","priority":6},
            {"slug":"gpt-6-astra","visibility":"list","priority":1,"supported_reasoning_levels":[{"effort":"low"}]},
            {"slug":"gpt-test-unranked","visibility":"list"}
        ]}"#;
        assert_eq!(
            parse_and_filter_codex_models(raw).unwrap(),
            vec!["gpt-6-astra", "gpt-5.6-sol", "gpt-test-unranked"]
        );
    }

    #[test]
    fn parse_and_filter_codex_models_rejects_malformed_json() {
        assert!(parse_and_filter_codex_models("{not json").is_err());
        assert!(parse_and_filter_codex_models("").is_err());
    }

    // `run_with_timeout` is exercised directly with real child processes
    // (rather than only through `list_models`, which is pinned to the
    // literal program name "opencode") so the timeout and concurrent-read
    // behaviour is covered without needing an `opencode` binary on PATH.
    // `sh` makes these Unix-only.

    #[test]
    #[cfg(unix)]
    fn run_with_timeout_kills_a_child_that_closes_its_pipes_but_keeps_running() {
        // Closes stdout and stderr immediately, then sleeps far longer than
        // the timeout below. A timeout that only bounded reading the (now
        // closed, immediately-EOF) pipes would let this sleep run to
        // completion instead of killing it.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec >/dev/null 2>&1; sleep 5"]);
        let started = Instant::now();
        let err = run_with_timeout(cmd, Duration::from_millis(200)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        // Killed at the deadline, not left to run out its 5s sleep.
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}, should have been killed well before the child's sleep finished",
            started.elapsed()
        );
    }

    #[test]
    #[cfg(unix)]
    fn run_with_timeout_drains_a_full_stderr_without_stalling_stdout() {
        // Writes 200000 bytes to stderr (comfortably past a pipe's default
        // buffer size) before writing to stdout and exiting. Reading stdout
        // to EOF first (the sequential-read bug this replaces) would block
        // forever here: the child cannot finish (and so cannot close stdout)
        // until its stderr write is drained, which a sequential reader never
        // gets to until stdout already closed.
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "head -c 200000 /dev/zero | tr '\\0' 'e' 1>&2; printf out",
        ]);
        let started = Instant::now();
        let (status, out, err) = run_with_timeout(cmd, Duration::from_secs(10)).unwrap();
        assert!(status.success());
        assert_eq!(out, "out");
        assert_eq!(err.len(), 200_000);
        assert!(err.chars().all(|c| c == 'e'));
        // Finished on its own long before the generous timeout above; this
        // guards against a regression back to a stall that only the timeout
        // would eventually break.
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}, should have completed almost immediately",
            started.elapsed()
        );
    }

    #[test]
    #[cfg(unix)]
    fn run_with_timeout_is_bounded_even_when_a_descendant_outlives_the_child() {
        // The shell backgrounds `sleep 2` (which inherits the piped stdout
        // and stderr) and then exits immediately itself. try_wait sees the
        // shell exit almost instantly, well inside the timeout, but the
        // sleep process is still holding the write end of both pipes open:
        // a plain `read_to_string`/thread join would then block for the
        // sleep's remaining 2s, not the shell's near-zero runtime. The
        // deadline on collecting output is what has to catch this, since the
        // process-exit deadline above already passed.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 2 & exit 0"]);
        let started = Instant::now();
        let err = run_with_timeout(cmd, Duration::from_millis(200)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "took {:?}, should have returned around the 200ms deadline, \
             not waited out the backgrounded sleep",
            started.elapsed()
        );
    }

    /// The backend's launch table must say the same thing as the frontend's.
    ///
    /// Duplication the backend cannot avoid: an approved request has to be
    /// launched without trusting a caller-supplied program, so the three hosts
    /// are named in Rust, while a manual launch still comes from the
    /// frontend's `SESSION_TYPES`. Two tables that disagree would launch the
    /// same requested host two different ways depending on how it was started,
    /// and nothing else in either build would notice. `include_str!` is what
    /// makes this a compile-time dependency: move or rename that file and this
    /// stops building rather than silently passing.
    #[test]
    fn requested_host_matches_frontend_definitions() {
        const IPC_TS: &str = include_str!("../../src/lib/ipc.ts");

        fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
            let start = line.find(&format!("{name}: \""))? + name.len() + 3;
            let rest = &line[start..];
            Some(&rest[..rest.find('"')?])
        }

        let mut seen: Vec<String> = Vec::new();
        for line in IPC_TS.lines() {
            let Some(id) = field(line, "id") else {
                continue;
            };
            let Some(program) = field(line, "program") else {
                continue;
            };
            match requested_host(id) {
                Some((expected_program, expected_args, expected_flag)) => {
                    assert_eq!(
                        program, expected_program,
                        "{id}: frontend launches '{program}', backend launches '{expected_program}'"
                    );
                    assert_eq!(
                        field(line, "modelFlag"),
                        Some(expected_flag),
                        "{id}: the two disagree about how a model is passed"
                    );
                    assert!(
                        line.contains("args: []"),
                        "{id}: the frontend passes fixed arguments the backend does not"
                    );
                    assert!(
                        expected_args.is_empty(),
                        "{id}: the backend passes fixed arguments the frontend does not"
                    );
                    seen.push(id.to_string());
                }
                None => assert!(
                    !crate::mcp::REQUESTABLE_KINDS.contains(&id),
                    "{id} is requestable but has no backend launch definition"
                ),
            }
        }

        // Both directions: every requestable kind was actually found in the
        // frontend file, so a parse that silently matched nothing still fails.
        for kind in crate::mcp::REQUESTABLE_KINDS {
            assert!(
                seen.iter().any(|id| id == kind),
                "{kind} is requestable but absent from SESSION_TYPES"
            );
        }
        assert!(
            requested_host("shell").is_none(),
            "a plain shell is not a requestable agent host"
        );
    }
}
