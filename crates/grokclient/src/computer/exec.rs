//! The `agent.v1` exec messages, which only ever travel as proto3 JSON (spec §3.7): a tolerant
//! reader for `ExecServerMessage` and writers for the `ExecClientMessage` results.
//!
//! Reading accepts lowerCamelCase and snake_case names, numbers written as strings, enums as
//! names or numbers, and ignores unknown members. Writing follows the proto3 JSON rules the
//! server expects: lowerCamelCase, defaults omitted, enums by name, 64-bit integers as strings.

use alloc::string::String;
use alloc::vec::Vec;

use crate::json::{self, JsonError, JsonHandler, Obj};

/// The cases of `ExecServerMessage.message`, as the desktop names them.
const EXEC_CASES: [&str; 33] = [
    "shellArgs",
    "writeArgs",
    "deleteArgs",
    "grepArgs",
    "readArgs",
    "redactedReadArgs",
    "lsArgs",
    "diagnosticsArgs",
    "requestContextArgs",
    "mcpArgs",
    "shellStreamArgs",
    "backgroundShellSpawnArgs",
    "listMcpResourcesExecArgs",
    "readMcpResourceExecArgs",
    "mcpStateExecArgs",
    "fetchArgs",
    "recordScreenArgs",
    "computerUseArgs",
    "writeShellStdinArgs",
    "executeHookArgs",
    "subagentArgs",
    "forceBackgroundShellArgs",
    "forceBackgroundSubagentArgs",
    "subagentAwaitArgs",
    "smartModeClassifierArgs",
    "canvasDiagnosticsArgs",
    "shellAllowlistPrecheckArgs",
    "mcpAllowlistPrecheckArgs",
    "webFetchAllowlistPrecheckArgs",
    "gitDiffRequest",
    "miniSweAgentBashArgs",
    "conversationSearchArgs",
    "agentStoreConflictArgs",
];

/// `SandboxPolicy.Type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sandbox {
    #[default]
    Unspecified,
    InsecureNone,
    WorkspaceReadWrite,
    WorkspaceReadOnly,
}

impl Sandbox {
    pub fn name(self) -> &'static str {
        match self {
            Sandbox::Unspecified => "TYPE_UNSPECIFIED",
            Sandbox::InsecureNone => "TYPE_INSECURE_NONE",
            Sandbox::WorkspaceReadWrite => "TYPE_WORKSPACE_READWRITE",
            Sandbox::WorkspaceReadOnly => "TYPE_WORKSPACE_READONLY",
        }
    }

    /// A workspace sandbox, which this computer cannot provide.
    pub fn is_workspace(self) -> bool {
        matches!(
            self,
            Sandbox::WorkspaceReadWrite | Sandbox::WorkspaceReadOnly
        )
    }

    fn parse(text: &str) -> Sandbox {
        match text {
            "TYPE_INSECURE_NONE" | "1" => Sandbox::InsecureNone,
            "TYPE_WORKSPACE_READWRITE" | "2" => Sandbox::WorkspaceReadWrite,
            "TYPE_WORKSPACE_READONLY" | "3" => Sandbox::WorkspaceReadOnly,
            _ => Sandbox::Unspecified,
        }
    }
}

/// `TimeoutBehavior`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeoutBehavior {
    #[default]
    Unspecified,
    Cancel,
    Background,
}

/// `ShellArgs` (the `shellStreamArgs` case).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShellArgs {
    pub command: String,
    pub working_directory: String,
    /// Soft timeout in ms; 0 = default.
    pub timeout_ms: i64,
    pub hard_timeout_ms: Option<i64>,
    pub is_background: bool,
    pub skip_approval: bool,
    pub timeout_behavior: TimeoutBehavior,
    pub description: String,
    /// `admin_command_denylist` is present and not empty.
    pub has_denylist: bool,
    pub sandbox: Option<Sandbox>,
}

/// `BackgroundShellSpawnArgs`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BackgroundArgs {
    pub command: String,
    pub working_directory: String,
    pub description: String,
    pub has_denylist: bool,
    pub sandbox: Option<Sandbox>,
}

/// `ReadArgs`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReadArgs {
    pub path: String,
    /// 1-based line; 0 and 1 are the first line; negative counts from the end.
    pub offset: Option<i64>,
    pub limit: Option<u64>,
    pub max_chars: Option<u64>,
}

/// `LsArgs`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LsArgs {
    pub path: String,
    pub ignore: Vec<String>,
    pub timeout_ms: Option<u64>,
    pub sandbox: Option<Sandbox>,
}

