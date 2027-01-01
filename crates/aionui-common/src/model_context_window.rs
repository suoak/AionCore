//! Built-in catalog of model context windows.
//!
//! Used ONLY as a fallback when a backend did not report a positive context
//! window and the conversation has an identifiable model id. A backend-reported
//! positive window always wins (see [`resolve_context_window`]).
//!
//! Honesty rule: a model id that does not match a known family returns `None`.
//! The catalog never invents a window for unknown custom or local models, and
//! never falls back to a global default.

/// Codex `tokenUsage.modelContextWindow` value observed (codex-cli 0.145.0,
/// custom `model_provider`) for every probed model: `gpt-5.6-sol`, `gpt-5.5`
/// and `gpt-5.6-luna` all reported it, and an explicit `model_context_window`
/// override was ignored. A figure that does not vary by model is treated as
/// "no window reported" rather than as a real denominator.
pub const CODEX_STANDIN_CONTEXT_WINDOW: u64 = 258_400;

/// Resolve the context window to use.
///
/// A backend-reported positive `reported` window always wins. Otherwise the
/// catalog is consulted for `model_id`; unknown models yield `None`.
pub fn resolve_context_window(reported: Option<u64>, model_id: Option<&str>) -> Option<u64> {
    if let Some(size) = reported.filter(|size| *size > 0) {
        return Some(size);
    }
    model_id.and_then(catalog_context_window)
}

/// Resolve the window for a Codex `thread/tokenUsage/updated` report.
///
/// Codex's window field is forwarded when it is positive and is not the known
/// stand-in [`CODEX_STANDIN_CONTEXT_WINDOW`]. When it is absent, null, or the
/// stand-in, the catalog for the session's current model is used; an unknown
/// model yields `None`.
pub fn resolve_codex_context_window(reported: Option<u64>, model_id: Option<&str>) -> Option<u64> {
    let reported = reported.filter(|size| *size > 0 && *size != CODEX_STANDIN_CONTEXT_WINDOW);
    resolve_context_window(reported, model_id)
}

/// Normalize a model id for catalog lookup: lowercase, drop provider prefixes
/// (`openai/`, `anthropic/`, `google/`, `openrouter/anthropic/`, Bedrock
/// `us.anthropic.` / `anthropic.`), and drop `@` version tags.
pub fn normalize_model_id(model_id: &str) -> String {
    let mut id = model_id.trim().to_ascii_lowercase();
    while let Some((prefix, rest)) = id.split_once('/') {
        if prefix.is_empty() || rest.is_empty() {
            break;
        }
        id = rest.to_owned();
    }
    for region in ["us.", "eu.", "apac.", "global.", "us-gov."] {
        if let Some(rest) = id.strip_prefix(region) {
            id = rest.to_owned();
            break;
        }
    }
    for vendor in [
        "anthropic.",
        "openai.",
        "google.",
        "meta.",
        "deepseek.",
        "qwen.",
        "xai.",
        "mistral.",
    ] {
        if let Some(rest) = id.strip_prefix(vendor) {
            id = rest.to_owned();
            break;
        }
    }
    if let Some((head, _)) = id.split_once('@') {
        id = head.to_owned();
    }
    id
}

/// Strip a trailing release-date tag (`-20250514`, `-2024-08-06`) or `-latest`.
fn strip_release_tag(id: &str) -> &str {
    let id = id.strip_suffix("-latest").unwrap_or(id);
    if let Some((head, tail)) = id.rsplit_once('-')
        && tail.len() == 8
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        return head;
    }
    let parts: Vec<&str> = id.rsplitn(4, '-').collect();
    if parts.len() == 4
        && parts[0].len() == 2
        && parts[1].len() == 2
        && parts[2].len() == 4
        && parts[..3].iter().all(|p| p.bytes().all(|b| b.is_ascii_digit()))
    {
        return parts[3];
    }
    id
}

fn has_1m_marker(id: &str) -> bool {
    id.contains("[1m]") || id.ends_with("-1m") || id.contains("-1m-")
}

fn matches_family(id: &str, family: &str) -> bool {
    id == family
        || id.starts_with(&format!("{family}-"))
        || id.starts_with(&format!("{family}."))
        || id.starts_with(&format!("{family}:"))
}

/// Look up the documented context window for a known model id. `None` for
/// unknown, custom or local model names.
pub fn catalog_context_window(model_id: &str) -> Option<u64> {
    let normalized = normalize_model_id(model_id);
    if normalized.is_empty() {
        return None;
    }
    let one_m = has_1m_marker(&normalized);
    let cleaned = normalized.replace("[1m]", "");
    let trimmed = cleaned.trim_end_matches('-');
    let id = strip_release_tag(trimmed);
    let id = id.strip_suffix("-1m").unwrap_or(id);

    if id.contains("claude") {
        return claude_window(id, one_m);
    }
    if one_m {
        // A `1m` marker on a non-Claude model is not something we interpret.
        return None;
    }
    openai_window(id)
        .or_else(|| gemini_window(id))
        .or_else(|| grok_window(id))
        .or_else(|| deepseek_window(id))
        .or_else(|| qwen_window(id))
}

