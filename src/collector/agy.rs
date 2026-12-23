use super::{
    abbrev_path, context_window_for_model, process, rate_limit, redact_secrets,
    sanitize_terminal_text, AgentCollector, SharedProcessData,
};
use crate::model::{
    AgentSession, ChatMessage, ChatRole, ChildProcess, FileAccess, FileOp, LaunchSurface,
    RateLimitInfo, SessionStatus, SubAgent, ToolCall, MAX_CHAT_MESSAGES, MAX_FILE_ACCESSES,
};
use chrono::DateTime;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicU32, Ordering},
    mpsc::{self, Receiver, Sender},
    Arc,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Poll `agy usage --json` at most once per 60 seconds in the background.
const AGY_QUOTA_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// Hard timeout for a single `agy usage --json` invocation.
const AGY_QUOTA_TIMEOUT: Duration = Duration::from_secs(10);

/// Max token/context history entries kept per session.
const MAX_HISTORY_LEN: usize = 200;

/// Max tool calls retained per session.
const MAX_TOOL_CALLS: usize = 200;

/// AGY subcommands that are management/utility commands rather than interactive
/// or prompt-execution agent sessions.
const NON_SESSION_SUBCOMMANDS: &[&str] = &[
    "acp",
    "agent",
    "agents",
    "changelog",
    "conversations",
    "help",
    "install",
    "login",
    "logout",
    "mcp",
    "mic-serve",
    "models",
    "plugin",
    "plugins",
    "remote-control",
    "server",
    "update",
    "usage",
];

#[derive(Debug, Default)]
struct ProcessOpenPaths {
    cwd: Option<PathBuf>,
    paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastStepKind {
    None,
    UserInput,
    PlannerToolCalls,
    PlannerText,
    ToolResult,
}

#[derive(Debug, Clone)]
struct TranscriptState {
    started_at_ms: u64,
    last_event_ms: u64,
    model: String,
    effort: String,
    total_input_tokens: u64,
    total_output_tokens: u64,
    total_cache_read: u64,
    last_context_tokens: u64,
    turn_count: u32,
    compaction_count: u32,
    token_history: Vec<u64>,
    context_history: Vec<u64>,
    initial_prompt: String,
    first_assistant_text: String,
    chat_messages: Vec<ChatMessage>,
    tool_calls: Vec<ToolCall>,
    file_accesses: Vec<FileAccess>,
    subagents: Vec<SubAgent>,
    current_tasks: Vec<String>,
    pending_since_ms: u64,
    thinking_since_ms: u64,
    last_step_kind: LastStepKind,
}

impl Default for TranscriptState {
    fn default() -> Self {
        Self {
            started_at_ms: 0,
            last_event_ms: 0,
            model: String::new(),
            effort: String::new(),
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cache_read: 0,
            last_context_tokens: 0,
            turn_count: 0,
            compaction_count: 0,
            token_history: Vec::new(),
            context_history: Vec::new(),
            initial_prompt: String::new(),
            first_assistant_text: String::new(),
            chat_messages: Vec::new(),
            tool_calls: Vec::new(),
            file_accesses: Vec::new(),
            subagents: Vec::new(),
            current_tasks: Vec::new(),
            pending_since_ms: 0,
            thinking_since_ms: 0,
            last_step_kind: LastStepKind::None,
        }
    }
}

struct TranscriptCacheEntry {
    path: PathBuf,
    offset: u64,
    partial_line: String,
    state: TranscriptState,
}

struct AgyQuotaPoller {
    cached: Vec<RateLimitInfo>,
    in_flight: bool,
    child_pid: Arc<AtomicU32>,
    last_started: Option<Instant>,
    tx: Sender<Option<Vec<RateLimitInfo>>>,
    rx: Receiver<Option<Vec<RateLimitInfo>>>,
}

impl AgyQuotaPoller {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let cached = rate_limit::read_agy_cache();
        Self {
            cached,
            in_flight: false,
            child_pid: Arc::new(AtomicU32::new(0)),
            last_started: None,
            tx,
            rx,
        }
    }

    fn drain(&mut self) {
        while let Ok(result) = self.rx.try_recv() {
            self.in_flight = false;
            if let Some(limits) = result {
                if !limits.is_empty() {
                    rate_limit::write_agy_cache(&limits);
                    self.cached = limits;
                }
            }
        }
    }

    fn poll(&mut self, enabled: bool, force: bool) {
        self.drain();

        if !enabled || self.in_flight {
            return;
        }

        let due = force
            || self
                .last_started
                .is_none_or(|started| started.elapsed() >= AGY_QUOTA_POLL_INTERVAL);
        if !due {
            return;
        }

        self.in_flight = true;
        self.last_started = Some(Instant::now());
        let tx = self.tx.clone();
        let child_pid = self.child_pid.clone();
        std::thread::spawn(move || {
            let limits = fetch_agy_usage(Some(child_pid));
            let _ = tx.send(limits);
        });
    }

    fn is_pending_initial(&self) -> bool {
        self.in_flight && self.cached.is_empty()
    }

    fn cached_limits(&self) -> Vec<RateLimitInfo> {
        self.cached.clone()
    }
}

impl Drop for AgyQuotaPoller {
    fn drop(&mut self) {
        let pid = self.child_pid.swap(0, Ordering::SeqCst);
        kill_child_pid(pid);
    }
}

/// Collector for Google Antigravity CLI (`agy`) sessions and account quota.
///
/// Discovery strategy:
/// 1. Find running `agy` processes from `SharedProcessData` (excluding management
///    subcommands and abtop's own child processes).
/// 2. Map PID -> cwd and open files (`/proc/{pid}/fd` on Linux, `proc_pidinfo`
///    on macOS, `lsof` on other Unix).
/// 3. Extract `(config_root, conversation_id)` from open `presence/<uuid>.lock`
///    or `conversations/<uuid>.db` descriptors.
/// 4. Incrementally parse `{config_root}/brain/{conversation_id}/.system_generated/logs/transcript.jsonl`.
/// 5. Poll `agy usage --json` in a background thread (with disk cache) for
///    5-hour and weekly quota windows.
pub struct AgyCollector {
    transcript_cache: HashMap<String, TranscriptCacheEntry>,
    git_branch_cache: HashMap<String, String>,
    agy_version: Option<String>,
    quota_poller: AgyQuotaPoller,
    discovered_dirs: Vec<PathBuf>,
}