/// What an exec request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecCall {
    Shell(ShellArgs),
    Background(BackgroundArgs),
    Read(ReadArgs),
    Ls(LsArgs),
    /// A case the daemon has no handler for (`writeArgs`, ...), or none at all (empty name).
    Unsupported(&'static str),
}

/// The error text for an exec case without a handler, in the desktop's words.
pub fn unsupported_text(case: &str) -> String {
    match case {
        "computerUseArgs" => "Computer use is not enabled for this environment, so the Computer tool and the computerUse subagent cannot run here. Do not retry computer actions; verify with non-GUI methods (automated tests, shell commands) instead. (No computer-use handler is registered on this exec daemon.)".into(),
        "recordScreenArgs" => "Screen recording is not enabled for this environment, so recordings cannot be captured here. Do not retry; skip the recording and present other evidence instead. (No record-screen handler is registered on this exec daemon.)".into(),
        // JavaScript's rendering of a missing case.
        "" => "No handler found for server message of type undefined".into(),
        other => alloc::format!("No handler found for server message of type {other}"),
    }
}

fn camel(key: &str) -> Option<&'static str> {
    EXEC_CASES.iter().copied().find(|case| {
        if *case == key {
            return true;
        }
        // snake_case spelling of the same name
        let mut k = key.bytes();
        for c in case.bytes() {
            if c.is_ascii_uppercase() {
                if k.next() != Some(b'_') || k.next() != Some(c.to_ascii_lowercase()) {
                    return false;
                }
            } else if k.next() != Some(c) {
                return false;
            }
        }
        k.next().is_none()
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    None,
    Command,
    WorkingDirectory,
    Timeout,
    HardTimeout,
    IsBackground,
    SkipApproval,
    TimeoutBehavior,
    Description,
    Denylist,
    Sandbox,
    SandboxType,
    Path,
    Offset,
    Limit,
    MaxChars,
    Ignore,
    TimeoutMs,
}

fn field_of(key: &str) -> Field {
    match key {
        "command" => Field::Command,
        "workingDirectory" | "working_directory" => Field::WorkingDirectory,
        "timeout" => Field::Timeout,
        "hardTimeout" | "hard_timeout" => Field::HardTimeout,
        "isBackground" | "is_background" => Field::IsBackground,
        "skipApproval" | "skip_approval" => Field::SkipApproval,
        "timeoutBehavior" | "timeout_behavior" => Field::TimeoutBehavior,
        "description" => Field::Description,
        "adminCommandDenylist" | "admin_command_denylist" => Field::Denylist,
        "requestedSandboxPolicy"
        | "requested_sandbox_policy"
        | "sandboxPolicy"
        | "sandbox_policy" => Field::Sandbox,
        "path" => Field::Path,
        "offset" => Field::Offset,
        "limit" => Field::Limit,
        "maxChars" | "max_chars" => Field::MaxChars,
        "ignore" => Field::Ignore,
        "timeoutMs" | "timeout_ms" => Field::TimeoutMs,
        _ => Field::None,
    }
}

#[derive(Default)]
struct Raw {
    command: String,
    working_directory: String,
    timeout: i64,
    hard_timeout: Option<i64>,
    is_background: bool,
    skip_approval: bool,
    timeout_behavior: TimeoutBehavior,
    description: String,
    has_denylist: bool,
    sandbox: Option<Sandbox>,
    path: String,
    offset: Option<i64>,
    limit: Option<u64>,
    max_chars: Option<u64>,
    ignore: Vec<String>,
    timeout_ms: Option<u64>,
}

struct Reader {
    depth: u8,
    /// The case named by the last depth-1 key, until its value starts.
    pending: Option<&'static str>,
    case: Option<&'static str>,
    /// Depth at which the chosen case's object lives (2) while inside it.
    in_case: bool,
    field: Field,
    text: String,
    raw: Raw,
}

impl Reader {
    fn scalar(&mut self, text: &str, is_string: bool) {
        if !self.in_case {
            return;
        }
        let int = || {
            text.parse::<i64>()
                .ok()
                .or_else(|| text.parse::<f64>().ok().map(|f| f as i64))
        };
        let truthy = text == "true";
        let r = &mut self.raw;
        match (self.depth, self.field) {
            (2, Field::Command) if is_string => r.command = text.into(),
            (2, Field::WorkingDirectory) if is_string => r.working_directory = text.into(),
            (2, Field::Description) if is_string => r.description = text.into(),
            (2, Field::Path) if is_string => r.path = text.into(),
            (2, Field::Timeout) => r.timeout = int().unwrap_or(0),
            (2, Field::HardTimeout) => r.hard_timeout = int(),
            (2, Field::IsBackground) => r.is_background = truthy,
            (2, Field::SkipApproval) => r.skip_approval = truthy,
            (2, Field::TimeoutBehavior) => {
                r.timeout_behavior = match text {
                    "TIMEOUT_BEHAVIOR_CANCEL" | "1" => TimeoutBehavior::Cancel,
                    "TIMEOUT_BEHAVIOR_BACKGROUND" | "2" => TimeoutBehavior::Background,
                    _ => TimeoutBehavior::Unspecified,
                }
            }
            (2, Field::Offset) => r.offset = int(),
            (2, Field::Limit) => r.limit = int().and_then(|v| u64::try_from(v).ok()),
            (2, Field::MaxChars) => r.max_chars = int().and_then(|v| u64::try_from(v).ok()),
            (2, Field::TimeoutMs) => r.timeout_ms = int().and_then(|v| u64::try_from(v).ok()),
            (3, Field::Denylist) => r.has_denylist = true,
            (3, Field::Ignore) if is_string => {
                if r.ignore.len() < 64 {
                    r.ignore.push(text.into());
                }
            }
            (3, Field::SandboxType) => r.sandbox = Some(Sandbox::parse(text)),
            _ => {}
        }
    }
}

impl JsonHandler for Reader {
    fn begin_object(&mut self) {
        self.depth = self.depth.saturating_add(1);
        if self.depth == 2 {
            if let (Some(case), None) = (self.pending.take(), self.case) {
                self.case = Some(case);
                self.in_case = true;
                self.field = Field::None;
            }
        } else if self.depth == 3 && self.in_case && self.field == Field::Sandbox {
            // An empty policy object still counts as "a policy was requested".
            self.raw.sandbox.get_or_insert(Sandbox::Unspecified);
        }
    }

    fn end_object(&mut self) {
        if self.depth == 2 {
            self.in_case = false;
        }
        if self.depth == 3 && self.field == Field::SandboxType {
            self.field = Field::Sandbox;
        }
        self.depth = self.depth.saturating_sub(1);
    }

    fn begin_array(&mut self) {
        self.depth = self.depth.saturating_add(1);
        self.pending = None;
    }

    fn end_array(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn key(&mut self, key: &str) {
        match self.depth {
            1 => self.pending = camel(key),
            2 if self.in_case => self.field = field_of(key),
            3 if self.in_case && matches!(self.field, Field::Sandbox | Field::SandboxType) => {
                self.field = if key == "type" {
                    Field::SandboxType
                } else {
                    Field::Sandbox
                };
            }
            _ => {}
        }
    }

    fn string_begin(&mut self) {
        self.text.clear();
        if self.depth == 1 {
            self.pending = None;
        }
    }

    fn string_chunk(&mut self, chunk: &str) {
        if self.in_case {
            self.text.push_str(chunk);
        }
    }

    fn string_end(&mut self) {
        let text = core::mem::take(&mut self.text);
        self.scalar(&text, true);
        self.text = text;
        self.text.clear();
    }

    fn number(&mut self, text: &str) {
        if self.depth == 1 {
            self.pending = None;
        }
        self.scalar(text, false);
    }

    fn boolean(&mut self, value: bool) {
        if self.depth == 1 {
            self.pending = None;
        }
        self.scalar(if value { "true" } else { "false" }, false);
    }

    fn null(&mut self) {
        if self.depth == 1 {
            self.pending = None;
        }
    }
}

/// Parses the JSON of an `ExecServerMessage`.
pub fn parse_exec(doc: &[u8]) -> Result<ExecCall, JsonError> {
    let mut reader = Reader {
        depth: 0,
        pending: None,
        case: None,
        in_case: false,
        field: Field::None,
        text: String::new(),
        raw: Raw::default(),
    };
    json::parse(doc, &mut reader)?;
    let r = reader.raw;
    Ok(match reader.case {
        Some("shellStreamArgs") => ExecCall::Shell(ShellArgs {
            command: r.command,
            working_directory: r.working_directory,
            timeout_ms: r.timeout,
            hard_timeout_ms: r.hard_timeout,
            is_background: r.is_background,
            skip_approval: r.skip_approval,
            timeout_behavior: r.timeout_behavior,
            description: r.description,
            has_denylist: r.has_denylist,
            sandbox: r.sandbox,
        }),
        Some("backgroundShellSpawnArgs") => ExecCall::Background(BackgroundArgs {
            command: r.command,
            working_directory: r.working_directory,
            description: r.description,
            has_denylist: r.has_denylist,
            sandbox: r.sandbox,
        }),
        Some("readArgs") => ExecCall::Read(ReadArgs {
            path: r.path,
            offset: r.offset,
            limit: r.limit,
            max_chars: r.max_chars,
        }),
        Some("lsArgs") => ExecCall::Ls(LsArgs {
            path: r.path,
            ignore: r.ignore,
            timeout_ms: r.timeout_ms,
            sandbox: r.sandbox,
        }),
        Some(other) => ExecCall::Unsupported(other),
        None => ExecCall::Unsupported(""),
    })
}

// ---------------------------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------------------------

/// Starts `{"id":N,"localExecutionTimeMs":M,"<case>":` and leaves the value to `f`.
fn message(exec_id: u32, elapsed_ms: u64, case: &str, f: impl FnOnce(&mut Obj<'_>)) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    let mut o = Obj::begin(&mut out);
    o.u64("id", u64::from(exec_id))
        .u64("localExecutionTimeMs", elapsed_ms.min(i32::MAX as u64));
    o.obj(case, f);
    o.end();
    out
}

/// `shellStream.start`.
pub fn shell_start(exec_id: u32, elapsed_ms: u64, with_policy: bool) -> Vec<u8> {
    message(exec_id, elapsed_ms, "shellStream", |s| {
        s.obj("start", |start| {
            if with_policy {
                start.obj("sandboxPolicy", |p| {
                    p.str("type", Sandbox::InsecureNone.name());
                });
            }
        });
    })
}

/// `shellStream.stdout` / `.stderr`.
pub fn shell_output(exec_id: u32, elapsed_ms: u64, stderr: bool, data: &str) -> Vec<u8> {
    message(exec_id, elapsed_ms, "shellStream", |s| {
        s.obj(if stderr { "stderr" } else { "stdout" }, |o| {
            o.str("data", data);
        });
    })
}

/// Why a shell command was aborted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortReason {
    /// Cancelled by the agent or the user.
    User,
    Timeout,
}

/// `shellStream.exit`.
pub fn shell_exit(
    exec_id: u32,
    elapsed_ms: u64,
    code: u32,
    cwd: &str,
    aborted: Option<AbortReason>,
) -> Vec<u8> {
    message(exec_id, elapsed_ms, "shellStream", |s| {
        s.obj("exit", |e| {
            e.u64_nz("code", u64::from(code)).str_nz("cwd", cwd);
            if let Some(reason) = aborted {
                e.bool("aborted", true).str(
                    "abortReason",
                    match reason {
                        AbortReason::User => "SHELL_ABORT_REASON_USER_ABORT",
                        AbortReason::Timeout => "SHELL_ABORT_REASON_TIMEOUT",
                    },
                );
            }
            e.u64("localExecutionTimeMs", elapsed_ms.min(i32::MAX as u64));
        });
    })
}

/// `rejected{command, workingDirectory, reason}` inside `shellStream` or
/// `backgroundShellSpawnResult`.
pub fn shell_rejected(
    exec_id: u32,
    elapsed_ms: u64,
    background: bool,
    command: &str,
    cwd: &str,
    reason: &str,
) -> Vec<u8> {
    message(
        exec_id,
        elapsed_ms,
        if background {
            "backgroundShellSpawnResult"
        } else {
            "shellStream"
        },
        |s| {
            s.obj("rejected", |r| {
                r.str_nz("command", command)
                    .str_nz("workingDirectory", cwd)
                    .str_nz("reason", reason);
            });
        },
    )
}

/// `sandboxUnsupported{...}` inside `shellStream` or `backgroundShellSpawnResult`.
pub fn sandbox_unsupported(
    exec_id: u32,
    elapsed_ms: u64,
    background: bool,
    command: &str,
    cwd: &str,
    policy: Sandbox,
) -> Vec<u8> {
    message(
        exec_id,
        elapsed_ms,
        if background {
            "backgroundShellSpawnResult"
        } else {
            "shellStream"
        },
        |s| {
            s.obj("sandboxUnsupported", |r| {
                r.str_nz("command", command)
                    .str_nz("workingDirectory", cwd)
                    .str("sandboxPolicyType", policy.name())
                    .str("reason", "Sandbox binary path was not configured")
                    .bool_nz("isReadonly", policy == Sandbox::WorkspaceReadOnly);
            });
        },
    )
}

/// `shellStream.backgrounded` (soft timeout with `TIMEOUT_BEHAVIOR_BACKGROUND`).
pub fn shell_backgrounded(
    exec_id: u32,
    elapsed_ms: u64,
    shell_id: u32,
    command: &str,
    cwd: &str,
    pid: Option<u32>,
    ms_to_wait: u64,
) -> Vec<u8> {
    message(exec_id, elapsed_ms, "shellStream", |s| {
        s.obj("backgrounded", |b| {
            b.u64_nz("shellId", u64::from(shell_id))
                .str_nz("command", command)
                .str_nz("workingDirectory", cwd);
            if let Some(pid) = pid {
                b.u64("pid", u64::from(pid));
            }
            b.u64("msToWait", ms_to_wait.min(i32::MAX as u64))
                .str("reason", "SHELL_BACKGROUND_REASON_TIMEOUT");
        });
    })
}

/// `backgroundShellSpawnResult.success`.
pub fn background_success(
    exec_id: u32,
    elapsed_ms: u64,
    shell_id: u32,
    command: &str,
    cwd: &str,
    pid: Option<u32>,
) -> Vec<u8> {
    message(exec_id, elapsed_ms, "backgroundShellSpawnResult", |s| {
        s.obj("success", |b| {
            b.u64_nz("shellId", u64::from(shell_id))
                .str_nz("command", command)
                .str_nz("workingDirectory", cwd);
            if let Some(pid) = pid {
                b.u64("pid", u64::from(pid));
            }
        });
    })
}

/// `backgroundShellSpawnResult.error`.
pub fn background_error(
    exec_id: u32,
    elapsed_ms: u64,
    command: &str,
    cwd: &str,
    error: &str,
) -> Vec<u8> {
    message(exec_id, elapsed_ms, "backgroundShellSpawnResult", |s| {
        s.obj("error", |b| {
            b.str_nz("command", command)
                .str_nz("workingDirectory", cwd)
                .str_nz("error", error);
        });
    })
}

/// A `readResult` other than success: `fileNotFound{path}`, `permissionDenied{path}`,
/// `invalidFile{path, reason}`, `error{path, error}`.
pub fn read_failure(
    exec_id: u32,
    elapsed_ms: u64,
    case: &str,
    path: &str,
    detail_key: &str,
    detail: &str,
) -> Vec<u8> {
    message(exec_id, elapsed_ms, "readResult", |s| {
        s.obj(case, |b| {
            b.str_nz("path", path);
            if !detail_key.is_empty() {
                b.str_nz(detail_key, detail);
            }
        });
    })
}

/// Builds a `readResult.success` whose `content` is streamed in: the JSON starts with the
/// content string so that the escaped text can be appended as it is read, and the members
/// known only afterwards (path, line count, size) follow it.
pub struct ReadSuccess {
    buf: Vec<u8>,
    exec_id: u32,
}

impl ReadSuccess {
    pub fn begin(exec_id: u32) -> Self {
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(b"{\"readResult\":{\"success\":{\"content\":\"");
        Self { buf, exec_id }
    }

    /// Appends text to the content.
    pub fn push(&mut self, text: &str) {
        json::escape_into(&mut self.buf, text);
    }

    /// Bytes of JSON built so far.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        mut self,
        elapsed_ms: u64,
        path: &str,
        total_lines: u64,
        file_size: u64,
        truncated: bool,
        range_applied: bool,
    ) -> Vec<u8> {
        self.buf.push(b'"');
        // Continue the "success" object by hand: the content member is already there.
        self.buf.extend_from_slice(b",\"path\":");
        json::string_into(&mut self.buf, path);
        if total_lines != 0 {
            self.buf.extend_from_slice(b",\"totalLines\":");
            json::u64_into(&mut self.buf, total_lines.min(i32::MAX as u64));
        }
        if file_size != 0 {
            self.buf.extend_from_slice(b",\"fileSize\":\"");
            json::u64_into(&mut self.buf, file_size);
            self.buf.push(b'"');
        }
        if truncated {
            self.buf.extend_from_slice(b",\"truncated\":true");
        }
        if range_applied {
            self.buf.extend_from_slice(b",\"rangeApplied\":true");
        }
        self.buf.extend_from_slice(b"}},\"id\":");
        json::u64_into(&mut self.buf, u64::from(self.exec_id));
        self.buf.extend_from_slice(b",\"localExecutionTimeMs\":");
        json::u64_into(&mut self.buf, elapsed_ms.min(i32::MAX as u64));
        self.buf.push(b'}');
        self.buf
    }
}

/// One directory of an `lsResult` tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeNode {
    pub abs_path: String,
    pub dirs: Vec<TreeNode>,
    pub files: Vec<String>,
    /// The directory was listed (its children are complete as far as the budget allowed).
    pub processed: bool,
}

