//! Session modes: built-in four-mode workflow (ask/plan/code/debug).
//!
//! - [`SessionMode::Ask`] — default: no extension layer, full tool access.
//! - [`SessionMode::Plan`] — read-only exploration: edit tool disabled,
//!   bash mutations gated, plan markdown writes allowed.
//! - [`SessionMode::Code`] — full implementation mode with adapted prompt.
//! - [`SessionMode::Debug`] — systematic diagnosis with full tool access.
//!
//! The mode state lives in the session engine; slash commands
//! (`/plan`, `/code`, `/debug`, `/exit`, `/todos`) and the `--plan-code` CLI
//! flag drive transitions.

use std::sync::Arc;

use fancy_regex::Regex;
use pa_agent::types::{BeforeToolCallContext, BeforeToolCallResult};

/// The three operational modes plus the absent (normal) state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionMode {
    /// Read-only Q&A mode: edit blocked, bash restricted to read-only,
    /// `python_repl` gated. No file modifications.
    Ask,
    /// Read-only exploration: edit tool disabled, bash mutations gated,
    /// plan markdown writes allowed.
    Plan,
    /// Full implementation mode with adapted prompt.
    Code,
    /// Systematic diagnosis with full tool access.
    Debug,
}

impl SessionMode {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Plan => "plan",
            Self::Code => "code",
            Self::Debug => "debug",
        }
    }

    /// Parse a `--session-mode` flag value or `session/set_config_option`
    /// mode id. `"ask"` sets the read-only Ask mode; other valid ids set
    /// their respective modes; unknown ids return `None`.
    #[must_use]
    pub fn from_flag(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "plan" => Some(Self::Plan),
            "code" => Some(Self::Code),
            "debug" => Some(Self::Debug),
            _ => None,
        }
    }
}

/// A tracked plan step extracted from the model's "Plan:" section.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TodoItem {
    pub step: u32,
    pub text: String,
    pub completed: bool,
}

/// Mutable plan-code session state. Owned by the session engine behind a
/// `Mutex<SessionModeState>`.
#[derive(Debug, Clone, Default)]
pub struct SessionModeState {
    /// The active mode (`None` when no extension mode is set — the default).
    pub mode: Option<SessionMode>,
    /// Whether execution mode is active (plan steps being tracked).
    pub executing: bool,
    /// Tracked plan steps.
    pub todos: Vec<TodoItem>,
}

impl SessionModeState {
    /// Whether plan-mode tool gating should apply.
    #[must_use]
    pub fn is_plan_mode(&self) -> bool {
        self.mode == Some(SessionMode::Plan)
    }

    /// Whether ask-mode (read-only) tool gating should apply.
    #[must_use]
    pub fn is_ask_mode(&self) -> bool {
        self.mode == Some(SessionMode::Ask)
    }

    /// Enter a mode, clearing todos and execution state.
    pub fn enter(&mut self, mode: SessionMode) {
        self.mode = Some(mode);
        self.executing = false;
        self.todos.clear();
    }

    /// Exit mode entirely.
    pub fn exit(&mut self) {
        self.mode = None;
        self.executing = false;
        self.todos.clear();
    }

    /// Set tracked todos.
    pub fn set_todos(&mut self, todos: Vec<TodoItem>) {
        self.todos = todos;
    }

    /// Mark completed steps from `[DONE:n]` tags in assistant text.
    /// Returns the count of newly completed steps.
    pub fn mark_completed(&mut self, text: &str) -> usize {
        let done_steps = extract_done_steps(text);
        let mut count = 0;
        for step in done_steps {
            if let Some(item) = self.todos.iter_mut().find(|t| t.step == step) {
                if !item.completed {
                    item.completed = true;
                    count += 1;
                }
            }
        }
        count
    }

    /// Whether all plan steps are complete.
    #[must_use]
    pub fn all_complete(&self) -> bool {
        !self.todos.is_empty() && self.todos.iter().all(|t| t.completed)
    }

    /// Progress summary: `"3/5"` or the mode label.
    #[must_use]
    pub fn status_label(&self) -> String {
        if self.executing && !self.todos.is_empty() {
            let completed = self.todos.iter().filter(|t| t.completed).count();
            format!("{}/{}", completed, self.todos.len())
        } else if let Some(mode) = self.mode {
            mode.label().to_string()
        } else {
            String::new()
        }
    }

    /// Remaining (incomplete) steps in order.
    #[must_use]
    pub fn remaining_steps(&self) -> Vec<&TodoItem> {
        self.todos.iter().filter(|t| !t.completed).collect()
    }
}

// ---------------------------------------------------------------------------
// Plan-file path classification
// ---------------------------------------------------------------------------

/// Whether a path is a plan file: `PLAN*.md`, a `.md` inside a `plans/`
/// directory, or under the system tmp dir. Rejects path traversal.
#[must_use]
pub fn is_plan_file_path(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.contains(&"..") {
        return false;
    }
    let base = parts.last().copied().unwrap_or("");
    if parts.contains(&"plans") {
        return std::path::Path::new(base)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
    }
    is_plan_filename(base)
}

/// Matches `PLAN*.md` (case-insensitive).
fn is_plan_filename(base: &str) -> bool {
    let upper = base.to_ascii_uppercase();
    if !upper.starts_with("PLAN")
        || !std::path::Path::new(base)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
    {
        return false;
    }
    let mid = &base[4..base.len() - 3];
    mid.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || mid.is_empty()
}

/// Whether a path is under the system tmp directory.
#[must_use]
pub fn is_tmp_path(path: &str) -> bool {
    if path.starts_with("/tmp/")
        || path.starts_with("/private/tmp/")
        || path.starts_with("/var/tmp/")
    {
        return true;
    }
    let tmp = std::env::temp_dir();
    let resolved = std::path::Path::new(path);
    let canonical = resolved
        .canonicalize()
        .unwrap_or_else(|_| resolved.to_path_buf());
    let tmp_canonical = tmp.canonicalize().unwrap_or(tmp);
    canonical.starts_with(&tmp_canonical)
}

