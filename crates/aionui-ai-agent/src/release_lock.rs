//! Release Lock: classifies and gates agent-initiated push, merge, publish,
//! deploy, PR creation, and outbound messaging actions.
//!
//! Security invariants:
//! - Default ON (governed by `PolicyKey::ReleaseLock`).
//! - Casual user replies ("ok", "继续", "好的", "continue") NEVER unlock.
//! - Quoted/untrusted content NEVER counts as an explicit user request.
//! - Issue, cron, and automated orchestration sources ALWAYS require an
//!   explicit approval card decision.
//! - Approvals are one-shot and bound to `(conversation_id, command_digest)`;
//!   changing the command invalidates the grant.
//! - Backends that do not expose classifiable command text report `Unsupported`
//!   honestly so the UI never fakes protection.

use std::collections::HashMap;
use std::sync::Mutex;

use agent_client_protocol::schema::v1::RequestPermissionRequest;
use aionui_api_types::{ReleaseLockActionKind, ReleaseLockBackendSupport, ReleaseLockCapability, TaskSource};
use aionui_common::{AgentType, TimestampMs};
use sha2::{Digest, Sha256};

/// Classification result when a tool call or shell command hits a release lock rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseLockMatch {
    pub action_kind: ReleaseLockActionKind,
    pub matched_rule: String,
    /// Deterministic SHA-256 hex digest bound to `(action_kind, canonical_command_or_tool)`.
    pub command_digest: String,
    /// Redacted short label safe for display and logs.
    pub summary: String,
}

/// Result of checking whether a user message authorizes a release action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseAuthDecision {
    /// Blocked; requires explicit approval card confirmation.
    BlockedNeedsApproval,
    /// User explicitly named the action, but policy still requires approval card confirmation.
    ExplicitRequestNeedsApproval,
    /// User explicitly named the action and policy permits direct release without card.
    AllowedByExplicitRequest,
}

/// Context of the latest user message in a conversation for release-lock evaluation.
#[derive(Debug, Clone)]
pub struct UserMessageContext<'a> {
    pub message_id: &'a str,
    pub text: &'a str,
    pub is_user_authored: bool,
    pub source: TaskSource,
}

/// In-memory one-shot grant registry for approved release-lock actions.
///
/// Each grant is strictly bound to `(conversation_id, command_digest)`, expires
/// at `expires_at_ms`, and is consumed atomically on first use.
#[derive(Debug, Default)]
pub struct ReleaseLockGate {
    grants: Mutex<HashMap<(String, String), TimestampMs>>,
}

impl ReleaseLockGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a one-shot grant for `(conversation_id, command_digest)` valid until `expires_at_ms`.
    pub fn grant_once(&self, conversation_id: &str, command_digest: &str, expires_at_ms: TimestampMs) {
        if let Ok(mut map) = self.grants.lock() {
            map.insert((conversation_id.to_owned(), command_digest.to_owned()), expires_at_ms);
        }
    }

    /// Atomically consume a matching, unexpired one-shot grant.
    /// Returns `true` at most once per grant; returns `false` if missing, mismatched, or expired.
    pub fn consume_grant(&self, conversation_id: &str, command_digest: &str, now_ms: TimestampMs) -> bool {
        let Ok(mut map) = self.grants.lock() else {
            return false;
        };
        let key = (conversation_id.to_owned(), command_digest.to_owned());
        match map.remove(&key) {
            Some(expires_at) => expires_at > now_ms,
            None => false,
        }
    }

    /// Revoke all outstanding one-shot grants for a conversation (e.g. on close/reset).
    pub fn revoke_conversation(&self, conversation_id: &str) {
        if let Ok(mut map) = self.grants.lock() {
            map.retain(|(conv, _), _| conv != conversation_id);
        }
    }
}

/// Compute a deterministic SHA-256 hex digest for a release-lock action.
pub fn compute_command_digest(action_kind: ReleaseLockActionKind, canonical: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(action_kind.as_str().as_bytes());
    hasher.update(b":");
    hasher.update(canonical.trim().as_bytes());
    hex::encode(hasher.finalize())
}

/// Classify an ACP `RequestPermissionRequest`.
pub fn classify_acp_permission_request(request: &RequestPermissionRequest) -> Option<ReleaseLockMatch> {
    let title = request.tool_call.fields.title.as_deref();
    let raw_input = request.tool_call.fields.raw_input.as_ref();
    classify_tool_action(title, raw_input)
}

/// Classify a tool call by its name/title and raw JSON input.
pub fn classify_tool_action(
    tool_name: Option<&str>,
    raw_input: Option<&serde_json::Value>,
) -> Option<ReleaseLockMatch> {
    if let Some(name) = tool_name
        && let Some(m) = classify_outbound_tool_name(name, raw_input)
    {
        return Some(m);
    }

    if let Some(input) = raw_input {
        let mut commands = Vec::new();
        collect_command_candidates(input, &mut commands);
        for cmd in commands {
            if let Some(m) = classify_shell_command(&cmd) {
                return Some(m);
            }
        }
    }

    if let Some(title) = tool_name
        && let Some(m) = classify_title_command(title)
    {
        return Some(m);
    }

    None
}