impl Default for AgyCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl AgyCollector {
    pub fn new() -> Self {
        Self {
            transcript_cache: HashMap::new(),
            git_branch_cache: HashMap::new(),
            agy_version: None,
            quota_poller: AgyQuotaPoller::new(),
            discovered_dirs: Vec::new(),
        }
    }

    fn resolve_version(&mut self) -> String {
        if let Some(ref v) = self.agy_version {
            return v.clone();
        }
        let version = Command::new("agy")
            .arg("--version")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        self.agy_version = Some(version.clone());
        version
    }

    fn collect_sessions(&mut self, shared: &SharedProcessData) -> Vec<AgentSession> {
        let self_pid = std::process::id();
        let agy_pids = find_agy_pids(&shared.process_info, self_pid);

        let default_root = default_agy_config_dir();
        let agy_present = !agy_pids.is_empty()
            || default_root.as_ref().is_some_and(|p| p.is_dir());
        self.quota_poller.poll(agy_present, false);

        if agy_pids.is_empty() {
            self.discovered_dirs.clear();
            return Vec::new();
        }

        let open_paths_map = map_pid_to_open_paths(&agy_pids);
        let version = self.resolve_version();

        if shared.slow_tick {
            self.git_branch_cache.clear();
        }

        let mut sessions = Vec::new();
        let mut live_conversation_ids = HashSet::new();
        let mut seen_roots = std::collections::BTreeSet::new();
        let now_ms = current_time_ms();

        for pid in agy_pids {
            let Some(proc_info) = shared.process_info.get(&pid) else {
                continue;
            };
            let open_paths = open_paths_map.get(&pid);

            let (inferred_root, conversation_id) = open_paths
                .map(|op| extract_session_identity(&op.paths))
                .unwrap_or((None, None));

            let config_root_path = inferred_root
                .or_else(|| default_root.clone())
                .unwrap_or_else(|| PathBuf::from(".gemini/antigravity-cli"));
            seen_roots.insert(config_root_path.clone());

            let cwd = open_paths
                .and_then(|op| op.cwd.as_ref())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();

            let project_name = if cwd.is_empty() {
                "agy".to_string()
            } else {
                process::last_path_segment(&cwd)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&cwd)
                    .to_string()
            };

            let git_branch = if cwd.is_empty() {
                String::new()
            } else if let Some(cached) = self.git_branch_cache.get(&cwd) {
                cached.clone()
            } else {
                let branch = read_git_branch(&cwd);
                self.git_branch_cache.insert(cwd.clone(), branch.clone());
                branch
            };

            // Collect child processes (with cycle guard)
            let mut children = Vec::new();
            let mut stack: Vec<u32> = shared.children_map.get(&pid).cloned().unwrap_or_default();
            let mut visited = HashSet::new();
            while let Some(cpid) = stack.pop() {
                if !visited.insert(cpid) {
                    continue;
                }
                if let Some(cproc) = shared.process_info.get(&cpid) {
                    let port = shared.ports.get(&cpid).and_then(|v| v.first().copied());
                    children.push(ChildProcess {
                        pid: cpid,
                        command: cproc.command.clone(),
                        mem_kb: cproc.rss_kb,
                        port,
                    });
                }
                if let Some(grandchildren) = shared.children_map.get(&cpid) {
                    stack.extend(grandchildren);
                }
            }

            let has_active_child = process::has_active_descendant(
                pid,
                &shared.children_map,
                &shared.process_info,
                5.0,
            );

            let (session_id, state, mtime_age_secs) = if let Some(cid) = conversation_id {
                live_conversation_ids.insert(cid.clone());
                let transcript_path = config_root_path
                    .join("brain")
                    .join(&cid)
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl");
                let mtime_age = file_mtime_age_secs(&transcript_path);
                let state = self.parse_transcript_incremental(&cid, &transcript_path);
                (cid, state, mtime_age)
            } else {
                (format!("pid-{}", pid), TranscriptState::default(), None)
            };

            let status = derive_session_status(
                &state,
                mtime_age_secs,
                proc_info.cpu_pct,
                has_active_child,
            );

            let current_tasks = if !state.current_tasks.is_empty() && status.is_active() {
                state.current_tasks.clone()
            } else if matches!(status, SessionStatus::Thinking) {
                vec!["thinking...".to_string()]
            } else if matches!(status, SessionStatus::Executing) {
                if state.current_tasks.is_empty() {
                    vec!["executing...".to_string()]
                } else {
                    state.current_tasks.clone()
                }
            } else {
                vec!["waiting for user input".to_string()]
            };

            let model = if state.model.is_empty() {
                "-".to_string()
            } else {
                state.model.clone()
            };
            let context_window = agy_context_window(&model, state.last_context_tokens);
            let context_percent = if context_window > 0 && state.last_context_tokens > 0 {
                ((state.last_context_tokens as f64 / context_window as f64) * 100.0)
                    .clamp(0.0, 100.0)
            } else {
                0.0
            };

            let started_at = if state.started_at_ms > 0 {
                state.started_at_ms
            } else {
                now_ms
            };

            sessions.push(AgentSession {
                agent_cli: "agy",
                launch_surface: LaunchSurface::Cli,
                pid,
                session_id,
                cwd,
                project_name,
                started_at,
                status,
                model,
                effort: state.effort,
                context_percent,
                total_input_tokens: state.total_input_tokens,
                total_output_tokens: state.total_output_tokens,
                total_cache_read: state.total_cache_read,
                total_cache_create: 0,
                turn_count: state.turn_count,
                current_tasks,
                mem_mb: proc_info.rss_kb / 1024,
                version: version.clone(),
                git_branch,
                git_added: 0,
                git_modified: 0,
                token_history: state.token_history,
                context_history: state.context_history,
                compaction_count: state.compaction_count,
                context_window,
                subagents: state.subagents,
                mem_file_count: 0,
                mem_line_count: 0,
                children,
                initial_prompt: state.initial_prompt,
                first_assistant_text: state.first_assistant_text,
                chat_messages: state.chat_messages,
                tool_calls: state.tool_calls,
                pending_since_ms: state.pending_since_ms,
                thinking_since_ms: state.thinking_since_ms,
                file_accesses: state.file_accesses,
                config_root: abbrev_path(&config_root_path),
            });
        }