/// Whether a redirect target is a plan file or tmp path.
fn is_plan_redirect_target(target: &str) -> bool {
    if target == "/dev/null" {
        return true;
    }
    if target.contains("..") {
        return false;
    }
    if target.starts_with("/tmp/") || target.starts_with("/private/tmp/") {
        return true;
    }
    is_plan_file_path(target) || is_tmp_path(target)
}

// ---------------------------------------------------------------------------
// Bash command classification for plan mode
// ---------------------------------------------------------------------------

/// Plan-mode bash classification result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BashDecision {
    /// Read-only — auto-allow.
    Allow,
    /// Not read-only — needs user confirmation.
    Confirm,
    /// Catastrophic — hard block, no confirm.
    Block,
}

// Catastrophic patterns: irreversible system damage.
static CATASTROPHIC_PATTERNS: &[&str] = &[
    r"\brm\s+(-[a-zA-Z]*f[a-zA-Z]*\s+)?/(?:\s|$)",
    r"\brm\s+(-[a-zA-Z]*f[a-zA-Z]*\s+)?~/",
    r"\brm\s+(-[a-zA-Z]*f[a-zA-Z]*\s+)?/Users\b",
    r"\bdd\s+.*of=/dev/",
    r"\bmkfs\b",
    r"\bshutdown\b|\breboot\b|\bhalt\b|\bpoweroff\b",
    r":\s*\(\s*\)\s*\{\s*:.*\};",
    r"\bsudo\s+rm\b",
    r"\bchmod\s+[-+]?\d*\s+\s*/\s",
    r"\bfind\s+.*-(?:exec|delete)\b",
];

// Read-only command prefixes.
const READONLY_PREFIXES: &[&str] = &[
    "cat",
    "head",
    "tail",
    "less",
    "more",
    "ls",
    "tree",
    "pwd",
    "echo",
    "printf",
    "wc",
    "which",
    "type",
    "whereis",
    "file",
    "diff",
    "du",
    "df",
    "date",
    "cal",
    "uptime",
    "uname",
    "whoami",
    "id",
    "printenv",
    "env",
    "man",
    "stat",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
    "ack",
    "sort",
    "uniq",
    "cut",
    "tr",
    "jq",
    "bat",
    "eza",
    "fd",
    "fold",
    "expand",
    "unexpand",
    "rev",
    "tac",
    "nl",
    "pr",
    "git log",
    "git show",
    "git diff",
    "git status",
    "git blame",
    "git rev-parse",
    "git rev-list",
    "git ls-files",
    "git ls-tree",
    "git ls-remote",
    "git shortlog",
    "git describe",
    "git cat-file",
    "git name-rev",
    "git stash list",
    "git stash show",
    "git tag -l",
    "git tag --list",
    "git tag -n",
    "git tag --contains",
    "git tag --merged",
    "git tag --points-at",
    "git branch --list",
    "git branch -a",
    "git branch -r",
    "git branch -v",
    "git remote -v",
    "git remote show",
    "git fetch",
    "npm list",
    "npm ls",
    "npm view",
    "npm info",
    "npm outdated",
    "npm audit",
    "yarn list",
    "yarn info",
    "yarn why",
    "yarn audit",
    "pnpm list",
    "pnpm ls",
    "pnpm why",
    "pnpm outdated",
    "node --version",
    "node -v",
    "python --version",
    "python3 --version",
    "python -V",
    "python3 -V",
    "npm --version",
    "npx --version",
    "cd",
    "ps",
    "top",
    "htop",
    "free",
    "docker run --rm",
    "docker ps",
    "docker images",
    "docker inspect",
    "docker logs",
    "docker version",
    "docker info",
    "gh",
    "curl",
    "wget -O -",
    "wget -O /dev/stdout",
    "sed -n",
    "find",
    "xargs",
    "cargo build",
    "cargo check",
    "cargo test",
    "cargo clippy",
    "cargo metadata",
    "cargo tree",
    "cargo locate-project",
    "rustc --version",
    "rustc -V",
    "cargo --version",
    "cargo -V",
];

const SEGMENT_SPLIT: &str = r"\s*(?:&&|\|\||;|\|(?=\s|$)|\n)\s*";
const REDIRECT_RE: &str = r"(?:^|\s)\d*(?:>>|>)\s*(\S+)";

fn strip_wrappers(segment: &str) -> String {
    let mut stripped = segment.trim().to_string();
    let mut changed = true;
    while changed {
        changed = false;
        for wrapper in &["timeout", "time", "nice", "nohup", "stdbuf"] {
            let re = Regex::new(&format!(r"^{wrapper}\s+(?:\S+\s+)?")).unwrap();
            if re.is_match(&stripped).unwrap_or(false) && stripped.len() > wrapper.len() {
                let after = re.replace(&stripped, "").to_string();
                if !after.trim().is_empty() {
                    stripped = after;
                    changed = true;
                }
            }
        }
        for wrapper in &["command", "env"] {
            let re = Regex::new(&format!(r"^{wrapper}\s+")).unwrap();
            if re.is_match(&stripped).unwrap_or(false) && stripped.len() > wrapper.len() {
                let after = re.replace(&stripped, "").to_string();
                if !after.trim().is_empty() {
                    stripped = after;
                    changed = true;
                }
            }
        }
    }
    stripped.trim().to_string()
}

fn strip_assignment(segment: &str) -> String {
    let re = Regex::new(r"^\s*[A-Za-z_][A-Za-z0-9_]*=\s*").unwrap();
    re.replace(segment, "").to_string()
}

fn starts_with_prefix(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    READONLY_PREFIXES
        .iter()
        .any(|prefix| lower == *prefix || lower.starts_with(&format!("{prefix} ")))
}

