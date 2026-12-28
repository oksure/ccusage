//! The opt-in report attributes events only after native pricing and deduplication.
use std::{collections::BTreeMap, fs, io::ErrorKind, sync::Arc};

use ccusage_core::{
    cli::{CostMode, environment::Environment},
    fast::FxHashMap,
};
use serde::Deserialize;

use super::RecordedCost;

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
    /// Sessions of the copies that deduplication dropped, by the position of the entry that stayed.
    copies: FxHashMap<usize, Vec<Arc<str>>>,
    displays: bool,
    unavailable: bool,
}

impl History {
    pub(super) fn load(copies: &[(usize, Arc<str>)], mode: CostMode) -> Option<Self> {
        if !ccusage_adapter_common::billing::split_providers() {
            return None;
        }
        let path = Environment::current().var_os("CCUSAGE_CLAUDE_ROUTES")?;
        let result = match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == ErrorKind::NotFound => Some(Self::default()),
            Err(_) => None,
        };
        let mut history = result.unwrap_or_else(|| Self {
            unavailable: true,
            ..Self::default()
        });
        history.displays = matches!(mode, CostMode::Display);
        for (position, session) in copies {
            history
                .copies
                .entry(*position)
                .or_default()
                .push(Arc::clone(session));
        }
        Some(history)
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

    /// The latest observation of a session at or before this time, `None` without one.
    fn observed(&self, session: &str, at: i64) -> Option<&'static str> {
        let (&start, route) = self.sessions.get(session)?.range(..=at).next_back()?;
        Some(match route {
            _ if at - start > 12 * 60 * 60 * 1000 => "claude-unknown",
            Route::Api => "claude-api",
            Route::Subscription => "claude-plan",
            Route::Unknown => "claude-unknown",
        })
    }

    fn provider(&self, position: usize, session: &str, at: i64, model: &str) -> &'static str {
        if self.unavailable {
            return "claude-unavailable";
        }
        if let Some(provider) = self.observed(session, at) {
            return provider;
        }
        // A resumed or forked session repeats messages that another session paid for.
        let mut others = self
            .copies
            .get(&position)
            .into_iter()
            .flatten()
            .filter_map(|session| self.observed(session, at));
        match others.next() {
            Some(first) if others.all(|other| other == first) => first,
            Some(_) => "claude-unknown",
            // HP's historical convention. Never project today's login backwards.
            None if model.starts_with("claude-") => "claude-assumed",
            None => "claude-unknown",
        }
    }

    /// Whether the cost was read from the transcript or worked out from a price list.
    fn basis<P>(&self, entry: &super::ClaudeEntry<P>) -> &'static str {
        let recorded = match entry.recorded_cost {
            RecordedCost::Billed(_) => true,
            RecordedCost::Unbilled => self.displays,
            RecordedCost::Absent => false,
        };
        match (entry.missing_pricing, recorded) {
            (true, _) => "unpriced",
            (_, false) => "estimate",
            _ if entry.cost == 0.0 => "stored_zero",
            _ => "stored",
        }
    }

    pub(super) fn key<P>(
        &self,
        position: usize,
        entry: &super::ClaudeEntry<P>,
        model: &str,
    ) -> String {
        let provider = self.provider(
            position,
            &entry.key.session_id,
            entry.key.timestamp.as_millis(),
            model,
        );
        let basis = self.basis(entry);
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
        assert_eq!(h.provider(0, "a", 9, model), "claude-assumed");
        assert_eq!(h.provider(0, "a", 10, model), "claude-plan");
        assert_eq!(h.provider(0, "a", 29, model), "claude-plan");
        assert_eq!(h.provider(0, "a", 30, model), "claude-api");
        assert_eq!(h.provider(0, "a", 40, model), "claude-unknown");
        assert_eq!(h.provider(0, "b", 12, model), "claude-unknown");
        assert_eq!(h.provider(0, "c", 12, "deepseek"), "claude-unknown");
        let expired =
            History::parse(r#"{"session":"a","at_ms":1,"route":"api"}"#).ok_or("ledger")?;
        assert_eq!(
            expired.provider(0, "a", 50_000_000, model),
            "claude-unknown"
        );
        assert!(History::parse("incomplete").is_none());
        Ok(())
    }

    #[test]
    fn a_copied_message_keeps_the_route_of_the_session_that_paid() -> Result<(), &'static str> {
        let mut h = History::parse(
            r#"{"session":"first","at_ms":10,"route":"api"}
{"session":"resumed","at_ms":50,"route":"subscription"}
{"session":"other","at_ms":10,"route":"subscription"}"#,
        )
        .ok_or("ledger")?;
        h.copies.insert(1, vec!["first".into()]);
        h.copies.insert(2, vec!["first".into(), "other".into()]);
        h.copies.insert(3, vec!["nobody".into()]);
        let model = "claude-sonnet";
        assert_eq!(h.provider(1, "resumed", 20, model), "claude-api");
        assert_eq!(h.provider(1, "resumed", 60, model), "claude-plan");
        assert_eq!(h.provider(2, "resumed", 20, model), "claude-unknown");
        assert_eq!(h.provider(3, "resumed", 20, model), "claude-assumed");
        Ok(())
    }
}