        // Drop transcript cache entries for conversations no longer owned by live PIDs
        self.transcript_cache
            .retain(|cid, _| live_conversation_ids.contains(cid));
        self.discovered_dirs = seen_roots.into_iter().collect();

        sessions.sort_by_key(|s| std::cmp::Reverse(s.started_at));
        sessions
    }

    fn parse_transcript_incremental(
        &mut self,
        conversation_id: &str,
        path: &Path,
    ) -> TranscriptState {
        let Ok(meta) = fs::metadata(path) else {
            return self
                .transcript_cache
                .get(conversation_id)
                .map(|e| e.state.clone())
                .unwrap_or_default();
        };
        let file_len = meta.len();

        let entry = self
            .transcript_cache
            .entry(conversation_id.to_string())
            .or_insert_with(|| TranscriptCacheEntry {
                path: path.to_path_buf(),
                offset: 0,
                partial_line: String::new(),
                state: TranscriptState::default(),
            });

        // Reset on file path change or file shrink (compaction / restart)
        if entry.path != path || file_len < entry.offset {
            entry.path = path.to_path_buf();
            entry.offset = 0;
            entry.partial_line.clear();
            entry.state = TranscriptState::default();
        }

        if file_len == entry.offset {
            return entry.state.clone();
        }

        let Ok(mut file) = File::open(path) else {
            return entry.state.clone();
        };
        if file.seek(SeekFrom::Start(entry.offset)).is_err() {
            return entry.state.clone();
        }

        let mut buf = Vec::new();
        let Ok(bytes_read) = file.read_to_end(&mut buf) else {
            return entry.state.clone();
        };
        entry.offset += bytes_read as u64;

        let chunk = String::from_utf8_lossy(&buf);
        let mut combined = String::with_capacity(entry.partial_line.len() + chunk.len());
        combined.push_str(&entry.partial_line);
        combined.push_str(&chunk);
        entry.partial_line.clear();

        let ends_with_newline = combined.ends_with('\n');
        let mut lines: Vec<&str> = combined.split('\n').collect();
        if !ends_with_newline {
            if let Some(tail) = lines.pop() {
                entry.partial_line = tail.to_string();
            }
        }

        for line in lines {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            apply_transcript_line(&mut entry.state, trimmed);
        }

        entry.state.clone()
    }
}

impl AgentCollector for AgyCollector {
    fn collect(&mut self, shared: &SharedProcessData) -> Vec<AgentSession> {
        self.collect_sessions(shared)
    }

    fn live_rate_limits(&self) -> Vec<RateLimitInfo> {
        self.quota_poller.cached_limits()
    }

    fn has_pending_rate_limits(&self) -> bool {
        self.quota_poller.is_pending_initial()
    }

    fn drain_rate_limits(&mut self) {
        self.quota_poller.drain();
    }

    fn force_refresh(&mut self) {
        let enabled = !self.discovered_dirs.is_empty()
            || default_agy_config_dir().is_some_and(|p| p.is_dir());
        self.quota_poller.poll(enabled, true);
    }

    fn discovered_config_dirs(&self) -> Vec<PathBuf> {
        self.discovered_dirs.clone()
    }
}

// ── Quota parsing (`agy usage --json`) ───────────────────────────────────────