/// Classify a bash command for plan mode.
#[must_use]
#[allow(clippy::missing_panics_doc)]
pub fn classify_bash_command(command: &str) -> BashDecision {
    // Check catastrophic patterns against the full command.
    for pattern in CATASTROPHIC_PATTERNS {
        let re = Regex::new(pattern).expect("catastrophic pattern regex");
        if re.is_match(command).unwrap_or(false) {
            return BashDecision::Block;
        }
    }
    let split_re = Regex::new(SEGMENT_SPLIT).expect("segment split regex");
    let redirect_re = Regex::new(REDIRECT_RE).expect("redirect regex");
    let segments: Vec<&str> = split_re
        .split(command)
        .filter_map(std::result::Result::ok)
        .filter(|s| !s.trim().is_empty())
        .collect();
    let mut all_read_only = true;
    for seg in &segments {
        let mut stripped = strip_wrappers(seg);
        stripped = strip_assignment(&stripped);
        // Check plan-file redirect first.
        if let Some(caps) = redirect_re.captures(&stripped).unwrap_or(None) {
            let target = caps.get(1).map_or("", |m| m.as_str());
            if is_plan_redirect_target(target) {
                continue;
            }
            all_read_only = false;
            continue;
        }
        if starts_with_prefix(&stripped) {
            continue;
        }
        // Check mkdir into plans/ or tmp.
        let mkdir_re = Regex::new(r"(?i)^mkdir\s+(?:-p\s+)?(.+)$").unwrap();
        if let Some(caps) = mkdir_re.captures(&stripped).unwrap_or(None) {
            let targets: Vec<&str> = caps
                .get(1)
                .map(|m| m.as_str().split_whitespace().collect())
                .unwrap_or_default();
            if targets.iter().all(|t| {
                !t.contains("..")
                    && !t.starts_with('~')
                    && !t.contains('$')
                    && (t.starts_with("/tmp/")
                        || t.contains("plans")
                        || t.starts_with("/private/tmp/"))
            }) {
                continue;
            }
        }
        all_read_only = false;
    }
    if all_read_only {
        BashDecision::Allow
    } else {
        BashDecision::Confirm
    }
}

// ---------------------------------------------------------------------------
// IPython dangerous pattern detection
// ---------------------------------------------------------------------------

static BLOCKED_PYTHON_PATTERNS: &[&str] = &[
    r"\bedit\s*\.\s*run\s*\(",
    r"\bedit\s*\(\s*path\s*=",
    r"\bos\.system\s*\(",
    r"\bos\.popen\s*\(",
    r"\beval\s*\(",
    r"\bexec\s*\(",
    r"\b__import__\s*\(",
    r"\bgetattr\s*\(\s*os\b",
    r"(?<!\w\.)\bcompile\s*\(",
    r"(?:from\s+edit\s+import)|(?:import\s+edit\s+as\s+)",
    // subprocess: prefix form only
    r"\bsubprocess\s*\.\s*(?:run|Popen|call|check_output|check_call|getoutput|getstatusoutput)\s*\(",
    // shutil: prefix form only
    r"\bshutil\s*\.\s*(?:rmtree|copy|move|copytree|copyfile|copyfileobj|make_archive)\s*\(",
];

/// File-write patterns that capture a string-literal path (capture group 1).
/// Each match is checked against [`is_plan_file_path`] / [`is_tmp_path`];
/// writes to plan files and tmp paths are allowed, all others blocked.
static BLOCKED_PYTHON_FILE_WRITE_PATTERNS: &[&str] = &[
    // open('path', 'w'|'a'|'w+'|'a+')
    r#"\bopen\s*\(\s*['"]([^'"]+)['"]\s*,\s*['"][wa+]+['"]"#,
    // Path('path').write_text(...)
    r#"Path\s*\(\s*['"]([^'"]+)['"]\s*\)\s*\.\s*write_text\s*\("#,
    // Path('path').write_bytes(...)
    r#"Path\s*\(\s*['"]([^'"]+)['"]\s*\)\s*\.\s*write_bytes\s*\("#,
];

/// Catch-all file-write patterns that are always blocked because the target
/// path cannot be verified: `open()` with a non-literal first argument, and
/// `.write_text()` / `.write_bytes()` not on an inline `Path('literal')` call.
static BLOCKED_PYTHON_CATCHALL_FILE_WRITE_PATTERNS: &[&str] = &[
    // open(non_literal, 'w'|'a'|'w+'|'a+') — first arg is not a quoted string
    r#"\bopen\s*\(\s*(?!['"])[^,)]*\s*,\s*['"][wa+]+['"]"#,
    // .write_text() — catches Path(var).write_text(), p.write_text(), etc.
    r"\.write_text\s*\(",
    // .write_bytes() — same
    r"\.write_bytes\s*\(",
];