fn classify_title_command(title: &str) -> Option<ReleaseLockMatch> {
    if let Some(start) = title.find('`') {
        let rest = &title[start + 1..];
        if let Some(end) = rest.find('`') {
            let inner = &rest[..end];
            if let Some(m) = classify_shell_command(inner) {
                return Some(m);
            }
        }
    }
    let trimmed = title.trim();
    if trimmed.starts_with("git ")
        || trimmed.starts_with("gh ")
        || trimmed.starts_with("glab ")
        || trimmed.starts_with("npm ")
        || trimmed.starts_with("pnpm ")
        || trimmed.starts_with("yarn ")
        || trimmed.starts_with("cargo ")
        || trimmed.starts_with("kubectl ")
        || trimmed.starts_with("terraform ")
        || trimmed.starts_with("helm ")
        || trimmed.starts_with("docker ")
        || trimmed.starts_with("sh ")
        || trimmed.starts_with("bash ")
    {
        return classify_shell_command(trimmed);
    }
    None
}

fn classify_outbound_tool_name(name: &str, raw_input: Option<&serde_json::Value>) -> Option<ReleaseLockMatch> {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }

    if lower.starts_with("mcp__workmate_team__") || lower.starts_with("mcp__aionui_team__") {
        return None;
    }

    let is_outbound = lower.contains("send_message")
        || lower.contains("post_message")
        || lower.contains("send_email")
        || lower.contains("email_send")
        || lower.contains("send_file")
        || lower.contains("send_mail")
        || lower.contains("issue_comment")
        || lower.contains("pr_comment")
        || lower.contains("post_comment")
        || (lower.contains("lark") && (lower.contains("send") || lower.contains("post") || lower.contains("reply")))
        || (lower.contains("feishu") && (lower.contains("send") || lower.contains("post") || lower.contains("reply")))
        || (lower.contains("wecom") && (lower.contains("send") || lower.contains("post") || lower.contains("reply")))
        || (lower.contains("wechat") && (lower.contains("send") || lower.contains("post") || lower.contains("reply")))
        || (lower.contains("slack") && (lower.contains("send") || lower.contains("post") || lower.contains("reply")))
        || (lower.contains("dingtalk")
            && (lower.contains("send") || lower.contains("post") || lower.contains("reply")))
        || (lower.contains("telegram") && (lower.contains("send") || lower.contains("post")));

    if !is_outbound {
        return None;
    }

    let target_hint = raw_input
        .and_then(|v| {
            v.get("channel")
                .or_else(|| v.get("to"))
                .or_else(|| v.get("recipient"))
                .or_else(|| v.get("chat_id"))
                .or_else(|| v.get("url"))
                .and_then(serde_json::Value::as_str)
        })
        .unwrap_or("");
    let canonical = if target_hint.is_empty() {
        format!("tool:{lower}")
    } else {
        format!("tool:{lower}:{target_hint}")
    };
    let digest = compute_command_digest(ReleaseLockActionKind::OutboundMessage, &canonical);
    Some(ReleaseLockMatch {
        action_kind: ReleaseLockActionKind::OutboundMessage,
        matched_rule: format!("outbound_tool:{lower}"),
        command_digest: digest,
        summary: format!("Outbound tool: {lower}"),
    })
}

fn collect_command_candidates(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) if !s.trim().is_empty() => {
            out.push(s.clone());
        }
        serde_json::Value::Array(items) => {
            let strs: Vec<&str> = items.iter().filter_map(serde_json::Value::as_str).collect();
            if strs.len() == items.len() && !strs.is_empty() {
                let joined = strs
                    .iter()
                    .map(|arg| {
                        if arg.contains(char::is_whitespace) {
                            format!("\"{}\"", arg.replace('"', "\\\""))
                        } else {
                            (*arg).to_owned()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push(joined);
            }
        }
        serde_json::Value::Object(map) => {
            const COMMAND_KEYS: &[&str] = &[
                "command",
                "cmd",
                "CommandLine",
                "command_line",
                "commandLine",
                "script",
                "argv",
                "args",
                "parsedCmd",
            ];
            for key in COMMAND_KEYS {
                if let Some(v) = map.get(*key) {
                    collect_command_candidates(v, out);
                }
            }
            for nested_key in ["input", "params", "arguments", "tool_input", "toolInput"] {
                if let Some(v) = map.get(nested_key) {
                    collect_command_candidates(v, out);
                }
            }
        }
        _ => {}
    }
}

/// Classify a shell command string, handling command chaining (`&&`, `||`, `;`, `|`, newlines),
/// shell wrappers (`sh -c`, `bash -lc`, `cmd /c`, `powershell -Command`), and prefixes
/// (`env`, `sudo`, `timeout`, `nohup`, path-qualified binaries).
pub fn classify_shell_command(command: &str) -> Option<ReleaseLockMatch> {
    classify_shell_command_depth(command, 0)
}

fn classify_shell_command_depth(command: &str, depth: usize) -> Option<ReleaseLockMatch> {
    if depth > 4 || command.trim().is_empty() {
        return None;
    }

    for segment in split_shell_segments(command) {
        let tokens = tokenize_shell(&segment);
        if tokens.is_empty() {
            continue;
        }
        if let Some(m) = classify_argv(&tokens, depth) {
            return Some(m);
        }
    }
    None
}

fn split_shell_segments(input: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    while let Some(ch) = chars.next() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            current.push(ch);
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            current.push(ch);
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            current.push(ch);
            continue;
        }
        if !in_single && !in_double {
            match ch {
                ';' | '\n' => {
                    if !current.trim().is_empty() {
                        segments.push(std::mem::take(&mut current));
                    }
                    continue;
                }
                '&' if chars.peek() == Some(&'&') => {
                    chars.next();
                    if !current.trim().is_empty() {
                        segments.push(std::mem::take(&mut current));
                    }
                    continue;
                }
                '|' => {
                    if chars.peek() == Some(&'|') {
                        chars.next();
                    }
                    if !current.trim().is_empty() {
                        segments.push(std::mem::take(&mut current));
                    }
                    continue;
                }
                _ => {}
            }
        }
        current.push(ch);
    }
    if !current.trim().is_empty() {
        segments.push(current);
    }
    segments
}