/// Claude 3.x/4.x families are 200K unless the id carries an explicit `1m`
/// marker (e.g. `claude-sonnet-4-5[1m]`), which selects the 1M beta window.
fn claude_window(id: &str, one_m: bool) -> Option<u64> {
    const FAMILIES: &[&str] = &[
        "claude-3-opus",
        "claude-3-sonnet",
        "claude-3-haiku",
        "claude-3-5-sonnet",
        "claude-3-5-haiku",
        "claude-3-7-sonnet",
        "claude-opus-4",
        "claude-sonnet-4",
        "claude-haiku-4",
    ];
    // Bedrock ids sometimes spell the family `claude-3.5-sonnet`.
    let dotted = id
        .replace("claude-3.5", "claude-3-5")
        .replace("claude-3.7", "claude-3-7");
    let known = FAMILIES.iter().any(|family| matches_family(&dotted, family));
    if !known {
        return None;
    }
    Some(if one_m { 1_000_000 } else { 200_000 })
}

fn openai_window(id: &str) -> Option<u64> {
    // Most specific names first.
    const TABLE: &[(&str, u64)] = &[
        ("gpt-5.6", 1_050_000),
        ("gpt-5.5", 1_050_000),
        ("gpt-5.4-mini", 400_000),
        ("gpt-5.4-nano", 400_000),
        ("gpt-5.4", 1_050_000),
        ("gpt-5.3-codex", 400_000),
        ("gpt-5.2-codex", 400_000),
        ("gpt-5.2", 400_000),
        ("gpt-5.1-codex", 400_000),
        ("gpt-5.1", 400_000),
        ("gpt-5-codex", 400_000),
        ("gpt-5", 400_000),
        ("gpt-4.1", 1_047_576),
        ("gpt-4o", 128_000),
        ("gpt-4-turbo", 128_000),
        ("codex-mini", 200_000),
        ("o4-mini", 200_000),
        ("o3-mini", 200_000),
        ("o3", 200_000),
        ("o1-mini", 128_000),
        ("o1", 200_000),
    ];
    // Some gateways spell dotted versions with dashes (`gpt-5-5`, `gpt-4-1`).
    let dashed = id.replace('.', "-");
    TABLE.iter().find_map(|(name, window)| {
        let dash_name = name.replace('.', "-");
        (matches_family(id, name) || matches_family(&dashed, &dash_name)).then_some(*window)
    })
}

fn gemini_window(id: &str) -> Option<u64> {
    const FAMILIES: &[&str] = &[
        "gemini-3",
        "gemini-2.5-pro",
        "gemini-2.5-flash",
        "gemini-2.0-flash",
        "gemini-2.0-pro",
        "gemini-1.5-pro",
        "gemini-1.5-flash",
    ];
    let dashed = id.replace('.', "-");
    FAMILIES
        .iter()
        .any(|family| matches_family(id, family) || matches_family(&dashed, &family.replace('.', "-")))
        .then_some(1_048_576)
}

fn grok_window(id: &str) -> Option<u64> {
    if id.starts_with("grok-code") {
        return Some(256_000);
    }
    if matches_family(id, "grok-4") {
        return Some(256_000);
    }
    if matches_family(id, "grok-3") {
        return Some(131_072);
    }
    None
}

fn deepseek_window(id: &str) -> Option<u64> {
    if id.starts_with("deepseek-v4") {
        return Some(1_000_000);
    }
    const NAMES: &[&str] = &[
        "deepseek-chat",
        "deepseek-reasoner",
        "deepseek-coder",
        "deepseek-r1",
        "deepseek-v3",
    ];
    NAMES.iter().any(|name| matches_family(id, name)).then_some(128_000)
}