fn tree_json(node: &TreeNode, out: &mut Vec<u8>, depth: u8) {
    let mut o = Obj::begin(out);
    o.str("absPath", &node.abs_path);
    if !node.dirs.is_empty() && depth < 32 {
        o.with("childrenDirs", |out| {
            out.push(b'[');
            for (i, dir) in node.dirs.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                tree_json(dir, out, depth + 1);
            }
            out.push(b']');
        });
    }
    if !node.files.is_empty() {
        o.with("childrenFiles", |out| {
            out.push(b'[');
            for (i, name) in node.files.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                let mut f = Obj::begin(out);
                f.str("name", name);
                f.end();
            }
            out.push(b']');
        });
    }
    o.bool_nz("childrenWereProcessed", node.processed);
    o.end();
}

/// `lsResult.success` or `lsResult.timeout` (a partial tree).
pub fn ls_tree(exec_id: u32, elapsed_ms: u64, timed_out: bool, root: &TreeNode) -> Vec<u8> {
    message(exec_id, elapsed_ms, "lsResult", |s| {
        s.obj(if timed_out { "timeout" } else { "success" }, |b| {
            b.with("directoryTreeRoot", |out| tree_json(root, out, 0));
        });
    })
}

/// `lsResult.error{path, error}`.
pub fn ls_error(exec_id: u32, elapsed_ms: u64, path: &str, error: &str) -> Vec<u8> {
    message(exec_id, elapsed_ms, "lsResult", |s| {
        s.obj("error", |b| {
            b.str_nz("path", path).str_nz("error", error);
        });
    })
}