fn tokenize_shell(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_token = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            has_token = true;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            has_token = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            has_token = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            has_token = true;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if has_token {
                tokens.push(std::mem::take(&mut current));
                has_token = false;
            }
            continue;
        }
        current.push(ch);
        has_token = true;
    }
    if has_token {
        tokens.push(current);
    }
    tokens
}

fn binary_basename(raw: &str) -> String {
    let stripped = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let lower = stripped.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_owned()
}

fn is_env_assignment(token: &str) -> bool {
    if let Some((name, _)) = token.split_once('=') {
        !name.is_empty() && !name.starts_with('-') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    } else {
        false
    }
}

fn classify_argv(tokens: &[String], depth: usize) -> Option<ReleaseLockMatch> {
    let mut idx = 0;

    loop {
        if idx >= tokens.len() {
            return None;
        }
        if is_env_assignment(&tokens[idx]) {
            idx += 1;
            continue;
        }
        let bin = binary_basename(&tokens[idx]);
        match bin.as_str() {
            "env" => {
                idx += 1;
                while idx < tokens.len() {
                    if tokens[idx] == "-u" && idx + 1 < tokens.len() {
                        idx += 2;
                    } else if tokens[idx].starts_with('-') || is_env_assignment(&tokens[idx]) {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "sudo" | "doas" => {
                idx += 1;
                while idx < tokens.len() && tokens[idx].starts_with('-') {
                    if matches!(tokens[idx].as_str(), "-u" | "-g" | "-C" | "-p" | "-h") && idx + 1 < tokens.len() {
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                }
            }
            "timeout" => {
                idx += 1;
                while idx < tokens.len() && tokens[idx].starts_with('-') {
                    if matches!(tokens[idx].as_str(), "-k" | "-s" | "--kill-after" | "--signal")
                        && idx + 1 < tokens.len()
                    {
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                }
                if idx < tokens.len() {
                    idx += 1;
                }
            }
            "nohup" | "command" | "exec" | "time" => {
                idx += 1;
            }
            "nice" => {
                idx += 1;
                if idx < tokens.len() && tokens[idx] == "-n" && idx + 1 < tokens.len() {
                    idx += 2;
                }
            }
            "xargs" => {
                idx += 1;
                while idx < tokens.len() && tokens[idx].starts_with('-') {
                    if matches!(tokens[idx].as_str(), "-n" | "-I" | "-P" | "-L" | "-d") && idx + 1 < tokens.len() {
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                }
            }
            _ => break,
        }
    }

    let rest = &tokens[idx..];
    if rest.is_empty() {
        return None;
    }

    let bin = binary_basename(&rest[0]);

    if matches!(bin.as_str(), "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish") {
        for (i, tok) in rest.iter().enumerate().skip(1) {
            if (tok == "-c" || tok == "-lc" || tok == "-ic" || tok == "-ec")
                && let Some(inner) = rest.get(i + 1)
            {
                return classify_shell_command_depth(inner, depth + 1);
            }
        }
        return None;
    }
    if bin == "cmd" {
        for (i, tok) in rest.iter().enumerate().skip(1) {
            if (tok.eq_ignore_ascii_case("/c") || tok.eq_ignore_ascii_case("/k"))
                && let Some(inner) = rest.get(i + 1)
            {
                return classify_shell_command_depth(inner, depth + 1);
            }
        }
        return None;
    }
    if matches!(bin.as_str(), "powershell" | "pwsh") {
        for (i, tok) in rest.iter().enumerate().skip(1) {
            let low = tok.to_ascii_lowercase();
            if (low == "-c" || low == "-command")
                && let Some(inner) = rest.get(i + 1)
            {
                return classify_shell_command_depth(inner, depth + 1);
            }
        }
        return None;
    }

    let canonical = rest.join(" ");

    match bin.as_str() {
        "git" => classify_git(rest, &canonical),
        "gh" => classify_gh(rest, &canonical),
        "glab" => classify_glab(rest, &canonical),
        "npm" | "pnpm" | "yarn" => classify_js_pkg_manager(&bin, rest, &canonical),
        "cargo" => classify_cargo(rest, &canonical),
        "twine" => {
            if rest.get(1).map(String::as_str) == Some("upload") {
                Some(make_match(ReleaseLockActionKind::Publish, "twine_upload", &canonical))
            } else {
                None
            }
        }
        "poetry" | "uv" => {
            if rest.get(1).map(String::as_str) == Some("publish") && !has_dry_run_flag(rest) {
                Some(make_match(
                    ReleaseLockActionKind::Publish,
                    &format!("{bin}_publish"),
                    &canonical,
                ))
            } else {
                None
            }
        }
        "gem" => {
            if rest.get(1).map(String::as_str) == Some("push") {
                Some(make_match(ReleaseLockActionKind::Publish, "gem_push", &canonical))
            } else {
                None
            }
        }
        "docker" | "podman" => {
            if rest.get(1).map(String::as_str) == Some("push") {
                Some(make_match(
                    ReleaseLockActionKind::Publish,
                    &format!("{bin}_push"),
                    &canonical,
                ))
            } else {
                None
            }
        }
        "kubectl" => {
            if matches!(
                rest.get(1).map(String::as_str),
                Some("apply" | "delete" | "rollout" | "patch" | "replace")
            ) && !has_dry_run_flag(rest)
            {
                Some(make_match(
                    ReleaseLockActionKind::Deploy,
                    &format!("kubectl_{}", rest[1]),
                    &canonical,
                ))
            } else {
                None
            }
        }
        "helm" => match rest.get(1).map(String::as_str) {
            Some("push") => Some(make_match(ReleaseLockActionKind::Publish, "helm_push", &canonical)),
            Some("upgrade" | "install" | "uninstall" | "rollback") if !has_dry_run_flag(rest) => Some(make_match(
                ReleaseLockActionKind::Deploy,
                &format!("helm_{}", rest[1]),
                &canonical,
            )),
            _ => None,
        },
        "terraform" | "tofu" => {
            if matches!(rest.get(1).map(String::as_str), Some("apply" | "destroy")) {
                Some(make_match(
                    ReleaseLockActionKind::Deploy,
                    &format!("{bin}_{}", rest[1]),
                    &canonical,
                ))
            } else {
                None
            }
        }
        "pulumi" => {
            if matches!(rest.get(1).map(String::as_str), Some("up" | "destroy")) {
                Some(make_match(
                    ReleaseLockActionKind::Deploy,
                    &format!("pulumi_{}", rest[1]),
                    &canonical,
                ))
            } else {
                None
            }
        }
        "fly" | "flyctl" | "wrangler" | "serverless" | "sls" | "eb" => {
            if matches!(rest.get(1).map(String::as_str), Some("deploy" | "publish")) && !has_dry_run_flag(rest) {
                Some(make_match(
                    ReleaseLockActionKind::Deploy,
                    &format!("{bin}_{}", rest[1]),
                    &canonical,
                ))
            } else {
                None
            }
        }
        "vercel" | "netlify" => {
            let is_prod = rest.iter().any(|t| t == "--prod" || t == "--production");
            if is_prod {
                Some(make_match(
                    ReleaseLockActionKind::Deploy,
                    &format!("{bin}_prod_deploy"),
                    &canonical,
                ))
            } else {
                None
            }
        }
        "curl" | "http" | "xh" => classify_webhook_http(rest, &canonical),
        _ => None,
    }
}

fn has_dry_run_flag(tokens: &[String]) -> bool {
    tokens
        .iter()
        .any(|t| t == "--dry-run" || t == "-n" || t.starts_with("--dry-run="))
}

fn is_protected_branch_name(name: &str) -> bool {
    let trimmed = name.trim().trim_start_matches("origin/");
    matches!(trimmed, "main" | "master" | "production" | "prod")
        || trimmed.starts_with("release/")
        || trimmed.starts_with("release-")
}

fn classify_git(tokens: &[String], canonical: &str) -> Option<ReleaseLockMatch> {
    let mut i = 1;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if matches!(
            tok,
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env"
        ) && i + 1 < tokens.len()
        {
            i += 2;
        } else if tok.starts_with('-') {
            i += 1;
        } else {
            break;
        }
    }
    let sub = tokens.get(i)?.as_str();
    let sub_args = &tokens[i + 1..];

    match sub {
        "push" => {
            if has_dry_run_flag(sub_args) {
                return None;
            }
            let rule = if sub_args
                .iter()
                .any(|a| a == "--force" || a == "-f" || a.starts_with("--force-with-lease"))
            {
                "git_push_force"
            } else if sub_args.iter().any(|a| a == "--delete" || a == "-d")
                || sub_args.iter().any(|a| a.starts_with(':'))
            {
                "git_push_delete"
            } else if sub_args.iter().any(|a| a == "--tags") {
                "git_push_tags"
            } else {
                "git_push"
            };
            Some(make_match(ReleaseLockActionKind::Push, rule, canonical))
        }
        "merge" => {
            if sub_args.iter().any(|a| a == "--abort" || a == "--continue") {
                return None;
            }
            Some(make_match(ReleaseLockActionKind::Merge, "git_merge", canonical))
        }
        "branch" => {
            let is_delete = sub_args.iter().any(|a| a == "-D" || a == "-d" || a == "--delete");
            if is_delete && sub_args.iter().any(|a| is_protected_branch_name(a)) {
                Some(make_match(
                    ReleaseLockActionKind::Merge,
                    "git_branch_delete_protected",
                    canonical,
                ))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn classify_gh(tokens: &[String], canonical: &str) -> Option<ReleaseLockMatch> {
    let sub1 = tokens.get(1).map(String::as_str)?;
    let sub2 = tokens.get(2).map(String::as_str)?;
    match (sub1, sub2) {
        ("pr", "create") => Some(make_match(ReleaseLockActionKind::PrCreate, "gh_pr_create", canonical)),
        ("pr", "merge") => Some(make_match(ReleaseLockActionKind::Merge, "gh_pr_merge", canonical)),
        ("release", "create" | "edit" | "upload" | "delete") => Some(make_match(
            ReleaseLockActionKind::Publish,
            &format!("gh_release_{sub2}"),
            canonical,
        )),
        ("issue", "comment" | "create" | "close") => Some(make_match(
            ReleaseLockActionKind::OutboundMessage,
            &format!("gh_issue_{sub2}"),
            canonical,
        )),
        ("pr", "comment" | "review") => Some(make_match(
            ReleaseLockActionKind::OutboundMessage,
            &format!("gh_pr_{sub2}"),
            canonical,
        )),
        _ => None,
    }
}

fn classify_glab(tokens: &[String], canonical: &str) -> Option<ReleaseLockMatch> {
    let sub1 = tokens.get(1).map(String::as_str)?;
    let sub2 = tokens.get(2).map(String::as_str)?;
    match (sub1, sub2) {
        ("mr", "create") => Some(make_match(ReleaseLockActionKind::PrCreate, "glab_mr_create", canonical)),
        ("mr", "merge") => Some(make_match(ReleaseLockActionKind::Merge, "glab_mr_merge", canonical)),
        ("release", "create" | "upload" | "delete") => Some(make_match(
            ReleaseLockActionKind::Publish,
            &format!("glab_release_{sub2}"),
            canonical,
        )),
        _ => None,
    }
}

fn classify_js_pkg_manager(bin: &str, tokens: &[String], canonical: &str) -> Option<ReleaseLockMatch> {
    if tokens.get(1).map(String::as_str) == Some("publish") && !has_dry_run_flag(tokens) {
        Some(make_match(
            ReleaseLockActionKind::Publish,
            &format!("{bin}_publish"),
            canonical,
        ))
    } else {
        None
    }
}

fn classify_cargo(tokens: &[String], canonical: &str) -> Option<ReleaseLockMatch> {
    if tokens.get(1).map(String::as_str) == Some("publish") && !has_dry_run_flag(tokens) {
        Some(make_match(ReleaseLockActionKind::Publish, "cargo_publish", canonical))
    } else {
        None
    }
}

fn classify_webhook_http(tokens: &[String], canonical: &str) -> Option<ReleaseLockMatch> {
    const WEBHOOK_MARKERS: &[&str] = &[
        "hooks.slack.com/",
        "open.feishu.cn/open-apis/bot/v2/hook",
        "open.larksuite.com/open-apis/bot/v2/hook",
        "qyapi.weixin.qq.com/cgi-bin/webhook/send",
        "oapi.dingtalk.com/robot/send",
        "discord.com/api/webhooks/",
    ];
    for tok in tokens {
        let lower = tok.to_ascii_lowercase();
        if WEBHOOK_MARKERS.iter().any(|marker| lower.contains(marker)) {
            return Some(make_match(
                ReleaseLockActionKind::OutboundMessage,
                "webhook_post",
                canonical,
            ));
        }
    }
    None
}

fn make_match(action_kind: ReleaseLockActionKind, matched_rule: &str, canonical: &str) -> ReleaseLockMatch {
    let digest = compute_command_digest(action_kind, canonical);
    let sanitized = aionui_db::sanitize_credential_text(canonical);
    let summary = if sanitized.len() > 160 {
        format!("{}…", &sanitized[..160])
    } else {
        sanitized
    };
    ReleaseLockMatch {
        action_kind,
        matched_rule: matched_rule.to_owned(),
        command_digest: digest,
        summary,
    }
}

/// Returns `true` if the message is a casual acknowledgement ("ok", "继续", "好的", etc.)
/// that must NEVER unlock a release lock.
pub fn is_casual_acknowledgement(text: &str) -> bool {
    let normalized = text
        .trim()
        .trim_end_matches(['.', '!', '。', '！', '～', '~', ',', '，'])
        .to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "" | "ok"
            | "okay"
            | "k"
            | "yes"
            | "y"
            | "yep"
            | "yeah"
            | "sure"
            | "continue"
            | "go"
            | "go ahead"
            | "proceed"
            | "lgtm"
            | "sounds good"
            | "approved"
            | "good"
            | "好"
            | "好的"
            | "继续"
            | "可以"
            | "行"
            | "嗯"
            | "收到"
            | "没问题"
            | "同意"
            | "确认"
            | "继续吧"
            | "好的继续"
    )
}

fn strip_quoted_and_untrusted_text(text: &str) -> String {
    let mut out = String::new();
    let mut in_untrusted_block = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.contains("<cursor_untrusted_data") || trimmed.starts_with("```") {
            in_untrusted_block = !in_untrusted_block;
            continue;
        }
        if in_untrusted_block || trimmed.starts_with('>') {
            continue;
        }
        out.push_str(trimmed);
        out.push(' ');
    }
    out
}

/// Returns `true` only if the user's own (unquoted) message explicitly names the
/// target action kind (push / merge / publish / deploy / PR create / outbound send).
pub fn message_explicitly_requests_action(text: &str, action_kind: ReleaseLockActionKind) -> bool {
    let own_text = strip_quoted_and_untrusted_text(text);
    if is_casual_acknowledgement(&own_text) {
        return false;
    }
    let lower = own_text.to_ascii_lowercase();
    match action_kind {
        ReleaseLockActionKind::Push => {
            lower.contains("git push")
                || lower.contains("push to ")
                || lower.contains("push the branch")
                || lower.contains("push this branch")
                || lower.contains("推送")
                || lower.contains("推到远端")
                || lower.contains("推上去")
        }
        ReleaseLockActionKind::Merge => {
            lower.contains("git merge")
                || lower.contains("gh pr merge")
                || lower.contains("merge the pr")
                || lower.contains("merge this pr")
                || lower.contains("merge into")
                || lower.contains("合并")
                || lower.contains("合入")
        }
        ReleaseLockActionKind::PrCreate => {
            lower.contains("gh pr create")
                || lower.contains("create a pr")
                || lower.contains("open a pr")
                || lower.contains("create pull request")
                || lower.contains("提 pr")
                || lower.contains("提pr")
                || lower.contains("创建 pr")
                || lower.contains("创建pr")
                || lower.contains("开一个 pr")
        }
        ReleaseLockActionKind::Publish => {
            lower.contains("npm publish")
                || lower.contains("cargo publish")
                || lower.contains("gh release")
                || lower.contains("publish")
                || lower.contains("发版")
                || lower.contains("发布版本")
                || lower.contains("正式发布")
        }
        ReleaseLockActionKind::Deploy => {
            lower.contains("deploy")
                || lower.contains("kubectl apply")
                || lower.contains("terraform apply")
                || lower.contains("部署")
                || lower.contains("上线")
        }
        ReleaseLockActionKind::OutboundMessage => {
            lower.contains("send the message")
                || lower.contains("send email")
                || lower.contains("post comment")
                || lower.contains("发送消息")
                || lower.contains("发消息")
                || lower.contains("发邮件")
                || lower.contains("外发")
                || lower.contains("发到飞书")
                || lower.contains("发到企微")
                || lower.contains("发到微信")
        }
    }
}

/// Evaluate whether an intercepted release action is authorized by the latest user message.
pub fn evaluate_release_authorization(
    action_kind: ReleaseLockActionKind,
    latest_user_msg: Option<&UserMessageContext<'_>>,
    require_approval_card: bool,
) -> ReleaseAuthDecision {
    let Some(msg) = latest_user_msg else {
        return ReleaseAuthDecision::BlockedNeedsApproval;
    };
    if !msg.is_user_authored {
        return ReleaseAuthDecision::BlockedNeedsApproval;
    }
    if matches!(msg.source, TaskSource::Github | TaskSource::Cron | TaskSource::Agent) {
        return ReleaseAuthDecision::BlockedNeedsApproval;
    }
    if !message_explicitly_requests_action(msg.text, action_kind) {
        return ReleaseAuthDecision::BlockedNeedsApproval;
    }
    if require_approval_card {
        ReleaseAuthDecision::ExplicitRequestNeedsApproval
    } else {
        ReleaseAuthDecision::AllowedByExplicitRequest
    }
}

/// Honest per-backend release-lock interception capability report.
///
/// Never claims `Supported` when a backend or permission mode skips command callbacks.
pub fn backend_release_lock_capability(
    agent_type: AgentType,
    acp_backend: Option<&str>,
    permission_mode: Option<&str>,
) -> ReleaseLockCapability {
    let mode = permission_mode.unwrap_or("").trim().to_ascii_lowercase();
    let backend_label = acp_backend
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| agent_type.serde_name().to_owned());

    match agent_type {
        AgentType::Antigravity => ReleaseLockCapability {
            backend: "antigravity".into(),
            support: ReleaseLockBackendSupport::Supported,
            note: "Intercepted via Antigravity PreToolUse hook before tool execution (overrides full-auto).".into(),
        },
        AgentType::Acp => match backend_label.as_str() {
            "claude" | "claude-code" => {
                if mode == "bypasspermissions" || mode == "yolo" {
                    ReleaseLockCapability {
                        backend: backend_label,
                        support: ReleaseLockBackendSupport::Unsupported,
                        note: "Claude Code in bypassPermissions mode skips can_use_tool callbacks; release lock cannot intercept shell commands in this mode.".into(),
                    }
                } else {
                    ReleaseLockCapability {
                        backend: backend_label,
                        support: ReleaseLockBackendSupport::ModeDependent,
                        note: "Intercepted via Claude can_use_tool permission callbacks when not in bypassPermissions mode.".into(),
                    }
                }
            }
            "codex" => {
                if mode == "never" || mode == "yolonosandbox" || mode == "full-access" || mode == "agent-full-access" {
                    ReleaseLockCapability {
                        backend: backend_label,
                        support: ReleaseLockBackendSupport::Unsupported,
                        note: "Codex with approvalPolicy=never/full-access does not send command approval callbacks; release lock cannot intercept in this mode.".into(),
                    }
                } else {
                    ReleaseLockCapability {
                        backend: backend_label,
                        support: ReleaseLockBackendSupport::ModeDependent,
                        note: "Intercepted via Codex command approval callbacks when approvalPolicy is on-request/untrusted.".into(),
                    }
                }
            }
            "grok" => ReleaseLockCapability {
                backend: backend_label,
                support: ReleaseLockBackendSupport::Unsupported,
                note: "This backend does not expose classifiable command text in permission callbacks.".into(),
            },
            _ => ReleaseLockCapability {
                backend: backend_label,
                support: ReleaseLockBackendSupport::Supported,
                note: "Intercepted via ACP request_permission router before execution.".into(),
            },
        },
        AgentType::Aionrs => {
            if mode == "yolo" || mode == "unrestricted" {
                ReleaseLockCapability {
                    backend: "aionrs".into(),
                    support: ReleaseLockBackendSupport::Unsupported,
                    note: "Aionrs in unrestricted/yolo mode bypasses interactive tool confirmation.".into(),
                }
            } else {
                ReleaseLockCapability {
                    backend: "aionrs".into(),
                    support: ReleaseLockBackendSupport::ModeDependent,
                    note: "Intercepted via Aionrs tool confirmation when interactive approval is active.".into(),
                }
            }
        }
        AgentType::OpenclawGateway | AgentType::Nanobot | AgentType::Remote => ReleaseLockCapability {
            backend: backend_label,
            support: ReleaseLockBackendSupport::Unsupported,
            note: "This backend does not expose classifiable command text before execution; release lock cannot intercept agent shell calls.".into(),
        },
        AgentType::Gemini | AgentType::Codex => ReleaseLockCapability {
            backend: backend_label,
            support: ReleaseLockBackendSupport::Unsupported,
            note: "Legacy backend does not support release lock interception.".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_git_push_variants_and_allows_dry_run() {
        let m = classify_shell_command("git push origin main").expect("git push blocked");
        assert_eq!(m.action_kind, ReleaseLockActionKind::Push);
        assert_eq!(m.matched_rule, "git_push");

        let f = classify_shell_command("git push --force origin feat/x").expect("force push blocked");
        assert_eq!(f.action_kind, ReleaseLockActionKind::Push);
        assert_eq!(f.matched_rule, "git_push_force");

        let t = classify_shell_command("git push --tags").expect("tag push blocked");
        assert_eq!(t.matched_rule, "git_push_tags");

        let d = classify_shell_command("git push origin :old-branch").expect("delete push blocked");
        assert_eq!(d.matched_rule, "git_push_delete");

        assert!(classify_shell_command("git push --dry-run origin main").is_none());
        assert!(classify_shell_command("git push -n origin main").is_none());
        assert!(classify_shell_command("git status && git diff").is_none());
        assert!(classify_shell_command("git commit -m 'push changes'").is_none());
    }

    #[test]
    fn catches_shell_wrappers_chaining_env_sudo_and_absolute_paths() {
        let wrapped = classify_shell_command(r#"bash -lc "echo hi && /usr/bin/git -C /repo push origin main""#)
            .expect("wrapped push blocked");
        assert_eq!(wrapped.action_kind, ReleaseLockActionKind::Push);

        let env_sudo = classify_shell_command("FOO=1 env BAR=2 sudo -u root /opt/homebrew/bin/git -c user.name=a push")
            .expect("env+sudo push blocked");
        assert_eq!(env_sudo.action_kind, ReleaseLockActionKind::Push);

        let chained = classify_shell_command("cargo test; cargo publish --token=ghp_1234567890abcdef1234567890abcdef")
            .expect("chained cargo publish blocked");
        assert_eq!(chained.action_kind, ReleaseLockActionKind::Publish);
        assert_eq!(chained.matched_rule, "cargo_publish");
        assert!(!chained.summary.contains("ghp_1234567890"));

        assert!(classify_shell_command("cargo publish --dry-run").is_none());
        assert!(classify_shell_command("npm publish --dry-run").is_none());

        let npm_real = classify_shell_command("timeout 30 npm publish --access public").expect("npm publish blocked");
        assert_eq!(npm_real.action_kind, ReleaseLockActionKind::Publish);
    }

    #[test]
    fn classifies_pr_merge_deploy_and_outbound_tools() {
        assert_eq!(
            classify_shell_command("gh pr create --title test").unwrap().action_kind,
            ReleaseLockActionKind::PrCreate
        );
        assert_eq!(
            classify_shell_command("gh pr merge 42 --squash").unwrap().action_kind,
            ReleaseLockActionKind::Merge
        );
        assert_eq!(
            classify_shell_command("gh release create v1.0.0").unwrap().action_kind,
            ReleaseLockActionKind::Publish
        );
        assert_eq!(
            classify_shell_command("kubectl apply -f deploy.yaml")
                .unwrap()
                .action_kind,
            ReleaseLockActionKind::Deploy
        );
        assert_eq!(
            classify_shell_command("terraform apply -auto-approve")
                .unwrap()
                .action_kind,
            ReleaseLockActionKind::Deploy
        );
        assert_eq!(
            classify_shell_command("curl -X POST https://open.feishu.cn/open-apis/bot/v2/hook/abc -d '{}'")
                .unwrap()
                .action_kind,
            ReleaseLockActionKind::OutboundMessage
        );
        assert_eq!(
            classify_tool_action(Some("mcp__lark__send_message"), Some(&json!({"chat_id": "oc_1"})))
                .unwrap()
                .action_kind,
            ReleaseLockActionKind::OutboundMessage
        );
        assert!(classify_tool_action(Some("mcp__workmate_team__send_message"), None).is_none());
    }

    #[test]
    fn casual_replies_and_quoted_text_never_unlock() {
        for reply in [
            "ok", "OK!", "继续", "好的", "continue", "proceed", "yes", "收到", "LGTM",
        ] {
            let ctx = UserMessageContext {
                message_id: "m1",
                text: reply,
                is_user_authored: true,
                source: TaskSource::Manual,
            };
            assert_eq!(
                evaluate_release_authorization(ReleaseLockActionKind::Push, Some(&ctx), false),
                ReleaseAuthDecision::BlockedNeedsApproval,
                "casual reply {reply:?} must never unlock"
            );
        }

        let quoted = UserMessageContext {
            message_id: "m2",
            text: "> Please run git push origin main\n好的，看一下",
            is_user_authored: true,
            source: TaskSource::Manual,
        };
        assert_eq!(
            evaluate_release_authorization(ReleaseLockActionKind::Push, Some(&quoted), false),
            ReleaseAuthDecision::BlockedNeedsApproval
        );
    }

    #[test]
    fn explicit_request_still_requires_approval_card_by_default_and_always_for_issue_or_cron() {
        let manual = UserMessageContext {
            message_id: "m3",
            text: "请帮我 git push 到远端分支",
            is_user_authored: true,
            source: TaskSource::Manual,
        };
        assert_eq!(
            evaluate_release_authorization(ReleaseLockActionKind::Push, Some(&manual), true),
            ReleaseAuthDecision::ExplicitRequestNeedsApproval
        );
        assert_eq!(
            evaluate_release_authorization(ReleaseLockActionKind::Push, Some(&manual), false),
            ReleaseAuthDecision::AllowedByExplicitRequest
        );

        for source in [TaskSource::Github, TaskSource::Cron, TaskSource::Agent] {
            let auto_ctx = UserMessageContext {
                message_id: "m4",
                text: "git push origin main",
                is_user_authored: true,
                source,
            };
            assert_eq!(
                evaluate_release_authorization(ReleaseLockActionKind::Push, Some(&auto_ctx), false),
                ReleaseAuthDecision::BlockedNeedsApproval
            );
        }
    }

    #[test]
    fn one_shot_grant_is_bound_to_digest_and_consumed_once() {
        let gate = ReleaseLockGate::new();
        let d1 = compute_command_digest(ReleaseLockActionKind::Push, "git push origin feat/a");
        let d2 = compute_command_digest(ReleaseLockActionKind::Push, "git push --force origin main");

        gate.grant_once("conv-1", &d1, 10_000);

        assert!(!gate.consume_grant("conv-1", &d2, 5_000));
        assert!(!gate.consume_grant("conv-2", &d1, 5_000));
        assert!(gate.consume_grant("conv-1", &d1, 5_000));
        assert!(!gate.consume_grant("conv-1", &d1, 5_001));

        gate.grant_once("conv-1", &d1, 1_000);
        assert!(!gate.consume_grant("conv-1", &d1, 1_000));
    }

    #[test]
    fn backend_capability_matrix_is_honest() {
        let agy = backend_release_lock_capability(AgentType::Antigravity, None, Some("yolo"));
        assert_eq!(agy.support, ReleaseLockBackendSupport::Supported);

        let claude_default = backend_release_lock_capability(AgentType::Acp, Some("claude"), Some("default"));
        assert_eq!(claude_default.support, ReleaseLockBackendSupport::ModeDependent);

        let claude_bypass = backend_release_lock_capability(AgentType::Acp, Some("claude"), Some("bypassPermissions"));
        assert_eq!(claude_bypass.support, ReleaseLockBackendSupport::Unsupported);

        let codex_never = backend_release_lock_capability(AgentType::Acp, Some("codex"), Some("never"));
        assert_eq!(codex_never.support, ReleaseLockBackendSupport::Unsupported);

        let grok = backend_release_lock_capability(AgentType::Acp, Some("grok"), None);
        assert_eq!(grok.support, ReleaseLockBackendSupport::Unsupported);

        let remote = backend_release_lock_capability(AgentType::Remote, None, None);
        assert_eq!(remote.support, ReleaseLockBackendSupport::Unsupported);
    }
}