#[derive(Debug, Deserialize)]
struct AgyUsageResponse {
    #[serde(default)]
    status: String,
    #[serde(default)]
    command: Option<AgyUsageCommand>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageCommand {
    #[serde(default)]
    data: Option<AgyUsageData>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageData {
    #[serde(default)]
    groups: Vec<AgyUsageGroup>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageGroup {
    #[serde(default)]
    name: String,
    #[serde(default)]
    buckets: Vec<AgyUsageBucket>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageBucket {
    #[serde(default)]
    id: String,
    #[serde(default)]
    window: String,
    #[serde(default)]
    remaining_fraction: Option<f64>,
    #[serde(default)]
    reset_time: Option<String>,
}

/// Parse the JSON stdout of `agy usage --json` into `RateLimitInfo` entries.
pub(crate) fn parse_agy_usage_json(raw: &str, now_secs: u64) -> Vec<RateLimitInfo> {
    let Ok(resp) = serde_json::from_str::<AgyUsageResponse>(raw) else {
        return Vec::new();
    };
    if !resp.status.is_empty() && !resp.status.eq_ignore_ascii_case("SUCCESS") {
        return Vec::new();
    }
    let Some(groups) = resp.command.and_then(|c| c.data).map(|d| d.groups) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for group in groups {
        let source = classify_usage_group(&group);
        let mut info = RateLimitInfo {
            source,
            updated_at: Some(now_secs),
            ..Default::default()
        };

        for bucket in &group.buckets {
            let Some(remaining) = bucket.remaining_fraction else {
                continue;
            };
            let used_pct = ((1.0 - remaining) * 100.0).clamp(0.0, 100.0);
            let resets_at = bucket
                .reset_time
                .as_deref()
                .and_then(parse_rfc3339_secs);

            let win = bucket.window.to_ascii_lowercase();
            let id = bucket.id.to_ascii_lowercase();
            if win == "5h" || id.ends_with("-5h") {
                info.five_hour_pct = Some(used_pct);
                info.five_hour_resets_at = resets_at;
                info.five_hour_window_minutes = Some(300);
            } else if win == "weekly" || win == "7d" || id.ends_with("-weekly") {
                info.seven_day_pct = Some(used_pct);
                info.seven_day_resets_at = resets_at;
                info.seven_day_window_minutes = Some(10_080);
            }
        }

        if info.five_hour_pct.is_some() || info.seven_day_pct.is_some() {
            out.push(info);
        }
    }

    out
}

fn classify_usage_group(group: &AgyUsageGroup) -> String {
    let name = group.name.to_ascii_lowercase();
    let has_gemini_id = group
        .buckets
        .iter()
        .any(|b| b.id.to_ascii_lowercase().starts_with("gemini"));
    let has_3p_id = group
        .buckets
        .iter()
        .any(|b| b.id.to_ascii_lowercase().starts_with("3p"));

    if has_gemini_id || name.contains("gemini") {
        "agy".to_string()
    } else if has_3p_id || name.contains("claude") || name.contains("gpt") || name.contains("third")
    {
        "agy-3p".to_string()
    } else {
        let slug: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(8)
            .collect();
        if slug.is_empty() {
            "agy".to_string()
        } else {
            format!("agy-{}", slug)
        }
    }
}

fn fetch_agy_usage(pid_slot: Option<Arc<AtomicU32>>) -> Option<Vec<RateLimitInfo>> {
    let mut child = Command::new("agy")
        .args(["usage", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let pid = child.id();
    if let Some(ref slot) = pid_slot {
        slot.store(pid, Ordering::SeqCst);
    }

    // Drain stdout on a helper thread so the child can never block on pipe fill.
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut out) = stdout {
            let _ = out.read_to_string(&mut buf);
        }
        buf
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if start.elapsed() >= AGY_QUOTA_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    if let Some(ref slot) = pid_slot {
        slot.store(0, Ordering::SeqCst);
    }

    let raw = reader.join().unwrap_or_default();
    let status = status?;
    if !status.success() {
        return None;
    }

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let limits = parse_agy_usage_json(&raw, now_secs);
    if limits.is_empty() {
        None
    } else {
        Some(limits)
    }
}

fn kill_child_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

// ── Process & open-file discovery ────────────────────────────────────────────

fn default_agy_config_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".gemini").join("antigravity-cli"))
}

pub(crate) fn is_agy_session_command(cmd: &str) -> bool {
    if !process::cmd_has_binary(cmd, "agy") || cmd.contains("grep") {
        return false;
    }

    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    // Locate the `agy` binary token within the first two tokens.
    let bin_idx = tokens
        .iter()
        .take(2)
        .position(|tok| process::cmd_first_token_has_binary(tok, "agy"));
    let Some(bin_idx) = bin_idx else {
        return false;
    };

    for tok in tokens.iter().skip(bin_idx + 1) {
        if matches!(*tok, "--help" | "-h" | "--version" | "-V") {
            return false;
        }
        if tok.starts_with('-') {
            continue;
        }
        // First positional argument after `agy`: reject management subcommands.
        return !NON_SESSION_SUBCOMMANDS
            .iter()
            .any(|sub| tok.eq_ignore_ascii_case(sub));
    }

    true
}

fn find_agy_pids(process_info: &HashMap<u32, process::ProcInfo>, self_pid: u32) -> Vec<u32> {
    let mut pids: Vec<u32> = process_info
        .iter()
        .filter(|(&pid, info)| {
            is_agy_session_command(&info.command)
                && !process::is_descendant_of(pid, self_pid, process_info)
        })
        .map(|(&pid, _)| pid)
        .collect();
    pids.sort_unstable();
    pids
}

/// Extract `(config_root, conversation_id)` from open file descriptors of an `agy` process.
/// Prefers `presence/<uuid>.lock` (held for the lifetime of an attached conversation),
/// falling back to `conversations/<uuid>.db*`.
fn extract_session_identity(paths: &[PathBuf]) -> (Option<PathBuf>, Option<String>) {
    let mut lock_match: Option<(PathBuf, String)> = None;
    let mut db_match: Option<(PathBuf, String)> = None;
    let mut fallback_root: Option<PathBuf> = None;

    for path in paths {
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(parent) = path.parent() else {
            continue;
        };
        let parent_name = parent.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let grandparent = parent.parent().map(Path::to_path_buf);

        if parent_name == "presence" {
            if let Some(id) = file_name.strip_suffix(".lock") {
                if !id.is_empty() {
                    if let Some(root) = grandparent {
                        lock_match = Some((root, id.to_string()));
                        break;
                    }
                }
            }
        } else if parent_name == "conversations" {
            let id = file_name
                .strip_suffix(".db-wal")
                .or_else(|| file_name.strip_suffix(".db-shm"))
                .or_else(|| file_name.strip_suffix(".db"));
            if let Some(id) = id {
                if !id.is_empty() && db_match.is_none() {
                    if let Some(root) = grandparent {
                        db_match = Some((root, id.to_string()));
                    }
                }
            }
        } else if matches!(parent_name, "log" | "crashes" | "media_cas" | "brain")
            && fallback_root.is_none()
        {
            fallback_root = grandparent;
        }
    }

    if let Some((root, id)) = lock_match.or(db_match) {
        (Some(root), Some(id))
    } else {
        (fallback_root, None)
    }
}

fn map_pid_to_open_paths(pids: &[u32]) -> HashMap<u32, ProcessOpenPaths> {
    if pids.is_empty() {
        return HashMap::new();
    }
    #[cfg(target_os = "linux")]
    {
        map_pid_to_proc_open_paths(pids)
    }
    #[cfg(target_vendor = "apple")]
    {
        map_pid_to_macos_open_paths(pids)
    }
    #[cfg(target_os = "windows")]
    {
        map_pid_to_windows_open_paths(pids)
    }
    #[cfg(all(
        not(target_os = "linux"),
        not(target_vendor = "apple"),
        not(target_os = "windows")
    ))]
    {
        map_pid_to_lsof_open_paths(pids)
    }
}

#[cfg(target_os = "linux")]
fn map_pid_to_proc_open_paths(pids: &[u32]) -> HashMap<u32, ProcessOpenPaths> {
    let mut map = HashMap::new();
    for &pid in pids {
        let cwd = fs::read_link(format!("/proc/{}/cwd", pid)).ok();
        let paths: Vec<PathBuf> = process::scan_proc_fds(pid)
            .into_iter()
            .filter(|p| p.is_absolute())
            .collect();
        map.insert(pid, ProcessOpenPaths { cwd, paths });
    }
    map
}

