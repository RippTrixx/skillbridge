//! Runtime key lookup. SkillBridge stores no keys: every optional
//! bring-your-own key is read from the environment of the process that runs
//! `skillbridge`, on every call, and never written anywhere.
//!
//! * Provider keys a box recipe may ask for in `[sandbox].keys`:
//!   `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`.
//! * Host-only keys (`HOST_KEYS`): `OPENROUTER_API_KEY` (optional OpenRouter
//!   backend), `RUNPOD_API_KEY` (optional GPU lane), `HF_TOKEN` (a hub token a
//!   recipe may hand to a box, see `BOX_SECRETS`).

/// Environment variable each provider reads.
pub fn env_var_for(provider: &str) -> Option<&'static str> {
    match provider {
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "openai" => Some("OPENAI_API_KEY"),
        "gemini" => Some("GEMINI_API_KEY"),
        _ => None,
    }
}

fn env_nonempty(var: &str) -> Option<String> {
    std::env::var(var).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// A provider key (`anthropic`, `openai`, `gemini`) from the environment.
pub fn api_key(provider: &str) -> Option<String> {
    env_var_for(provider).and_then(env_nonempty)
}

/// A host-only key by its env var name (`OPENROUTER_API_KEY`,
/// `RUNPOD_API_KEY`, `HF_TOKEN`), from the environment. Never a provider a
/// box can ask for in `[sandbox].keys`.
pub fn host_key(var: &str) -> Option<String> {
    env_nonempty(var)
}

/// Optional host-only keys, all read from the environment.
pub const HOST_KEYS: &[&str] = &["OPENROUTER_API_KEY", "RUNPOD_API_KEY", "HF_TOKEN"];

/// Host keys a box may ever receive (only when its recipe and run config
/// declare them: `[sandbox] secrets` and `mine_secrets`). The engine's own
/// credentials (OpenRouter, RunPod) never go into a box.
pub const BOX_SECRETS: &[&str] = &["HF_TOKEN"];

/// Whether a host-only key is set and its last 4 characters. Never the value.
pub fn host_key_status(var: &str) -> serde_json::Value {
    let v = host_key(var);
    serde_json::json!({ "var": var, "saved": v.is_some(), "source": if v.is_some() { "env" } else { "none" }, "ends": v.map(|v| last4(&v)) })
}

/// The last 4 characters of a key (the rest is never shown).
pub fn last4(v: &str) -> String {
    let c: Vec<char> = v.chars().collect();
    if c.len() < 12 {
        return String::new();
    }
    c[c.len() - 4..].iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_shows_only_the_last_four() {
        assert_eq!(last4("short"), "");
        assert_eq!(last4("abcdefghijkl1234"), "1234");
        let s = host_key_status("NOPE_NOT_A_KEY_VAR");
        assert_eq!((s["saved"].as_bool(), s["source"].as_str()), (Some(false), Some("none")));
        assert!(s.get("value").is_none());
    }

    #[test]
    fn box_secrets_are_host_keys_but_never_the_engines_own() {
        for s in BOX_SECRETS {
            assert!(HOST_KEYS.contains(s), "{s} must be a host key");
            assert!(env_var_for(s).is_none());
        }
        for own in ["OPENROUTER_API_KEY", "RUNPOD_API_KEY"] {
            assert!(!BOX_SECRETS.contains(&own), "{own} must never reach a box");
        }
    }

    #[test]
    fn host_keys_are_never_box_providers() {
        for var in ["OPENROUTER_API_KEY", "RUNPOD_API_KEY"] {
            for p in ["openrouter", "runpod", var] {
                assert!(env_var_for(p).is_none(), "{p} must not be a [sandbox].keys provider");
            }
        }
    }
}