/// Matches a file name against a glob with `*` and `?` (used for `LsArgs.ignore`). A pattern
/// with a slash is compared against its last component.
pub fn glob_match(pattern: &str, name: &str) -> bool {
    fn inner(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => inner(&p[1..], n) || (!n.is_empty() && inner(p, &n[1..])),
            (Some(b'?'), Some(_)) => inner(&p[1..], &n[1..]),
            (Some(a), Some(b)) if a == b => inner(&p[1..], &n[1..]),
            _ => false,
        }
    }
    let pattern = pattern
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(pattern);
    // Bound the recursion: patterns come from the server.
    pattern.len() <= 64 && name.len() <= 255 && inner(pattern.as_bytes(), name.as_bytes())
}

/// Turns raw command output into valid UTF-8 text pieces: invalid bytes become U+FFFD and a
/// code point split across two chunks is held back until its rest arrives.
#[derive(Debug, Default, Clone)]
pub struct Utf8Stream {
    carry: [u8; 4],
    carry_len: u8,
}

impl Utf8Stream {
    /// Feeds raw bytes and returns the text that is complete so far.
    pub fn push(&mut self, data: &[u8], out: &mut String) {
        if self.carry_len > 0 {
            let mut joined = Vec::with_capacity(self.carry_len as usize + data.len());
            joined.extend_from_slice(&self.carry[..self.carry_len as usize]);
            joined.extend_from_slice(data);
            self.carry_len = 0;
            Self::decode(&joined, out, &mut self.carry, &mut self.carry_len);
        } else {
            Self::decode(data, out, &mut self.carry, &mut self.carry_len);
        }
    }

