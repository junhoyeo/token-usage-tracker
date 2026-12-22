//! Account facts behind a `missing_team_id` answer from Billing V2.
//!
//! Cursor answers `query-billing-items` with only
//! `{"availability":"missing_team_id"}` when it has no billing team for the
//! account. These two dashboard reads say whether the account is on unified
//! billing and which teams it belongs to, so the walk can retry with the only
//! team or report why there is nothing to read.

use super::super::{read_cursor_response_bytes_with_cap, CURSOR_HTTP_TIMEOUT};
use reqwest::header::HeaderMap;
use reqwest::{Client, Url};
use serde_json::{json, Value};
use std::time::Duration;

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Default, PartialEq)]
pub(super) struct AccountContext {
    unified: Option<bool>,
    plan: Option<String>,
    /// One entry per team; `None` for a team without a readable id.
    teams: Option<Vec<Option<u64>>>,
}

impl AccountContext {
    pub(super) fn sole_team(&self) -> Option<u64> {
        match self.teams.as_deref() {
            Some([id]) => *id,
            _ => None,
        }
    }

    /// Never includes a team id or anything else that identifies the account.
    pub(super) fn describe(&self) -> String {
        let unified = match self.unified {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        };
        let plan = self.plan.as_deref().unwrap_or("unknown");
        let teams = self
            .teams
            .as_ref()
            .map_or_else(|| "unknown".to_owned(), |teams| teams.len().to_string());
        let facts =
            format!("account check: unified billing {unified}, plan {plan}, billing teams {teams}");
        if self.unified == Some(false) && self.teams.as_ref().is_some_and(Vec::is_empty) {
            format!(
                "{facts}; Billing V2 has no billing team to read for this account, and an account that is not on unified billing gets its usage from the legacy usage endpoint"
            )
        } else {
            facts
        }
    }
}

/// Best effort: a read that fails leaves its facts unknown.
pub(super) async fn fetch(
    client: &Client,
    headers: &HeaderMap,
    billing_endpoint: &str,
    budget: Duration,
) -> AccountContext {
    let post = |path: &'static str| async move {
        let url = Url::parse(billing_endpoint).ok()?.join(path).ok()?;
        let response = client
            .post(url)
            .headers(headers.clone())
            .json(&json!({}))
            .timeout(budget.min(CURSOR_HTTP_TIMEOUT))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let body =
            read_cursor_response_bytes_with_cap(response, MAX_RESPONSE_BYTES, "account JSON")
                .await
                .ok()?;
        serde_json::from_slice::<Value>(&body).ok()
    };
    let plan_info = post("/api/dashboard/get-plan-info").await;
    let teams = post("/api/dashboard/teams").await;
    let (unified, plan) = plan_info.as_ref().map_or((None, None), parse_plan_info);
    AccountContext {
        unified,
        plan,
        teams: teams.as_ref().and_then(parse_teams),
    }
}

/// The dashboard's proto JSON omits `false`, so a plan answer without
/// `isMerged` means the account is not on unified billing.
fn parse_plan_info(value: &Value) -> (Option<bool>, Option<String>) {
    let plan_info = value.get("planInfo").filter(|info| info.is_object());
    let unified = value
        .get("isMerged")
        .and_then(Value::as_bool)
        .or_else(|| plan_info.map(|_| false));
    let plan = plan_info
        .and_then(|info| info.get("planName"))
        .and_then(Value::as_str)
        .filter(|name| is_plan_name(name))
        .map(str::to_owned);
    (unified, plan)
}

fn is_plan_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '+' | '_' | '-'))
}

fn parse_teams(value: &Value) -> Option<Vec<Option<u64>>> {
    let map = value.as_object()?;
    match map.get("teams") {
        Some(teams) => Some(teams.as_array()?.iter().map(parse_team_id).collect()),
        // Proto JSON also omits an empty list.
        None => map.is_empty().then(Vec::new),
    }
}

fn parse_team_id(team: &Value) -> Option<u64> {
    let id = team.get("id")?;
    id.as_u64().or_else(|| id.as_str()?.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_info_without_is_merged_is_not_unified() {
        assert_eq!(
            parse_plan_info(&json!({"planInfo": {"planName": "Pro+"}})),
            (Some(false), Some("Pro+".to_owned()))
        );
        assert_eq!(
            parse_plan_info(&json!({"isMerged": true, "planInfo": {}})),
            (Some(true), None)
        );
        assert_eq!(parse_plan_info(&json!({"error": "nope"})), (None, None));
        assert_eq!(
            parse_plan_info(&json!({"planInfo": {"planName": "someone@example.com"}})),
            (Some(false), None)
        );
    }

    #[test]
    fn teams_are_counted_and_only_a_sole_team_is_retried() {
        let context = |teams: Value| AccountContext {
            teams: parse_teams(&teams),
            ..AccountContext::default()
        };
        assert_eq!(context(json!({})).teams, Some(Vec::new()));
        assert_eq!(context(json!({"teams": []})).teams, Some(Vec::new()));
        assert_eq!(context(json!({"error": "nope"})).teams, None);
        assert_eq!(context(json!({"teams": [{"id": 7}]})).sole_team(), Some(7));
        assert_eq!(
            context(json!({"teams": [{"id": "8"}]})).sole_team(),
            Some(8)
        );
        assert_eq!(
            context(json!({"teams": [{"id": 7}, {"id": 8}]})).sole_team(),
            None
        );
    }
}
