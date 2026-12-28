//! Model router: maps the AI MODEL dropdown to a provider and falls back to
//! the Simulated provider when the chosen one has no key.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;

use super::providers::*;

#[derive(Debug, Clone, Serialize)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    pub provider: String,
    pub model: String,
    pub available: bool,
}

fn env_or(var: &str, default: &str) -> String {
    std::env::var(var).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| default.to_string())
}

pub struct Router {
    providers: BTreeMap<String, (String, Arc<dyn LlmProvider>)>,
    order: Vec<String>,
    selected: String,
    fallback: Arc<dyn LlmProvider>,
}

impl Router {
    /// Default set. Model names can be overridden per provider with
    /// `SKILLBRIDGE_ANTHROPIC_MODEL`, `SKILLBRIDGE_GEMINI_MODEL`,
    /// `SKILLBRIDGE_OPENAI_MODEL`, `SKILLBRIDGE_OLLAMA_MODEL`.
    pub fn with_defaults() -> Self {
        let mut r = Self::empty();
        r.register(
            "claude",
            "Claude 3.5 Sonnet",
            Arc::new(Anthropic { model: env_or("SKILLBRIDGE_ANTHROPIC_MODEL", "claude-sonnet-4-5") }),
        );
        r.register(
            "gemini",
            "Gemini 2.5 Flash",
            Arc::new(Gemini { model: env_or("SKILLBRIDGE_GEMINI_MODEL", "gemini-2.5-flash") }),
        );
        r.register("gpt", "GPT-4.1", Arc::new(OpenAi { model: env_or("SKILLBRIDGE_OPENAI_MODEL", "gpt-4.1") }));
        r.register("ollama", "Local Ollama", Arc::new(Ollama::from_env(&env_or("SKILLBRIDGE_OLLAMA_MODEL", "llama3.2"))));
        r.register("simulated", "Simulated (offline)", Arc::new(Simulated));
        r.selected = "claude".into();
        r
    }

    pub fn empty() -> Self {
        Self { providers: BTreeMap::new(), order: vec![], selected: String::new(), fallback: Arc::new(Simulated) }
    }

    pub fn register(&mut self, id: &str, label: &str, p: Arc<dyn LlmProvider>) {
        if !self.providers.contains_key(id) {
            self.order.push(id.to_string());
        }
        self.providers.insert(id.to_string(), (label.to_string(), p));
        if self.selected.is_empty() {
            self.selected = id.to_string();
        }
    }

    pub fn select(&mut self, id: &str) -> bool {
        if self.providers.contains_key(id) {
            self.selected = id.to_string();
            true
        } else {
            false
        }
    }

    pub fn selected(&self) -> &str {
        &self.selected
    }

    pub fn options(&self) -> Vec<ModelOption> {
        self.order
            .iter()
            .map(|id| {
                let (label, p) = &self.providers[id];
                ModelOption {
                    id: id.clone(),
                    label: label.clone(),
                    provider: p.id().to_string(),
                    model: p.model().to_string(),
                    available: p.available(),
                }
            })
            .collect()
    }

    /// A registered provider by id, only when it can be called right now
    /// (Miner v2 picks a model per task: Gemini for the cheap tier).
    pub fn provider(&self, id: &str) -> Option<Arc<dyn LlmProvider>> {
        self.providers.get(id).filter(|(_, p)| p.available()).map(|(_, p)| p.clone())
    }

    /// The provider to call, and whether we fell back to Simulated.
    pub fn route(&self) -> (Arc<dyn LlmProvider>, bool) {
        match self.providers.get(&self.selected) {
            Some((_, p)) if p.available() => (p.clone(), false),
            _ => (self.fallback.clone(), true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falls_back_to_simulated_without_keys() {
        // Make sure no real key leaks into the test.
        std::env::remove_var("ANTHROPIC_API_KEY");
        let mut r = Router::with_defaults();
        assert!(r.select("claude"));
        let (p, fell_back) = r.route();
        if crate::secrets::api_key("anthropic").is_none() {
            assert!(fell_back);
            assert_eq!(p.id(), "simulated");
        }
        assert!(!r.select("nope"));
        assert!(r.select("simulated"));
        let (p, fell_back) = r.route();
        assert_eq!(p.id(), "simulated");
        assert!(!fell_back);
        assert_eq!(r.options().len(), 5);
    }
}