#[cfg(target_vendor = "apple")]
fn map_pid_to_macos_open_paths(pids: &[u32]) -> HashMap<u32, ProcessOpenPaths> {
    use proc_pidinfo::{
        proc_pidfdinfo, proc_pidinfo_list, Pid, ProcFDInfo, ProcFDType, VnodeFdInfoWithPath,
    };

    let mut map = HashMap::new();
    for &raw_pid in pids {
        let pid = Pid(raw_pid);
        let paths = proc_pidinfo_list::<ProcFDInfo>(pid)
            .unwrap_or_default()
            .into_iter()
            .filter(|fd| fd.fd_type() == Ok(ProcFDType::VNODE))
            .filter_map(|fd| proc_pidfdinfo::<VnodeFdInfoWithPath>(pid, fd.proc_fd).ok())
            .flatten()
            .filter_map(|vnode| vnode.path().ok().map(PathBuf::from))
            .collect();
        map.insert(raw_pid, ProcessOpenPaths { cwd: None, paths });
    }

    // Fetch cwds in a single targeted lsof call (-d cwd is fast on macOS).
    let pid_csv = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    if let Ok(output) = Command::new("lsof")
        .args(["-a", "-d", "cwd", "-F", "n", "-p", &pid_csv])
        .output()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut current_pid: Option<u32> = None;
        for line in stdout.lines() {
            if let Some(pid_str) = line.strip_prefix('p') {
                current_pid = pid_str.parse().ok();
            } else if let Some(path_str) = line.strip_prefix('n') {
                if let Some(p) = current_pid {
                    if let Some(entry) = map.get_mut(&p) {
                        entry.cwd = Some(PathBuf::from(path_str));
                    }
                }
            }
        }
    }

    map
}

#[cfg(target_os = "windows")]
fn map_pid_to_windows_open_paths(pids: &[u32]) -> HashMap<u32, ProcessOpenPaths> {
    use std::sync::{Mutex, OnceLock};

    static SYS: OnceLock<Mutex<sysinfo::System>> = OnceLock::new();
    let sys_mutex = SYS.get_or_init(|| Mutex::new(sysinfo::System::new()));
    let mut sys = sys_mutex.lock().expect("agy open-paths mutex poisoned");

    let pids_sys: Vec<sysinfo::Pid> = pids
        .iter()
        .copied()
        .map(|p| sysinfo::Pid::from(p as usize))
        .collect();
    sys.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&pids_sys),
        true,
        sysinfo::ProcessRefreshKind::new().with_memory(),
    );

    let mut map = HashMap::new();
    for &pid_u32 in pids {
        let pid = sysinfo::Pid::from(pid_u32 as usize);
        if let Some(proc_) = sys.process(pid) {
            map.insert(
                pid_u32,
                ProcessOpenPaths {
                    cwd: proc_.cwd().map(PathBuf::from),
                    paths: Vec::new(),
                },
            );
        }
    }
    map
}

#[cfg(all(
    not(target_os = "linux"),
    not(target_vendor = "apple"),
    not(target_os = "windows")
))]
fn map_pid_to_lsof_open_paths(pids: &[u32]) -> HashMap<u32, ProcessOpenPaths> {
    let pid_csv = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let Ok(output) = Command::new("lsof")
        .args(["-F", "fn", "-p", &pid_csv])
        .output()
    else {
        return HashMap::new();
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut map: HashMap<u32, ProcessOpenPaths> = HashMap::new();
    let mut current_pid: Option<u32> = None;
    let mut current_fd = String::new();
    for line in stdout.lines() {
        if let Some(pid_str) = line.strip_prefix('p') {
            current_pid = pid_str.parse().ok();
            current_fd.clear();
        } else if let Some(fd) = line.strip_prefix('f') {
            current_fd = fd.to_string();
        } else if let Some(path_str) = line.strip_prefix('n') {
            if let Some(pid) = current_pid {
                let entry = map.entry(pid).or_default();
                let path = PathBuf::from(path_str);
                if current_fd == "cwd" {
                    entry.cwd = Some(path);
                } else if path.is_absolute() {
                    entry.paths.push(path);
                }
            }
        }
    }
    map
}

// ── Transcript JSONL parsing ─────────────────────────────────────────────────

fn apply_transcript_line(state: &mut TranscriptState, line: &str) {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return;
    };

    let ts_ms = v
        .get("created_at")
        .and_then(|t| t.as_str())
        .and_then(parse_rfc3339_ms)
        .unwrap_or(0);
    if ts_ms > 0 {
        if state.started_at_ms == 0 {
            state.started_at_ms = ts_ms;
        }
        state.last_event_ms = ts_ms;
    }

    let step_type = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match step_type {
        "USER_INPUT" => {
            state.turn_count += 1;
            state.pending_since_ms = 0;
            state.thinking_since_ms = ts_ms;
            state.last_step_kind = LastStepKind::UserInput;

            if let Some(raw_content) = v.get("content").and_then(|c| c.as_str()) {
                let prompt = clean_user_prompt(raw_content);
                if !prompt.is_empty() {
                    let safe = redact_secrets(&sanitize_terminal_text(&prompt));
                    if state.initial_prompt.is_empty() {
                        state.initial_prompt = truncate_chars(&safe, 120);
                    }
                    push_chat_message(
                        &mut state.chat_messages,
                        ChatMessage {
                            role: ChatRole::User,
                            text: truncate_chars(&safe, 240),
                        },
                    );
                }
            }
        }
        "PLANNER_RESPONSE" => {
            if let Some(raw_model) = v.get("model").and_then(|m| m.as_str()) {
                if !raw_model.is_empty() {
                    let (model, effort) = split_model_and_effort(raw_model);
                    state.model = model;
                    state.effort = effort;
                }
            }

            let input = v
                .get("input_tokens")
                .and_then(|n| n.as_u64())
                .unwrap_or(0);
            let cache_read = v
                .get("cache_read_tokens")
                .and_then(|n| n.as_u64())
                .unwrap_or(0);
            let output = v
                .get("output_tokens")
                .and_then(|n| n.as_u64())
                .unwrap_or(0);

            state.total_input_tokens += input;
            state.total_cache_read += cache_read;
            state.total_output_tokens += output;

            let ctx_now = input + cache_read;
            if ctx_now > 0 {
                if state.last_context_tokens > 20_000
                    && (ctx_now as f64) < (state.last_context_tokens as f64 * 0.7)
                {
                    state.compaction_count += 1;
                }
                state.last_context_tokens = ctx_now;
                push_capped(&mut state.context_history, ctx_now, MAX_HISTORY_LEN);
            }
            let active_turn = input + output;
            if active_turn > 0 {
                push_capped(&mut state.token_history, active_turn, MAX_HISTORY_LEN);
            }

            let tool_calls = v
                .get("tool_calls")
                .and_then(|tc| tc.as_array())
                .cloned()
                .unwrap_or_default();

            if !tool_calls.is_empty() {
                state.current_tasks.clear();
                for tc in &tool_calls {
                    let raw_name = tc.get("name").and_then(|n| n.as_str()).unwrap_or("tool");
                    let args = tc.get("args").and_then(|a| a.as_object());
                    let (display_name, arg_preview, file_op) =
                        normalize_agy_tool(raw_name, args);

                    let task = if arg_preview.is_empty() {
                        display_name.clone()
                    } else {
                        format!("{} {}", display_name, arg_preview)
                    };
                    state.current_tasks.push(task);

                    push_capped(
                        &mut state.tool_calls,
                        ToolCall {
                            name: display_name,
                            arg: arg_preview.clone(),
                            duration_ms: 0,
                        },
                        MAX_TOOL_CALLS,
                    );

                    if let Some((op, path)) = file_op {
                        if state.file_accesses.len() < MAX_FILE_ACCESSES {
                            state.file_accesses.push(FileAccess {
                                path,
                                operation: op,
                                turn_index: state.turn_count,
                            });
                        }
                    }

                    if raw_name == "invoke_subagent" {
                        let role = args
                            .and_then(|m| m.get("Role").or_else(|| m.get("TypeName")))
                            .and_then(|v| v.as_str())
                            .map(unquote_agy_arg)
                            .unwrap_or_else(|| "subagent".to_string());
                        if !state.subagents.iter().any(|s| s.name == role) {
                            state.subagents.push(SubAgent {
                                name: sanitize_terminal_text(&role),
                                status: "working".to_string(),
                                tokens: 0,
                            });
                        }
                    }
                }
                state.pending_since_ms = ts_ms;
                state.thinking_since_ms = 0;
                state.last_step_kind = LastStepKind::PlannerToolCalls;
            } else {
                state.pending_since_ms = 0;
                state.thinking_since_ms = 0;
                state.last_step_kind = LastStepKind::PlannerText;
            }

            if let Some(content) = v.get("content").and_then(|c| c.as_str()) {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    let safe = redact_secrets(&sanitize_terminal_text(trimmed));
                    if state.first_assistant_text.is_empty() {
                        state.first_assistant_text = truncate_chars(&safe, 160);
                    }
                    push_chat_message(
                        &mut state.chat_messages,
                        ChatMessage {
                            role: ChatRole::Assistant,
                            text: truncate_chars(&safe, 240),
                        },
                    );
                }
            }
        }
        "GENERIC" => {
            if state.pending_since_ms > 0 && ts_ms >= state.pending_since_ms {
                let dur = ts_ms - state.pending_since_ms;
                for tc in state.tool_calls.iter_mut().rev() {
                    if tc.duration_ms == 0 {
                        tc.duration_ms = dur.max(1);
                    } else {
                        break;
                    }
                }
            }
            state.pending_since_ms = 0;
            state.thinking_since_ms = ts_ms;
            state.last_step_kind = LastStepKind::ToolResult;
        }
        _ => {}
    }
}