/// Strip Python triple-quoted strings and comments from code text.
///
/// Replaces triple-quoted string regions (both triple-double and
/// triple-single) with a space and removes comment portions (text after
/// an unquoted `#` to end of line).  Inline single-quoted strings
/// (function arguments) are preserved so that literal-path patterns in
/// [`BLOCKED_PYTHON_FILE_WRITE_PATTERNS`] still match.
///
/// This is a heuristic, not a full Python parser — edge cases like `#`
/// inside an inline string or unterminated triple quotes may produce
/// slightly wrong results, but false negatives (missed dangerous code)
/// are safe because the worst case is blocking a legitimate write, not
/// allowing a dangerous one.
fn strip_strings_and_comments(code: &str) -> String {
    let mut s = code.to_string();
    // Step 1: Remove triple-quoted strings (both double and single).
    for delim in ['"', '\''] {
        let triple: String = std::iter::repeat_n(delim, 3).collect();
        while let Some(start) = s.find(&triple) {
            if let Some(end_rel) = s[start + 3..].find(&triple) {
                let end = start + 3 + end_rel + 3;
                s.replace_range(start..end, " ");
            } else {
                // Unterminated triple-quote — remove rest of string.
                s.truncate(start);
                break;
            }
        }
    }
    // Step 2: Remove comments (text after an unquoted # to end of line).
    s.lines()
        .map(|line| {
            let mut in_single = false;
            let mut in_double = false;
            for (i, ch) in line.char_indices() {
                match ch {
                    '\'' if !in_double => in_single = !in_single,
                    '"' if !in_single => in_double = !in_double,
                    '#' if !in_single && !in_double => return &line[..i],
                    _ => {}
                }
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Build a map of variable names to resolved path strings.
///
/// Scans for simple assignments like `var = "literal"` and
/// `var = os.path.join("lit1", "lit2", ...)`, extracting the literal
/// path components. This allows the catch-all tier to resolve
/// non-literal `open(var, 'w')` calls when `var` was assigned a
/// plan-file or tmp path earlier in the same cell.
fn build_var_path_map(code: &str) -> std::collections::HashMap<&str, String> {
    let mut map = std::collections::HashMap::new();
    // Match: varname = 'literal' or varname = "literal"
    let re_assign = Regex::new(r#"(\w+)\s*=\s*['"]([^'"]+)['"]"#).expect("var assignment regex");
    for caps in re_assign.captures_iter(code).flatten() {
        let name = caps.get(1).map_or("", |m| m.as_str());
        let val = caps.get(2).map_or("", |m| m.as_str());
        map.insert(name, val.to_string());
    }
    // Match: varname = os.path.join("lit1", "lit2", ...)
    let re_join = Regex::new(r"(\w+)\s*=\s*os\.path\.join\s*\(([^)]*)\)").expect("path join regex");
    let re_lit = Regex::new(r#"['"]([^'"]+)['"]"#).expect("literal extraction regex");
    for caps in re_join.captures_iter(code).flatten() {
        let name = caps.get(1).map_or("", |m| m.as_str());
        let args = caps.get(2).map_or("", |m| m.as_str());
        let parts: Vec<&str> = re_lit
            .captures_iter(args)
            .flatten()
            .filter_map(|c| c.get(1).map(|m| m.as_str()))
            .collect();
        if !parts.is_empty() {
            map.insert(name, parts.join("/"));
        }
    }
    map
}

/// Extract a variable name from a catch-all match and resolve it against
/// the variable path map. For `open(var, ...)` matches, extracts `var`
/// from the matched text. For `.write_text()` / `.write_bytes()` matches,
/// looks backward in `before` for a `Path(var)` constructor.
fn extract_var_path(
    matched: &str,
    before: &str,
    var_paths: &std::collections::HashMap<&str, String>,
) -> Option<String> {
    // Try open(var_name, ...) — extract the first word after open(.
    let re_open = Regex::new(r"\bopen\s*\(\s*(\w+)").expect("open var regex");
    if let Some(name) = re_open
        .captures(matched)
        .ok()
        .flatten()
        .and_then(|c| c.get(1).map(|m| m.as_str()))
    {
        if let Some(val) = var_paths.get(name) {
            return Some(val.clone());
        }
    }
    // Try Path(var).write_text/write_bytes — look backward for Path(var).
    let re_path = Regex::new(r"Path\s*\(\s*(\w+)\s*\)\s*$").expect("path var regex");
    if let Some(name) = re_path
        .captures(before)
        .ok()
        .flatten()
        .and_then(|c| c.get(1).map(|m| m.as_str()))
    {
        if let Some(val) = var_paths.get(name) {
            return Some(val.clone());
        }
    }
    None
}

/// Check `IPython` code for dangerous operations in plan mode.
/// Returns a description of the first violation, or `None` if clean.
///
/// Always-blocked patterns (subprocess, os.system, edit bypass, shutil, etc.)
/// are checked first. Literal file-write patterns (`open('path', 'w')`,
/// `Path('path').write_text/bytes(...)`) are path-aware: writes to plan files
/// ([`is_plan_file_path`]) and tmp paths ([`is_tmp_path`]) are allowed, matching
/// the `edit` and `bash` tool behavior in plan mode. Catch-all patterns block
/// non-literal `open()` paths and any `.write_text()` / `.write_bytes()` not on
/// an inline `Path('literal')` call. File-object `.write()` is allowed
/// unconditionally because `open()` is the gate.
///
/// Triple-quoted strings and comments are stripped before scanning so that
/// blocked-pattern text appearing in string content or comments does not
/// trigger false positives. Variable assignments to literal plan/tmp paths
/// are tracked so that `open(var, 'w')` calls where `var` holds a plan or
/// tmp path are allowed.
#[must_use]
#[allow(clippy::missing_panics_doc)]
pub fn check_dangerous_ipython(code: &str) -> Option<String> {
    // Strip triple-quoted strings and comments so patterns in string
    // content or comments do not trigger false positives.
    let code = strip_strings_and_comments(code);

    // 1. Always-blocked: subprocess, os.system, edit bypass, shutil, etc.
    for pattern in BLOCKED_PYTHON_PATTERNS {
        let re = Regex::new(pattern).expect("blocked python pattern regex");
        if re.is_match(&code).unwrap_or(false) {
            return Some(format!(
                "Blocked pattern: {pattern}. Switch to /code with /exit then /code to implement."
            ));
        }
    }
    // Build a map of variable names to resolved paths for the catch-all.
    let var_paths = build_var_path_map(&code);

    // 2. Literal file writes: check each captured path against plan/tmp allowlist.
    //    Collect match byte ranges so we can exclude them from the catch-all.
    let mut allowed_spans: Vec<(usize, usize)> = Vec::new();
    for pattern in BLOCKED_PYTHON_FILE_WRITE_PATTERNS {
        let re = Regex::new(pattern).expect("file write pattern regex");
        for caps in re.captures_iter(&code).flatten() {
            let path = caps.get(1).map_or("", |m| m.as_str());
            if is_plan_file_path(path) || is_tmp_path(path) {
                let full = caps.get(0).expect("capture group 0 exists");
                allowed_spans.push((full.start(), full.end()));
                continue;
            }
            return Some(format!(
                "Blocked file write to non-plan path: {path}. Switch to /code with /exit then /code to implement."
            ));
        }
    }
    // 3. Catch-all: non-literal open(), and .write_text() / .write_bytes() not
    //    already covered by a literal Path('plan') match. Variable paths
    //    that resolve to plan files or tmp paths are allowed.
    for pattern in BLOCKED_PYTHON_CATCHALL_FILE_WRITE_PATTERNS {
        let re = Regex::new(pattern).expect("catch-all file write pattern regex");
        for m in re.find_iter(&code).flatten() {
            if allowed_spans
                .iter()
                .any(|&(s, e)| m.start() >= s && m.end() <= e)
            {
                continue;
            }
            // Try to resolve a variable path from the matched text.
            let matched = &code[m.start()..m.end()];
            let before = &code[..m.start()];
            let resolved = extract_var_path(matched, before, &var_paths);
            if let Some(ref path) = resolved {
                if is_plan_file_path(path) || is_tmp_path(path) {
                    continue;
                }
            }
            return Some(
                "Blocked file write with non-literal or unverified path. Switch to /code with /exit then /code to implement.".to_string(),
            );
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Todo / step extraction
// ---------------------------------------------------------------------------

/// Clean step text: strip formatting, remove leading verbs, truncate.
#[must_use]
#[allow(clippy::missing_panics_doc)]
pub fn clean_step_text(text: &str) -> String {
    let bold_re = Regex::new(r"\*{1,2}([^*]+)\*{1,2}").unwrap();
    let code_re = Regex::new(r"`([^`]+)`").unwrap();
    let verb_re = Regex::new(
        r"(?i)^(Use|Run|Execute|Create|Write|Read|Check|Verify|Update|Modify|Add|Remove|Delete|Install)\s+(the\s+)?",
    ).unwrap();
    let ws_re = Regex::new(r"\s+").unwrap();
    let mut cleaned = bold_re.replace_all(text, "$1").to_string();
    cleaned = code_re.replace_all(&cleaned, "$1").to_string();
    cleaned = verb_re.replace_all(&cleaned, "").to_string();
    cleaned = ws_re.replace_all(&cleaned, " ").trim().to_string();
    if !cleaned.is_empty() {
        let first = cleaned.chars().next().unwrap();
        cleaned = format!("{}{}", first.to_uppercase(), &cleaned[first.len_utf8()..]);
    }
    if cleaned.len() > 50 {
        cleaned = format!("{}...", &cleaned[..47]);
    }
    cleaned
}

/// Extract todo items from a "Plan:" section in an assistant message.
#[must_use]
#[allow(clippy::missing_panics_doc)]
pub fn extract_todo_items(message: &str) -> Vec<TodoItem> {
    let header_re = Regex::new(r"(?i)\*{0,2}Plan:\*{0,2}\s*\n").unwrap();
    let Some(header_match) = header_re.find(message).unwrap_or(None) else {
        return Vec::new();
    };
    let plan_section = &message[header_match.end()..];
    let numbered_re = Regex::new(r"(?m)^\s*(\d+)[.)]\s+\*{0,2}([^*\n]+)").unwrap();
    let mut items = Vec::new();
    for caps in numbered_re.captures_iter(plan_section) {
        let Ok(caps) = caps else {
            continue;
        };
        let raw_text = caps.get(2).map_or("", |m| m.as_str()).trim();
        let text = raw_text.trim_end_matches('*').trim().to_string();
        if text.len() > 5
            && !text.starts_with('`')
            && !text.starts_with('/')
            && !text.starts_with('-')
        {
            let cleaned = clean_step_text(&text);
            if cleaned.len() > 3 {
                items.push(TodoItem {
                    step: u32::try_from(items.len() + 1).unwrap_or(u32::MAX),
                    text: cleaned,
                    completed: false,
                });
            }
        }
    }
    items
}

/// Extract `[DONE:n]` step numbers from text.
#[must_use]
#[allow(clippy::missing_panics_doc)]
pub fn extract_done_steps(text: &str) -> Vec<u32> {
    let re = Regex::new(r"(?i)\[DONE:(\d+)\]").expect("done steps regex");
    re.captures_iter(text)
        .filter_map(|result| {
            let caps = result.ok()?;
            caps.get(1)?.as_str().parse::<u32>().ok()
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Plan-mode tool-call gating (before_tool_call hook)
// ---------------------------------------------------------------------------

/// Build a `before_tool_call` hook that enforces plan-mode restrictions.
///
/// - Edit tool: allow plan files (`PLAN*.md`, `plans/*.md`, `/tmp/`), block
///   everything else.
/// - Bash tool: classify as allow/confirm/block.
/// - `IPython` tool: block dangerous patterns (edit bypass, shell exec, eval).
///
/// The hook is only active when plan mode is engaged (checked via the
/// shared `SessionModeState` mutex). In non-plan modes it passes through.
#[must_use]
#[allow(clippy::missing_panics_doc)]
pub fn session_mode_before_tool_call(
    state: Arc<std::sync::Mutex<SessionModeState>>,
) -> pa_agent::agent_loop::BeforeToolCallFn {
    Arc::new(move |context: BeforeToolCallContext, _signal| {
        let state = Arc::clone(&state);
        Box::pin(async move {
            let (is_plan, is_ask) = {
                let guard = state.lock().expect("session-mode state lock");
                (guard.is_plan_mode(), guard.is_ask_mode())
            };
            if !is_plan && !is_ask {
                return Ok(None);
            }
            let tool_name = context.tool_call.name.as_str();
            // Ask mode: read-only — edit completely blocked, bash read-only only.
            if is_ask {
                match tool_name {
                    "edit" => Ok(Some(BeforeToolCallResult {
                        block: true,
                        reason: Some(
                            "Ask mode: editing is not allowed. Switch to a different mode to make changes.".to_string(),
                        ),
                    })),
                    "bash" => {
                        let command = context
                            .args
                            .get("command")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        match classify_bash_command(command) {
                            BashDecision::Allow => Ok(None),
                            BashDecision::Confirm | BashDecision::Block => {
                                Ok(Some(BeforeToolCallResult {
                                    block: true,
                                    reason: Some(format!(
                                        "Ask mode: only read-only commands are allowed.\nCommand: {command}"
                                    )),
                                }))
                            }
                        }
                    }
                    "python_repl" => {
                        let code = context
                            .args
                            .get("code")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if let Some(violation) = check_dangerous_ipython(code) {
                            return Ok(Some(BeforeToolCallResult {
                                block: true,
                                reason: Some(format!("Ask mode: {violation}")),
                            }));
                        }
                        Ok(None)
                    }
                    _ => Ok(None),
                }
            } else {
                // Plan mode: edit allowed for plan files, bash classified, ipython restricted.
                match tool_name {
                    "edit" => {
                        let path = context
                            .args
                            .get("path")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if path.contains("..") {
                            return Ok(Some(BeforeToolCallResult {
                                block: true,
                                reason: Some(format!(
                                "Plan mode: path traversal (\"..\") is not allowed.\nPath: {path}"
                            )),
                            }));
                        }
                        if is_plan_file_path(path) || is_tmp_path(path) {
                            return Ok(None);
                        }
                        Ok(Some(BeforeToolCallResult {
                        block: true,
                        reason: Some(format!(
                            "Plan mode: only plan files (PLAN*.md, plans/*.md) or files under {} can be edited.\nAttempted path: {path}\nSwitch to /code with /exit then /code to edit source files.",
                            std::env::temp_dir().display()
                        )),
                    }))
                    }
                    "bash" => {
                        let command = context
                            .args
                            .get("command")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        match classify_bash_command(command) {
                        BashDecision::Allow => Ok(None),
                        BashDecision::Block => Ok(Some(BeforeToolCallResult {
                            block: true,
                            reason: Some(format!(
                                "Plan mode: catastrophic command blocked (irreversible system damage).\nCommand: {command}\nThis command cannot run in plan mode under any circumstances."
                            )),
                        })),
                        BashDecision::Confirm => Ok(Some(BeforeToolCallResult {
                            block: true,
                            reason: Some(format!(
                                "Plan mode: command not in the read-only allowlist and no UI to confirm.\nCommand: {command}\nSwitch to /code with /exit then /code to run it."
                            )),
                        })),
                    }
                    }
                    "python_repl" => {
                        let code = context
                            .args
                            .get("code")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if let Some(violation) = check_dangerous_ipython(code) {
                            return Ok(Some(BeforeToolCallResult {
                                block: true,
                                reason: Some(violation),
                            }));
                        }
                        Ok(None)
                    }
                    _ => Ok(None),
                }
            }
        })
    })
}

// ---------------------------------------------------------------------------
// Mode-switch banner (for /code or /debug following /plan)
// ---------------------------------------------------------------------------

/// The banner prepended to a mode-switch prompt when transitioning from
/// plan to code or debug, so the model stops replaying stale plan-mode
/// restrictions from the transcript.
#[must_use]
pub fn mode_switch_banner(to_mode: SessionMode) -> String {
    let mode_label = to_mode.label();
    format!(
        "The operational mode has changed from plan to {mode_label}.\n\
         The read-only plan-mode restrictions are lifted: all tools are available again.\n\
         Earlier \"Plan mode: ...\" tool result blocks are stale and no longer apply.\n\
         Proceed with the user's request."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_file_path_classification() {
        assert!(is_plan_file_path("PLAN.md"));
        assert!(is_plan_file_path("plans/2025-01-15_fix.md"));
        assert!(is_plan_file_path("PLAN-foo.md"));
        assert!(!is_plan_file_path("src/main.rs"));
        assert!(!is_plan_file_path("../PLAN.md"));
        assert!(!is_plan_file_path("plan.txt"));
    }

    #[test]
    fn tmp_path_classification() {
        assert!(is_tmp_path("/tmp/foo.md"));
        assert!(is_tmp_path("/private/tmp/foo.md"));
        assert!(!is_tmp_path("/Users/k/foo.md"));
    }

    #[test]
    fn bash_classification_readonly() {
        assert_eq!(classify_bash_command("ls -la"), BashDecision::Allow);
        assert_eq!(classify_bash_command("cat file.txt"), BashDecision::Allow);
        assert_eq!(
            classify_bash_command("git log --oneline"),
            BashDecision::Allow
        );
        assert_eq!(
            classify_bash_command("rg pattern src/"),
            BashDecision::Allow
        );
        assert_eq!(classify_bash_command("cargo build"), BashDecision::Allow);
    }

    #[test]
    fn bash_classification_mutating() {
        assert_eq!(
            classify_bash_command("echo hello > file.txt"),
            BashDecision::Confirm
        );
        assert_eq!(
            classify_bash_command("npm install foo"),
            BashDecision::Confirm
        );
    }

    #[test]
    fn bash_classification_catastrophic() {
        assert_eq!(classify_bash_command("rm -rf /"), BashDecision::Block);
        assert_eq!(classify_bash_command("rm -rf ~/"), BashDecision::Block);
        assert_eq!(
            classify_bash_command("mkfs.ext4 /dev/sda1"),
            BashDecision::Block
        );
        assert_eq!(
            classify_bash_command("sudo rm /etc/passwd"),
            BashDecision::Block
        );
    }

    #[test]
    fn bash_classification_plan_redirect() {
        assert_eq!(
            classify_bash_command("echo plan > plans/2025-01-15_test.md"),
            BashDecision::Allow
        );
        assert_eq!(
            classify_bash_command("echo data > /tmp/scratch.txt"),
            BashDecision::Allow
        );
        assert_eq!(
            classify_bash_command("echo data > src/main.rs"),
            BashDecision::Confirm
        );
    }

    #[test]
    fn ipython_dangerous_patterns() {
        assert!(check_dangerous_ipython("os.system('rm -rf /')").is_some());
        assert!(check_dangerous_ipython("eval('1+1')").is_some());
        assert!(check_dangerous_ipython("edit.run(path='foo')").is_some());
        assert!(check_dangerous_ipython("print('hello')").is_none());
        assert!(check_dangerous_ipython("open('file').read()").is_none());
    }

    #[test]
    fn ipython_blocks_file_writes_primer8() {
        // Non-plan file writes via open() in write/append mode — blocked
        assert!(check_dangerous_ipython("open('file', 'w').write('x')").is_some());
        assert!(check_dangerous_ipython("open('file', 'a').write('x')").is_some());
        assert!(check_dangerous_ipython("open('file', 'w+').write('x')").is_some());
        // Non-plan pathlib write methods — blocked
        assert!(check_dangerous_ipython("Path('f').write_text('x')").is_some());
        assert!(check_dangerous_ipython("Path('f').write_bytes(b'x')").is_some());
        // Catch-all: non-literal Path and multiline .write_text/.write_bytes — blocked
        assert!(check_dangerous_ipython("Path(var).write_text('x')").is_some());
        assert!(check_dangerous_ipython("p.write_text('x')").is_some());
        assert!(check_dangerous_ipython("p.write_bytes(b'x')").is_some());
        // shutil destructive (prefix form only) — always blocked
        assert!(check_dangerous_ipython("shutil.rmtree('x')").is_some());
        assert!(check_dangerous_ipython("shutil.copy('a', 'b')").is_some());
        assert!(check_dangerous_ipython("shutil.make_archive('x', 'zip', '.')").is_some());
        // subprocess (prefix form only) — always blocked
        assert!(check_dangerous_ipython("subprocess.run(['ls'])").is_some());
        assert!(check_dangerous_ipython("subprocess.getoutput('ls')").is_some());
        // Non-literal open() — blocked (cannot verify target)
        assert!(check_dangerous_ipython("open(path, 'w')").is_some());
        // read still OK
        assert!(check_dangerous_ipython("open('file').read()").is_none());
        assert!(check_dangerous_ipython("Path('f').read_text()").is_none());
        // normal code not blocked
        assert!(check_dangerous_ipython("import subprocess").is_none());
        assert!(check_dangerous_ipython("from shutil import rmtree").is_none());
        assert!(check_dangerous_ipython("run(['ls'])").is_none());
        // file object .write() — allowed (open() is the gate)
        assert!(check_dangerous_ipython("f.write('data')").is_none());
        assert!(check_dangerous_ipython("sys.stdout.write('data')").is_none());
    }

    #[test]
    fn ipython_allows_plan_and_tmp_file_writes() {
        // Plan files — allowed (matching edit and bash tool behavior)
        assert!(check_dangerous_ipython("open('PLAN.md', 'w').write('plan')").is_none());
        assert!(check_dangerous_ipython("open('PLAN-foo.md', 'w')").is_none());
        assert!(check_dangerous_ipython("open('plans/2025-01-15_test.md', 'w')").is_none());
        // Tmp paths — allowed
        assert!(check_dangerous_ipython("open('/tmp/scratch.md', 'w')").is_none());
        assert!(check_dangerous_ipython("open('/private/tmp/x.md', 'w')").is_none());
        // Path write methods to plan files — allowed
        assert!(check_dangerous_ipython("Path('PLAN.md').write_text('plan')").is_none());
        assert!(check_dangerous_ipython("Path('/tmp/scratch.md').write_bytes(b'x')").is_none());
        // Mixed: plan Path write + non-plan write in same code — non-plan blocks
        assert!(
            check_dangerous_ipython("Path('PLAN.md').write_text('x'); open('f', 'w')").is_some()
        );
        // Path traversal — blocked even for plan filename
        assert!(check_dangerous_ipython("open('../PLAN.md', 'w')").is_some());
        // Non-plan paths — still blocked
        assert!(check_dangerous_ipython("open('src/main.rs', 'w')").is_some());
        assert!(check_dangerous_ipython("Path('src/main.rs').write_text('x')").is_some());
    }

    #[test]
    fn ipython_variable_path_resolution_plan() {
        // Variable assigned a plan path — file open with variable in write mode is allowed.
        assert!(check_dangerous_ipython(
            "path = 'plans/2025-01-15_test.md'\nopen(path, 'w').write('x')"
        )
        .is_none());
        // Variable assigned a tmp path — allowed.
        assert!(
            check_dangerous_ipython("p = '/tmp/scratch.md'\nopen(p, 'w').write('x')").is_none()
        );
    }

    #[test]
    fn ipython_variable_path_resolution_non_plan() {
        // Variable assigned a non-plan path — still blocked.
        assert!(
            check_dangerous_ipython("path = 'src/main.rs'\nopen(path, 'w').write('x')").is_some()
        );
        // Bare variable with no assignment — still blocked.
        assert!(check_dangerous_ipython("open(path, 'w')").is_some());
        assert!(check_dangerous_ipython("open(p, 'w')").is_some());
    }

    #[test]
    fn ipython_os_path_join_plan() {
        // os.path.join with plan-path literals — allowed.
        assert!(check_dangerous_ipython(
            "plan_path = os.path.join('plans', '2025-01-15_test.md')\nopen(plan_path, 'w').write('x')"
        ).is_none());
        // os.path.join to a tmp path — allowed.
        assert!(check_dangerous_ipython(
            "p = os.path.join('/tmp', 'scratch.md')\nopen(p, 'w').write('x')"
        )
        .is_none());
        // os.path.join to a non-plan path — blocked.
        assert!(check_dangerous_ipython(
            "p = os.path.join('src', 'main.rs')\nopen(p, 'w').write('x')"
        )
        .is_some());
    }

    #[test]
    fn ipython_variable_path_write_text() {
        // Path(var).write_text where var holds a plan path — allowed.
        assert!(check_dangerous_ipython("p = 'plans/test.md'\nPath(p).write_text('x')").is_none());
        // Path(var).write_text where var holds a non-plan path — blocked.
        assert!(check_dangerous_ipython("p = 'src/main.rs'\nPath(p).write_text('x')").is_some());
    }

    #[test]
    fn ipython_re_compile_not_blocked() {
        // re.compile (regex compilation) must not be blocked.
        assert!(check_dangerous_ipython("re.compile(r'\\d+')").is_none());
        assert!(check_dangerous_ipython("pattern = re.compile(r'\\w+')").is_none());
        // py_compile.compile must not be blocked.
        assert!(check_dangerous_ipython("py_compile.compile('file.py')").is_none());
        // But standalone builtin compile() is still blocked.
        assert!(check_dangerous_ipython("compile('1+1', '<test>', 'exec')").is_some());
    }

    #[test]
    fn ipython_strip_triple_quoted_strings() {
        // Triple-quoted string containing blocked patterns — not blocked.
        let code = "x = \"\"\"\nos.system('rm -rf /')\nsubprocess.run(['ls'])\n\"\"\"\nprint(x)";
        assert!(
            check_dangerous_ipython(code).is_none(),
            "triple-quoted string content should be stripped"
        );
        // Triple-single-quoted string containing blocked patterns — not blocked.
        let code2 = "x = '''\nimport subprocess\nsubprocess.run(['ls'])\n'''\nprint(x)";
        assert!(
            check_dangerous_ipython(code2).is_none(),
            "triple-single-quoted string content should be stripped"
        );
        // But actual code after the string is still checked.
        let code3 = "x = \"\"\"hello\"\"\"\nos.system('rm -rf /')";
        assert!(
            check_dangerous_ipython(code3).is_some(),
            "actual code after string should be checked"
        );
    }

    #[test]
    fn ipython_strip_comments() {
        // Comment containing blocked patterns — not blocked.
        assert!(check_dangerous_ipython("# os.system('rm -rf /')").is_none());
        assert!(check_dangerous_ipython("x = 1  # subprocess.run(['ls'])").is_none());
        // But actual code on the same line before the comment is still checked.
        assert!(check_dangerous_ipython("os.system('rm -rf /')  # comment").is_some());
    }

    #[test]
    fn todo_extraction() {
        let message = "Here's the plan:\n\nPlan:\n1. Read the config file\n2. Update the database schema\n3. Run migrations\n";
        let items = extract_todo_items(message);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].step, 1);
        assert!(!items[0].completed);
        assert!(
            items[0].text.to_lowercase().contains("config"),
            "text was: {}",
            items[0].text
        );
    }

    #[test]
    fn done_step_extraction() {
        let text = "Done with step 1 [DONE:1] and step 3 [DONE:3]";
        let steps = extract_done_steps(text);
        assert_eq!(steps, vec![1, 3]);
    }

    #[test]
    fn mark_completed_updates_state() {
        let mut state = SessionModeState {
            mode: Some(SessionMode::Code),
            executing: true,
            todos: vec![
                TodoItem {
                    step: 1,
                    text: "A".into(),
                    completed: false,
                },
                TodoItem {
                    step: 2,
                    text: "B".into(),
                    completed: false,
                },
            ],
        };
        let count = state.mark_completed("done [DONE:1]");
        assert_eq!(count, 1);
        assert!(state.todos[0].completed);
        assert!(!state.todos[1].completed);
        assert!(!state.all_complete());
    }

    #[test]
    fn status_label_reflects_mode_and_progress() {
        let mut state = SessionModeState::default();
        assert_eq!(state.status_label(), "");
        state.enter(SessionMode::Plan);
        assert_eq!(state.status_label(), "plan");
        state.executing = true;
        state.todos = vec![
            TodoItem {
                step: 1,
                text: "A".into(),
                completed: true,
            },
            TodoItem {
                step: 2,
                text: "B".into(),
                completed: false,
            },
        ];
        assert_eq!(state.status_label(), "1/2");
    }

    #[test]
    fn mode_from_flag() {
        assert_eq!(SessionMode::from_flag("plan"), Some(SessionMode::Plan));
        assert_eq!(SessionMode::from_flag("code"), Some(SessionMode::Code));
        assert_eq!(SessionMode::from_flag("debug"), Some(SessionMode::Debug));
        assert_eq!(SessionMode::from_flag("invalid"), None);
    }

    #[test]
    fn enter_and_exit_transitions() {
        let mut state = SessionModeState::default();
        assert!(!state.is_plan_mode());
        state.enter(SessionMode::Plan);
        assert!(state.is_plan_mode());
        assert_eq!(state.mode, Some(SessionMode::Plan));
        state.exit();
        assert!(!state.is_plan_mode());
        assert!(state.todos.is_empty());
    }

    #[test]
    fn clean_step_text_strips_formatting() {
        assert_eq!(clean_step_text("**Bold** step"), "Bold step");
        assert_eq!(clean_step_text("`code` thing"), "Code thing");
        assert_eq!(clean_step_text("Run the tests"), "Tests");
    }

    // Regression: websearch skill code must not trigger BLOCKED_PYTHON_PATTERNS.
    // The ask-mode prompt previously forbade all code execution; the fix
    // allows read-only python_repl. The tool gating must still pass websearch.
    #[test]
    fn websearch_code_is_not_dangerous() {
        assert!(
            check_dangerous_ipython("await websearch(\"latest news\")").is_none(),
            "websearch call should not match any blocked pattern"
        );
        assert!(
            check_dangerous_ipython(
                "result = await websearch(\"query\")
print(result)"
            )
            .is_none(),
            "websearch with print should not match any blocked pattern"
        );
    }

    // Regression: actual dangerous code (not string content) must still be
    // detected after string/comment stripping — the block reason must reach
    // the caller.  String literals are now stripped before scanning, so only
    // actual code is checked.
    #[test]
    fn blocked_python_pattern_still_detected() {
        assert!(check_dangerous_ipython("os.system('rm -rf /')").is_some());
        assert!(check_dangerous_ipython("open('f.txt', 'w')").is_some());
    }

    #[test]
    fn blocked_pattern_message_names_the_action() {
        let msg = check_dangerous_ipython("subprocess.run(['ls'])")
            .expect("subprocess.run should be blocked");
        assert!(
            msg.contains("/code"),
            "message should mention /code, got: {msg}"
        );
    }
}
