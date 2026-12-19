//! The opt-in report attributes events only after native pricing and deduplication.
use std::{collections::BTreeMap, fs, io::ErrorKind};

use ccusage_core::{cli::environment::Environment, fast::FxHashMap};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Route {
    Api,
    Subscription,
    Unknown,
}

#[derive(Deserialize)]
struct Observation {
    session: String,
    at_ms: i64,
    route: Route,
}

#[derive(Default)]
pub(super) struct History {
    sessions: FxHashMap<String, BTreeMap<i64, Route>>,
    unavailable: bool,
}

impl History {
    pub(super) fn load() -> Option<Self> {
        if !ccusage_adapter_common::billing::split_providers() {
            return None;
        }
        let path = Environment::current().var_os("CCUSAGE_CLAUDE_ROUTES")?;
        let result = match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == ErrorKind::NotFound => Some(Self::default()),
            Err(_) => None,
        };
        Some(result.unwrap_or_else(|| Self {
            unavailable: true,
            ..Self::default()
        }))
    }

    fn parse(text: &str) -> Option<Self> {
        let mut history = Self::default();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let row: Observation = serde_json::from_str(line).ok()?;
            if row.session.is_empty() || row.at_ms <= 0 {
                return None;
            }
            history
                .sessions
                .entry(row.session)
                .or_default()
                .entry(row.at_ms)
                .and_modify(|prev| {
                    if *prev != row.route {
                        *prev = Route::Unknown
                    }
                })
                .or_insert(row.route);
        }
        Some(history)
    }

    fn provider(&self, session: &str, at: i64, model: &str) -> &'static str {
        if self.unavailable {
            return "claude-unavailable";
        }
        let last = self
            .sessions
            .get(session)
            .and_then(|rows| rows.range(..=at).next_back());
        match last {
            // HP's historical convention. Never project today's login backwards.
            None if model.starts_with("claude-") => "claude-assumed",
            None => "claude-unknown",
            Some((&start, _)) if at - start > 12 * 60 * 60 * 1000 => "claude-unknown",
            Some((_, Route::Api)) => "claude-api",
            Some((_, Route::Subscription)) => "claude-plan",
            Some((_, Route::Unknown)) => "claude-unknown",
        }
    }

    pub(super) fn key(&self, entry: &super::ClaudeEntry, model: &str) -> String {
        let provider = self.provider(
            &entry.key.session_id,
            entry.key.timestamp.as_millis(),
            model,
        );
        let basis = if entry.missing_pricing {
            "unpriced"
        } else if entry.estimated_pricing {
            "estimate"
        } else if entry.cost == 0.0 {
            "stored_zero"
        } else {
            "stored"
        };
        // Strings always serialize. An untagged name fails closed in the consumer.
        serde_json::to_string(&(provider, model, basis)).unwrap_or_else(|_| model.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::History;
    #[test]
    fn routes_are_time_scoped_and_never_inferred_from_an_error() -> Result<(), &'static str> {
        let h = History::parse(
            r#"{"session":"a","at_ms":30,"route":"api"}
{"session":"a","at_ms":10,"route":"subscription"}
{"session":"a","at_ms":40,"route":"unknown"}
{"session":"b","at_ms":10,"route":"api"}
{"session":"b","at_ms":10,"route":"subscription"}"#,
        )
        .ok_or("ledger")?;
        let model = "claude-sonnet";
        assert_eq!(h.provider("a", 9, model), "claude-assumed");
        assert_eq!(h.provider("a", 10, model), "claude-plan");
        assert_eq!(h.provider("a", 29, model), "claude-plan");
        assert_eq!(h.provider("a", 30, model), "claude-api");
        assert_eq!(h.provider("a", 40, model), "claude-unknown");
        assert_eq!(h.provider("b", 12, model), "claude-unknown");
        assert_eq!(h.provider("c", 12, "deepseek"), "claude-unknown");
        let expired =
            History::parse(r#"{"session":"a","at_ms":1,"route":"api"}"#).ok_or("ledger")?;
        assert_eq!(expired.provider("a", 50_000_000, model), "claude-unknown");
        assert!(History::parse("incomplete").is_none());
        Ok(())
    }
}