fn clean_user_prompt(raw: &str) -> String {
    if let Some(start) = raw.find("<USER_REQUEST>") {
        let after = &raw[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after.find("</USER_REQUEST>") {
            return after[..end].trim().to_string();
        }
    }
    let trimmed = raw
        .split("<ADDITIONAL_METADATA>")
        .next()
        .unwrap_or(raw)
        .trim();
    trimmed.to_string()
}

fn split_model_and_effort(raw: &str) -> (String, String) {
    const EFFORTS: &[&str] = &[
        "-xhigh", "-extra", "-high", "-medium", "-low", "-minimal", "-max", "-none",
    ];
    let lower = raw.to_ascii_lowercase();
    for suffix in EFFORTS {
        if lower.ends_with(suffix) && raw.len() > suffix.len() {
            let base = &raw[..raw.len() - suffix.len()];
            let effort = suffix.trim_start_matches('-');
            return (base.to_string(), effort.to_string());
        }
    }
    (raw.to_string(), String::new())
}

fn unquote_agy_arg(raw: &str) -> String {
    serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.trim_matches('"').to_string())
}

fn arg_str(args: Option<&serde_json::Map<String, Value>>, key: &str) -> Option<String> {
    args.and_then(|m| m.get(key))
        .and_then(|v| v.as_str())
        .map(unquote_agy_arg)
        .filter(|s| !s.is_empty())
}

fn normalize_agy_tool(
    raw_name: &str,
    args: Option<&serde_json::Map<String, Value>>,
) -> (String, String, Option<(FileOp, String)>) {
    match raw_name {
        "read_file" => {
            let path = arg_str(args, "Path").unwrap_or_default();
            let safe = redact_secrets(&sanitize_terminal_text(&path));
            let file_op = (!safe.is_empty()).then(|| (FileOp::Read, safe.clone()));
            ("Read".to_string(), truncate_chars(&safe, 60), file_op)
        }
        "edit_file" => {
            let path = arg_str(args, "Path").unwrap_or_default();
            let safe = redact_secrets(&sanitize_terminal_text(&path));
            let file_op = (!safe.is_empty()).then(|| (FileOp::Edit, safe.clone()));
            ("Edit".to_string(), truncate_chars(&safe, 60), file_op)
        }
        "write_file" => {
            let path = arg_str(args, "Path").unwrap_or_default();
            let safe = redact_secrets(&sanitize_terminal_text(&path));
            let file_op = (!safe.is_empty()).then(|| (FileOp::Write, safe.clone()));
            ("Write".to_string(), truncate_chars(&safe, 60), file_op)
        }
        "run_command" => {
            let summary = arg_str(args, "toolSummary")
                .or_else(|| arg_str(args, "CommandLine"))
                .unwrap_or_default();
            let safe = redact_secrets(&sanitize_terminal_text(&summary));
            ("Bash".to_string(), truncate_chars(&safe, 60), None)
        }
        "search_web" => {
            let q = arg_str(args, "query").unwrap_or_default();
            let safe = redact_secrets(&sanitize_terminal_text(&q));
            ("WebSearch".to_string(), truncate_chars(&safe, 60), None)
        }
        "invoke_subagent" => {
            let role = arg_str(args, "Role")
                .or_else(|| arg_str(args, "TypeName"))
                .unwrap_or_default();
            let safe = redact_secrets(&sanitize_terminal_text(&role));
            ("Agent".to_string(), truncate_chars(&safe, 60), None)
        }
        "grep_search" => {
            let q = arg_str(args, "Query").unwrap_or_default();
            let safe = redact_secrets(&sanitize_terminal_text(&q));
            ("Grep".to_string(), truncate_chars(&safe, 60), None)
        }
        "find_by_name" => {
            let pat = arg_str(args, "Pattern").unwrap_or_default();
            let safe = redact_secrets(&sanitize_terminal_text(&pat));
            ("Glob".to_string(), truncate_chars(&safe, 60), None)
        }
        "update_steps" => ("Plan".to_string(), String::new(), None),
        "manage_task" => {
            let action = arg_str(args, "Action").unwrap_or_default();
            let safe = redact_secrets(&sanitize_terminal_text(&action));
            ("Task".to_string(), truncate_chars(&safe, 60), None)
        }
        other => {
            let preview = args
                .and_then(|m| m.values().find_map(|v| v.as_str()).map(unquote_agy_arg))
                .unwrap_or_default();
            let safe = redact_secrets(&sanitize_terminal_text(&preview));
            (other.to_string(), truncate_chars(&safe, 60), None)
        }
    }
}