fn qwen_window(id: &str) -> Option<u64> {
    if matches_family(id, "qwen-max") || id.starts_with("qwen3-max") {
        return Some(262_144);
    }
    if id.starts_with("qwen3-coder") || id.starts_with("qwen2.5-coder") || id.starts_with("qwen2-5-coder") {
        return Some(131_072);
    }
    if id.starts_with("qwen3") {
        return Some(131_072);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_provider_prefixes_and_tags() {
        assert_eq!(normalize_model_id("openai/gpt-5.5"), "gpt-5.5");
        assert_eq!(
            normalize_model_id("openrouter/anthropic/claude-sonnet-4.5"),
            "claude-sonnet-4.5"
        );
        assert_eq!(
            normalize_model_id("us.anthropic.claude-sonnet-4-5-20250929-v1:0"),
            "claude-sonnet-4-5-20250929-v1:0"
        );
        assert_eq!(normalize_model_id("  Google/Gemini-2.5-Pro "), "gemini-2.5-pro");
        assert_eq!(normalize_model_id("gpt-5@2025-08-07"), "gpt-5");
    }

    #[test]
    fn claude_families_and_1m_variants() {
        for id in [
            "claude-3-5-sonnet-20241022",
            "claude-3-7-sonnet-latest",
            "claude-sonnet-4-20250514",
            "claude-opus-4-1-20250805",
            "claude-sonnet-4-5",
            "claude-haiku-4-5",
            "anthropic/claude-opus-4-6",
            "claude-sonnet-4-6",
            "us.anthropic.claude-3-5-sonnet-20241022-v2:0",
        ] {
            assert_eq!(catalog_context_window(id), Some(200_000), "{id}");
        }
        assert_eq!(catalog_context_window("claude-sonnet-4-5[1m]"), Some(1_000_000));
        assert_eq!(catalog_context_window("claude-sonnet-4-20250514-1m"), Some(1_000_000));
        // A backend label is not a model id.
        assert_eq!(catalog_context_window("claude"), None);
    }

    #[test]
    fn openai_codex_families() {
        assert_eq!(catalog_context_window("gpt-5"), Some(400_000));
        assert_eq!(catalog_context_window("gpt-5-codex"), Some(400_000));
        assert_eq!(catalog_context_window("gpt-5-mini"), Some(400_000));
        assert_eq!(catalog_context_window("openai/gpt-5.5"), Some(1_050_000));
        assert_eq!(catalog_context_window("gpt-5-5"), Some(1_050_000));
        assert_eq!(catalog_context_window("openai.gpt-5.4"), Some(1_050_000));
        assert_eq!(catalog_context_window("gpt-5.4-mini"), Some(400_000));
        assert_eq!(catalog_context_window("gpt-4.1-mini"), Some(1_047_576));
        assert_eq!(catalog_context_window("gpt-4o-2024-08-06"), Some(128_000));
        assert_eq!(catalog_context_window("gpt-4o-mini"), Some(128_000));
        assert_eq!(catalog_context_window("o3"), Some(200_000));
        assert_eq!(catalog_context_window("o4-mini"), Some(200_000));
        assert_eq!(catalog_context_window("codex-mini-latest"), Some(200_000));
    }

    #[test]
    fn gemini_grok_deepseek_qwen_families() {
        assert_eq!(catalog_context_window("google/gemini-2.5-pro"), Some(1_048_576));
        assert_eq!(catalog_context_window("gemini-2.0-flash"), Some(1_048_576));
        assert_eq!(catalog_context_window("gemini-3-pro-preview"), Some(1_048_576));
        assert_eq!(catalog_context_window("grok-3-mini"), Some(131_072));
        assert_eq!(catalog_context_window("grok-4-fast"), Some(256_000));
        assert_eq!(catalog_context_window("grok-code-fast-1"), Some(256_000));
        assert_eq!(catalog_context_window("deepseek-chat"), Some(128_000));
        assert_eq!(catalog_context_window("deepseek-reasoner"), Some(128_000));
        assert_eq!(catalog_context_window("deepseek-r1"), Some(128_000));
        assert_eq!(catalog_context_window("deepseek-v3.1"), Some(128_000));
        assert_eq!(catalog_context_window("qwen3-coder-plus"), Some(131_072));
        assert_eq!(catalog_context_window("qwen2.5-coder-32b-instruct"), Some(131_072));
        assert_eq!(catalog_context_window("qwen-max"), Some(262_144));
    }

    #[test]
    fn unknown_models_return_none() {
        for id in [
            "",
            "my-local-llama",
            "llama3.1:8b",
            "custom-model",
            "gpt",
            "qwen",
            "deepseek",
        ] {
            assert_eq!(catalog_context_window(id), None, "{id}");
        }
    }

    #[test]
    fn backend_reported_window_wins_over_catalog() {
        assert_eq!(resolve_context_window(Some(150_000), Some("gpt-5.5")), Some(150_000));
        assert_eq!(resolve_context_window(Some(0), Some("gpt-5.5")), Some(1_050_000));
        assert_eq!(resolve_context_window(None, Some("gpt-5.5")), Some(1_050_000));
        assert_eq!(resolve_context_window(None, Some("local-unknown")), None);
        assert_eq!(resolve_context_window(Some(0), None), None);
    }

    #[test]
    fn codex_standin_falls_back_to_catalog_but_other_reports_win() {
        assert_eq!(
            resolve_codex_context_window(Some(258_400), Some("gpt-5.5")),
            Some(1_050_000)
        );
        assert_eq!(
            resolve_codex_context_window(Some(258_400), Some("my-proxy-model")),
            None
        );
        assert_eq!(resolve_codex_context_window(Some(258_400), None), None);
        assert_eq!(resolve_codex_context_window(None, Some("gpt-5-codex")), Some(400_000));
        assert_eq!(
            resolve_codex_context_window(Some(272_000), Some("gpt-5-codex")),
            Some(272_000)
        );
        assert_eq!(resolve_codex_context_window(Some(272_000), None), Some(272_000));
    }
}