    fn decode(mut bytes: &[u8], out: &mut String, carry: &mut [u8; 4], carry_len: &mut u8) {
        while !bytes.is_empty() {
            match core::str::from_utf8(bytes) {
                Ok(s) => {
                    out.push_str(s);
                    return;
                }
                Err(e) => {
                    let (good, rest) = bytes.split_at(e.valid_up_to());
                    out.push_str(core::str::from_utf8(good).unwrap_or(""));
                    match e.error_len() {
                        Some(n) => {
                            out.push('\u{FFFD}');
                            bytes = &rest[n..];
                        }
                        None => {
                            let n = rest.len().min(3);
                            carry[..n].copy_from_slice(&rest[..n]);
                            *carry_len = n as u8;
                            return;
                        }
                    }
                }
            }
        }
    }

    /// The stream has ended: a dangling partial code point becomes U+FFFD.
    pub fn finish(&mut self, out: &mut String) {
        if self.carry_len > 0 {
            self.carry_len = 0;
            out.push('\u{FFFD}');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    #[test]
    fn parses_the_four_supported_cases() {
        let shell = parse_exec(
            br#"{"id":7,"execId":"e","shellStreamArgs":{"command":"ls -la","workingDirectory":"/sd","timeout":30000,"hardTimeout":"60000",
                "isBackground":true,"skipApproval":true,"timeoutBehavior":"TIMEOUT_BEHAVIOR_BACKGROUND","description":"List",
                "adminCommandDenylist":["rm"],"requestedSandboxPolicy":{"type":"TYPE_WORKSPACE_READONLY","x":{"type":"no"}},"unknown":{"command":"no"}}}"#,
        )
        .unwrap();
        assert_eq!(
            shell,
            ExecCall::Shell(ShellArgs {
                command: "ls -la".into(),
                working_directory: "/sd".into(),
                timeout_ms: 30000,
                hard_timeout_ms: Some(60000),
                is_background: true,
                skip_approval: true,
                timeout_behavior: TimeoutBehavior::Background,
                description: "List".into(),
                has_denylist: true,
                sandbox: Some(Sandbox::WorkspaceReadOnly),
            })
        );
        // snake_case, enum numbers.
        let shell = parse_exec(br#"{"shell_stream_args":{"command":"x","working_directory":"w","timeout_behavior":1,"requested_sandbox_policy":{"type":2}}}"#).unwrap();
        let ExecCall::Shell(s) = shell else { panic!() };
        assert_eq!(
            (s.working_directory.as_str(), s.timeout_behavior, s.sandbox),
            (
                "w",
                TimeoutBehavior::Cancel,
                Some(Sandbox::WorkspaceReadWrite)
            )
        );

        assert_eq!(
            parse_exec(br#"{"backgroundShellSpawnArgs":{"command":"make","workingDirectory":"/b","description":"Build"}}"#).unwrap(),
            ExecCall::Background(BackgroundArgs { command: "make".into(), working_directory: "/b".into(), description: "Build".into(), has_denylist: false, sandbox: None })
        );
        assert_eq!(
            parse_exec(br#"{"readArgs":{"path":"a.txt","toolCallId":"t","offset":-3,"limit":2,"maxChars":100}}"#).unwrap(),
            ExecCall::Read(ReadArgs { path: "a.txt".into(), offset: Some(-3), limit: Some(2), max_chars: Some(100) })
        );
        assert_eq!(
            parse_exec(br#"{"lsArgs":{"path":"/","ignore":["*.o","target"],"timeoutMs":250}}"#)
                .unwrap(),
            ExecCall::Ls(LsArgs {
                path: "/".into(),
                ignore: vec!["*.o".to_string(), "target".to_string()],
                timeout_ms: Some(250),
                sandbox: None
            })
        );
    }

    #[test]
    fn unsupported_and_broken_requests() {
        assert_eq!(
            parse_exec(br#"{"id":1,"writeArgs":{"path":"x"}}"#).unwrap(),
            ExecCall::Unsupported("writeArgs")
        );
        assert_eq!(
            parse_exec(br#"{"write_args":{}}"#).unwrap(),
            ExecCall::Unsupported("writeArgs")
        );
        assert_eq!(
            parse_exec(br#"{"mini_swe_agent_bash_args":{}}"#).unwrap(),
            ExecCall::Unsupported("miniSweAgentBashArgs")
        );
        assert_eq!(
            parse_exec(br#"{"id":1}"#).unwrap(),
            ExecCall::Unsupported("")
        );
        assert_eq!(
            parse_exec(br#"{"somethingNew":{"command":"x"}}"#).unwrap(),
            ExecCall::Unsupported("")
        );
        // A case name whose value is not an object does not count.
        assert_eq!(
            parse_exec(br#"{"readArgs":"x","lsArgs":{"path":"p"}}"#).unwrap(),
            ExecCall::Ls(LsArgs {
                path: "p".into(),
                ..Default::default()
            })
        );
        assert!(parse_exec(b"").is_err());
        assert!(parse_exec(br#"{"shellStreamArgs":{"command":"#).is_err());
        assert_eq!(
            unsupported_text("writeArgs"),
            "No handler found for server message of type writeArgs"
        );
        assert_eq!(
            unsupported_text(""),
            "No handler found for server message of type undefined"
        );
        assert!(unsupported_text("computerUseArgs").starts_with("Computer use is not enabled"));
    }

    fn text(v: Vec<u8>) -> String {
        String::from_utf8(v).unwrap()
    }

    #[test]
    fn result_json_follows_proto3_rules() {
        assert_eq!(
            text(shell_start(1, 2, true)),
            r#"{"id":1,"localExecutionTimeMs":2,"shellStream":{"start":{"sandboxPolicy":{"type":"TYPE_INSECURE_NONE"}}}}"#
        );
        assert_eq!(
            text(shell_start(1, 2, false)),
            r#"{"id":1,"localExecutionTimeMs":2,"shellStream":{"start":{}}}"#
        );
        assert_eq!(
            text(shell_output(1, 9, false, "hello\n")),
            r#"{"id":1,"localExecutionTimeMs":9,"shellStream":{"stdout":{"data":"hello\n"}}}"#
        );
        assert_eq!(
            text(shell_output(1, 11, true, "warn\n")),
            r#"{"id":1,"localExecutionTimeMs":11,"shellStream":{"stderr":{"data":"warn\n"}}}"#
        );
        assert_eq!(
            text(shell_exit(1, 12, 0, "/root", None)),
            r#"{"id":1,"localExecutionTimeMs":12,"shellStream":{"exit":{"cwd":"/root","localExecutionTimeMs":12}}}"#
        );
        assert_eq!(
            text(shell_exit(
                1,
                12,
                u32::MAX,
                "/root",
                Some(AbortReason::User)
            )),
            r#"{"id":1,"localExecutionTimeMs":12,"shellStream":{"exit":{"code":4294967295,"cwd":"/root","aborted":true,"abortReason":"SHELL_ABORT_REASON_USER_ABORT","localExecutionTimeMs":12}}}"#
        );
        assert_eq!(
            text(sandbox_unsupported(
                2,
                0,
                false,
                "ls",
                "/w",
                Sandbox::WorkspaceReadOnly
            )),
            r#"{"id":2,"localExecutionTimeMs":0,"shellStream":{"sandboxUnsupported":{"command":"ls","workingDirectory":"/w","sandboxPolicyType":"TYPE_WORKSPACE_READONLY","reason":"Sandbox binary path was not configured","isReadonly":true}}}"#
        );
        assert_eq!(
            text(background_success(3, 5, 1000, "make", "/root", Some(4242))),
            r#"{"id":3,"localExecutionTimeMs":5,"backgroundShellSpawnResult":{"success":{"shellId":1000,"command":"make","workingDirectory":"/root","pid":4242}}}"#
        );
        assert_eq!(
            text(read_failure(4, 1, "fileNotFound", "/x", "", "")),
            r#"{"id":4,"localExecutionTimeMs":1,"readResult":{"fileNotFound":{"path":"/x"}}}"#
        );
        assert_eq!(
            text(read_failure(
                4,
                1,
                "invalidFile",
                "/x",
                "reason",
                "Path is a directory, not a file"
            )),
            r#"{"id":4,"localExecutionTimeMs":1,"readResult":{"invalidFile":{"path":"/x","reason":"Path is a directory, not a file"}}}"#
        );
        let mut read = ReadSuccess::begin(5);
        read.push("line1\n");
        read.push("\"two\"");
        assert_eq!(
            text(read.finish(3, "/root/a.txt", 6, 30, true, true)),
            r#"{"readResult":{"success":{"content":"line1\n\"two\"","path":"/root/a.txt","totalLines":6,"fileSize":"30","truncated":true,"rangeApplied":true}},"id":5,"localExecutionTimeMs":3}"#
        );
        let tree = TreeNode {
            abs_path: "/root".into(),
            dirs: vec![TreeNode {
                abs_path: "/root/src".into(),
                dirs: vec![],
                files: vec!["main.go".into()],
                processed: true,
            }],
            files: vec!["a.md".into(), "b.txt".into()],
            processed: true,
        };
        assert_eq!(
            text(ls_tree(6, 4, false, &tree)),
            r#"{"id":6,"localExecutionTimeMs":4,"lsResult":{"success":{"directoryTreeRoot":{"absPath":"/root","childrenDirs":[{"absPath":"/root/src","childrenFiles":[{"name":"main.go"}],"childrenWereProcessed":true}],"childrenFiles":[{"name":"a.md"},{"name":"b.txt"}],"childrenWereProcessed":true}}}}"#
        );
        assert_eq!(
            text(ls_error(6, 4, "/nope", "Path does not exist: /nope")),
            r#"{"id":6,"localExecutionTimeMs":4,"lsResult":{"error":{"path":"/nope","error":"Path does not exist: /nope"}}}"#
        );
    }

    #[test]
    fn globs() {
        assert!(glob_match("*.o", "main.o"));
        assert!(!glob_match("*.o", "main.c"));
        assert!(glob_match("target", "target"));
        assert!(glob_match("a?c*", "abcdef"));
        assert!(glob_match("**/node_modules/", "node_modules"));
        assert!(!glob_match("", "x"));
        assert!(glob_match("*", ""));
    }

    #[test]
    fn utf8_stream_never_splits_a_code_point() {
        let text = "héllo wörld — 😀 мир";
        for split in 1..text.len() {
            let mut s = Utf8Stream::default();
            let mut out = String::new();
            s.push(&text.as_bytes()[..split], &mut out);
            assert!(text.starts_with(&out));
            s.push(&text.as_bytes()[split..], &mut out);
            s.finish(&mut out);
            assert_eq!(out, text, "split at {split}");
        }
        let mut s = Utf8Stream::default();
        let mut out = String::new();
        s.push(b"a\xffb\xe2\x82", &mut out);
        s.finish(&mut out);
        assert_eq!(out, "a\u{FFFD}b\u{FFFD}");
    }
}