fn agy_context_window(model: &str, max_context_tokens: u64) -> u64 {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("gemini") || lower.contains("orchestrator") {
        1_000_000
    } else {
        context_window_for_model(model, "", max_context_tokens)
    }
}

fn derive_session_status(
    state: &TranscriptState,
    mtime_age_secs: Option<u64>,
    cpu_pct: f64,
    has_active_child: bool,
) -> SessionStatus {
    let recent_60 = mtime_age_secs.is_some_and(|age| age < 60);
    let recent_15 = mtime_age_secs.is_some_and(|age| age < 15);

    match state.last_step_kind {
        LastStepKind::PlannerToolCalls => {
            if recent_60 || has_active_child {
                SessionStatus::Executing
            } else {
                SessionStatus::Waiting
            }
        }
        LastStepKind::UserInput | LastStepKind::ToolResult => {
            if recent_60 || cpu_pct > 2.0 || has_active_child {
                SessionStatus::Thinking
            } else {
                SessionStatus::Waiting
            }
        }
        LastStepKind::PlannerText => {
            if has_active_child {
                SessionStatus::Executing
            } else {
                SessionStatus::Waiting
            }
        }
        LastStepKind::None => {
            if recent_15 || has_active_child {
                SessionStatus::Thinking
            } else {
                SessionStatus::Waiting
            }
        }
    }
}

fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    let dt = DateTime::parse_from_rfc3339(s).ok()?;
    u64::try_from(dt.timestamp_millis()).ok()
}

fn parse_rfc3339_secs(s: &str) -> Option<u64> {
    let dt = DateTime::parse_from_rfc3339(s).ok()?;
    u64::try_from(dt.timestamp()).ok()
}

fn file_mtime_age_secs(path: &Path) -> Option<u64> {
    let mtime = fs::metadata(path).ok()?.modified().ok()?;
    SystemTime::now()
        .duration_since(mtime)
        .ok()
        .map(|d| d.as_secs())
}

fn read_git_branch(cwd: &str) -> String {
    if !Path::new(cwd).is_dir() {
        return String::new();
    }
    Command::new("git")
        .args(["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn push_capped<T>(vec: &mut Vec<T>, item: T, max: usize) {
    vec.push(item);
    if vec.len() > max {
        let drop_n = vec.len() - max;
        vec.drain(..drop_n);
    }
}

fn push_chat_message(vec: &mut Vec<ChatMessage>, msg: ChatMessage) {
    vec.push(msg);
    if vec.len() > MAX_CHAT_MESSAGES {
        let drop_n = vec.len() - MAX_CHAT_MESSAGES;
        vec.drain(..drop_n);
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let single_line: String = s
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if single_line.chars().count() <= max_chars {
        single_line
    } else {
        single_line.chars().take(max_chars).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn parse_agy_usage_json_extracts_gemini_and_3p_groups() {
        let raw = r#"{
          "status": "SUCCESS",
          "command": {
            "name": "usage",
            "data": {
              "groups": [
                {
                  "name": "Gemini Models",
                  "buckets": [
                    {
                      "id": "gemini-weekly",
                      "window": "weekly",
                      "remaining_fraction": 0.28,
                      "reset_time": "2026-12-26T09:02:12Z"
                    },
                    {
                      "id": "gemini-5h",
                      "window": "5h",
                      "remaining_fraction": 0.81,
                      "reset_time": "2026-12-23T18:23:34Z"
                    }
                  ]
                },
                {
                  "name": "Claude and GPT models",
                  "buckets": [
                    {
                      "id": "3p-weekly",
                      "window": "weekly",
                      "remaining_fraction": 0.19,
                      "reset_time": "2026-12-26T18:45:52Z"
                    },
                    {
                      "id": "3p-5h",
                      "window": "5h",
                      "remaining_fraction": 1
                    }
                  ]
                }
              ]
            }
          }
        }"#;

        let limits = parse_agy_usage_json(raw, 1_798_000_000);
        assert_eq!(limits.len(), 2);

        let gem = &limits[0];
        assert_eq!(gem.source, "agy");
        assert!((gem.five_hour_pct.unwrap() - 19.0).abs() < 0.01);
        assert!((gem.seven_day_pct.unwrap() - 72.0).abs() < 0.01);
        assert_eq!(gem.five_hour_window_minutes, Some(300));
        assert_eq!(gem.seven_day_window_minutes, Some(10_080));
        assert!(gem.five_hour_resets_at.is_some());
        assert!(gem.seven_day_resets_at.is_some());
        assert_eq!(gem.updated_at, Some(1_798_000_000));

        let tp = &limits[1];
        assert_eq!(tp.source, "agy-3p");
        assert!((tp.five_hour_pct.unwrap() - 0.0).abs() < 0.01);
        assert!(tp.five_hour_resets_at.is_none());
        assert!((tp.seven_day_pct.unwrap() - 81.0).abs() < 0.01);
        assert!(tp.seven_day_resets_at.is_some());
    }

    #[test]
    fn parse_agy_usage_json_rejects_error_or_empty_payg() {
        assert!(parse_agy_usage_json(r#"{"status":"ERROR"}"#, 100).is_empty());
        assert!(parse_agy_usage_json(
            r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[]}}}"#,
            100
        )
        .is_empty());
        assert!(parse_agy_usage_json("not json", 100).is_empty());
    }

    #[test]
    fn is_agy_session_command_filters_subcommands() {
        assert!(is_agy_session_command("agy"));
        assert!(is_agy_session_command("/home/u/.local/bin/agy -c"));
        assert!(is_agy_session_command("agy --model gemini-4-neon"));
        assert!(is_agy_session_command("agy -r 3471e60e-ee73"));

        assert!(!is_agy_session_command("agy usage --json"));
        assert!(!is_agy_session_command("agy server status"));
        assert!(!is_agy_session_command("agy conversations list"));
        assert!(!is_agy_session_command("agy --version"));
        assert!(!is_agy_session_command("agy --help"));
        assert!(!is_agy_session_command("grep agy"));
        assert!(!is_agy_session_command("claude"));
    }

    #[test]
    fn extract_session_identity_prefers_presence_lock() {
        let paths = vec![
            PathBuf::from("/home/u/.gemini/antigravity-cli/log/cli-1.log"),
            PathBuf::from("/home/u/.gemini/antigravity-cli/conversations/conv-db.db-wal"),
            PathBuf::from("/home/u/.gemini/antigravity-cli/presence/conv-lock.lock"),
        ];
        let (root, cid) = extract_session_identity(&paths);
        assert_eq!(root, Some(PathBuf::from("/home/u/.gemini/antigravity-cli")));
        assert_eq!(cid, Some("conv-lock".to_string()));
    }

    #[test]
    fn extract_session_identity_falls_back_to_db_and_root() {
        let db_only = vec![PathBuf::from(
            "/home/u/.gemini/antigravity-cli/conversations/abc-123.db",
        )];
        let (root, cid) = extract_session_identity(&db_only);
        assert_eq!(root, Some(PathBuf::from("/home/u/.gemini/antigravity-cli")));
        assert_eq!(cid, Some("abc-123".to_string()));

        let idle = vec![PathBuf::from(
            "/home/u/.gemini/antigravity-cli/log/cli-1.log",
        )];
        let (root, cid) = extract_session_identity(&idle);
        assert_eq!(root, Some(PathBuf::from("/home/u/.gemini/antigravity-cli")));
        assert_eq!(cid, None);
    }

    #[test]
    fn transcript_incremental_parsing_handles_turns_tools_and_growth() {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            tmp,
            r#"{{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-23T15:43:09Z","content":"<USER_REQUEST>\nAdd AGY support\n</USER_REQUEST>\n<ADDITIONAL_METADATA>x</ADDITIONAL_METADATA>"}}"#
        )
        .unwrap();
        writeln!(
            tmp,
            r#"{{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-23T15:43:10Z","model":"gemini-4-neon-high","input_tokens":18000,"cache_read_tokens":2000,"output_tokens":500,"tool_calls":[{{"name":"read_file","args":{{"Path":"\"/home/u/abtop/src/app.rs\""}}}},{{"name":"invoke_subagent","args":{{"Role":"\"Code Reviewer\""}}}}]}}"#
        )
        .unwrap();
        tmp.flush().unwrap();

        let mut collector = AgyCollector::new();
        let state = collector.parse_transcript_incremental("cid-1", tmp.path());

        assert_eq!(state.turn_count, 1);
        assert_eq!(state.initial_prompt, "Add AGY support");
        assert_eq!(state.model, "gemini-4-neon");
        assert_eq!(state.effort, "high");
        assert_eq!(state.total_input_tokens, 18_000);
        assert_eq!(state.total_cache_read, 2_000);
        assert_eq!(state.total_output_tokens, 500);
        assert_eq!(state.last_context_tokens, 20_000);
        assert_eq!(state.tool_calls.len(), 2);
        assert_eq!(state.tool_calls[0].name, "Read");
        assert_eq!(state.tool_calls[0].arg, "/home/u/abtop/src/app.rs");
        assert_eq!(state.file_accesses.len(), 1);
        assert_eq!(state.file_accesses[0].operation, FileOp::Read);
        assert_eq!(state.subagents.len(), 1);
        assert_eq!(state.subagents[0].name, "Code Reviewer");
        assert_eq!(state.last_step_kind, LastStepKind::PlannerToolCalls);
        assert!(state.pending_since_ms > 0);

        // Append tool result + final planner text and confirm incremental parse
        writeln!(
            tmp,
            r#"{{"step_index":2,"source":"MODEL","type":"GENERIC","created_at":"2026-12-23T15:43:13Z","content":"ok"}}"#
        )
        .unwrap();
        writeln!(
            tmp,
            r#"{{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-23T15:43:15Z","model":"gemini-4-neon-high","input_tokens":5000,"cache_read_tokens":19000,"output_tokens":300,"content":"Done implementing AGY support."}}"#
        )
        .unwrap();
        tmp.flush().unwrap();

        let state2 = collector.parse_transcript_incremental("cid-1", tmp.path());
        assert_eq!(state2.total_input_tokens, 23_000);
        assert_eq!(state2.total_cache_read, 21_000);
        assert_eq!(state2.total_output_tokens, 800);
        assert_eq!(state2.last_context_tokens, 24_000);
        assert_eq!(state2.tool_calls[0].duration_ms, 3_000);
        assert_eq!(state2.first_assistant_text, "Done implementing AGY support.");
        assert_eq!(state2.last_step_kind, LastStepKind::PlannerText);
        assert_eq!(state2.pending_since_ms, 0);
        assert_eq!(state2.chat_messages.len(), 2);
    }

    #[test]
    fn agy_context_window_uses_1m_for_gemini_and_200k_for_claude() {
        assert_eq!(agy_context_window("gemini-4-neon", 0), 1_000_000);
        assert_eq!(agy_context_window("gemini-4-carbon", 0), 1_000_000);
        assert_eq!(agy_context_window("claude-opus-5-5", 0), 200_000);
    }
}
