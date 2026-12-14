//! Which project each item belongs to, worked out from the settings every time.
//!
//! Nothing about projects is stored on existing items: a pull request or issue follows its repository, a Slack
//! conversation the server it was read from, and a task the project it was created in. Moving a repository to another
//! project moves its cards too. Whatever matches no project belongs to the first one, so no item ever drops out of
//! every view.
//!
//! Items, cards and feed events are the JSON the desk sends the page, as Python's dicts are.

use serde_json::{Map, Value};

use crate::pycompat::py_truthy;
use crate::store::ACTIVE;

static EMPTY: Vec<Value> = Vec::new();

fn list(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&EMPTY, Vec::as_slice)
}

fn projects(cfg: &Value) -> &[Value] {
    list(cfg.get("projects"))
}

pub(crate) fn repos(cfg: &Value) -> Vec<&str> {
    projects(cfg)
        .iter()
        .flat_map(|project| list(project.get("repos")))
        .filter_map(Value::as_str)
        .collect()
}

/// Repositories on this machine a project's tasks may work in (absolute paths).
pub(crate) fn local_repos(project: &Value) -> Vec<&str> {
    list(project.get("local_repos"))
        .iter()
        .filter_map(Value::as_str)
        .collect()
}

pub(crate) fn by_id<'c>(cfg: &'c Value, project_id: &str) -> Option<&'c Value> {
    projects(cfg).iter().find(|p| p["id"] == project_id)
}

/// The project of an item of this kind with this meta.
pub(crate) fn project_of<'c>(kind: &str, meta: &Value, cfg: &'c Value) -> &'c Value {
    let projects = projects(cfg);
    let field = |key: &str| meta.get(key).unwrap_or(&Value::Null);
    let holds = |project: &Value, key: &str, value: &Value| list(project.get(key)).contains(value);
    if kind == "task"
        && let Some(found) = projects.iter().find(|p| p["id"] == *field("project"))
    {
        return found;
    }
    let found = if kind == "slack" {
        projects
            .iter()
            .find(|p| holds(p, "slack_servers", field("slack_server")))
    } else if field("host") == "bitbucket" {
        projects.iter().find(|p| holds(p, "bitbucket_repos", field("repo")))
    } else {
        projects.iter().find(|p| holds(p, "repos", field("repo")))
    };
    found.unwrap_or(&projects[0])
}

/// Where a reply to a Slack conversation goes: the server it came from, or its project's. For a Slack item
/// (`desk.py:410`), given its meta.
pub(crate) fn slack_server_of<'a>(meta: &'a Value, cfg: &'a Value) -> Option<&'a str> {
    match meta.get("slack_server").filter(|server| py_truthy(server)) {
        Some(server) => server.as_str(),
        None => list(project_of("slack", meta, cfg).get("slack_servers"))
            .first()
            .and_then(Value::as_str),
    }
}

fn shown_with_project(entry: &Value, project: &Value, leave_out: &[&str]) -> Map<String, Value> {
    let mut shown: Map<String, Value> = entry
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| !leave_out.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    shown.insert("project".into(), project["id"].clone());
    shown.insert("project_name".into(), project["name"].clone());
    shown
}

/// Cards with their project's id and name, without their meta; only one project's when one is named.
pub(crate) fn cards_in(cards: &[Value], cfg: &Value, project_id: Option<&str>) -> Vec<Value> {
    let mut shown = Vec::new();
    for card in cards {
        let empty = Value::Object(Map::new());
        let meta = card.get("meta").filter(|m| py_truthy(m)).unwrap_or(&empty);
        let project = project_of(card["kind"].as_str().unwrap_or(""), meta, cfg);
        if project_id.is_none() && project.get("closed").is_some_and(py_truthy) {
            continue;
        }
        if project_id.is_some_and(|id| project["id"] != id) {
            continue;
        }
        let field = |key: &str| meta.get(key).filter(|v| py_truthy(v)).cloned();
        let status = card.get("status").and_then(Value::as_str);
        // A pull request: still open on its host while under review, or how it ended there, when the desk knows.
        let pr_state = if card.get("kind").is_some_and(|k| k == "pr") {
            if status.is_some_and(|s| ACTIVE.contains(&s)) {
                Some(field("ended").unwrap_or_else(|| "open".into()))
            } else {
                field("ended")
            }
        } else {
            None
        };
        let mut entry = shown_with_project(card, project, &["meta"]);
        let mut add = |key: &str, value: Option<Value>| {
            if let Some(value) = value.filter(py_truthy) {
                entry.insert(key.into(), value);
            }
        };
        add("pr", field("pr")); // a task's pull request, for its card
        add("waiting_for", field("waiting_for").filter(|_| status == Some("ready"))); // what a waiting task waits for
        add("activity", field("activity").filter(|_| status == Some("analyzing"))); // what a working task does now
        add("pr_state", pr_state);
        add("checkout", field("checkout"));
        add("worktree_kept", field("worktree_kept").map(|_| Value::Bool(true)));
        shown.push(Value::Object(entry));
    }
    shown
}

/// Task progress events with their project's id and name, without raw meta; filtered to one project when named.
pub(crate) fn feed_in(events: &[Value], cfg: &Value, project_id: Option<&str>) -> Vec<Value> {
    let mut shown = Vec::new();
    for event in events {
        let empty = Value::Object(Map::new());
        let meta = event.get("meta").filter(|m| py_truthy(m)).unwrap_or(&empty);
        let kind = event.get("item_kind").map_or(Some("task"), Value::as_str).unwrap_or("");
        let project = project_of(kind, meta, cfg);
        if project_id.is_none() && project.get("closed").is_some_and(py_truthy) {
            continue;
        }
        if project_id.is_none_or(|id| project["id"] == id) {
            shown.push(Value::Object(shown_with_project(
                event,
                project,
                &["meta", "item_kind"],
            )));
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::merge;
    use serde_json::json;

    fn alpha() -> Value {
        json!({"id": "alpha", "name": "Alpha", "repos": ["acme/api", "acme/web"], "slack_servers": ["claude_ai_Slack"]})
    }

    fn beta() -> Value {
        json!({"id": "beta", "name": "Beta", "repos": ["acme/billing"], "slack_servers": ["plugin_slack"]})
    }

    fn cfg_of(listed: &[Value]) -> Value {
        merge(&json!({"projects": listed}))
    }

    fn cfg() -> Value {
        cfg_of(&[alpha(), beta()])
    }

    /// The id of the project of an item of this kind with this meta.
    fn of(kind: &str, meta: Value, cfg: &Value) -> String {
        project_of(kind, &meta, cfg)["id"].as_str().unwrap().to_string()
    }

    fn with(project: Value, changes: Value) -> Value {
        let mut project = project;
        for (key, value) in changes.as_object().unwrap() {
            project[key] = value.clone();
        }
        project
    }

    // BitbucketTest

    #[test]
    fn a_bitbucket_pull_request_follows_its_bitbucket_repository_not_githubs_of_the_same_name() {
        let gamma =
            json!({"id": "gamma", "name": "Gamma", "repos": [], "slack_servers": [], "bitbucket_repos": ["acme/web"]});
        let both = cfg_of(&[alpha(), gamma]); // acme/web is on GitHub in Alpha and on Bitbucket in Gamma
        assert_eq!(
            of("pr", json!({"repo": "acme/web", "host": "bitbucket"}), &both),
            "gamma"
        );
        assert_eq!(of("pr", json!({"repo": "acme/web"}), &both), "alpha");
    }

    // SourcesTest

    #[test]
    fn the_repositories_of_every_project_in_order() {
        assert_eq!(repos(&cfg()), ["acme/api", "acme/web", "acme/billing"]);
    }

    // ProjectOfTest

    #[test]
    fn pull_requests_and_issues_follow_their_repository() {
        assert_eq!(of("pr", json!({"repo": "acme/billing"}), &cfg()), "beta");
        assert_eq!(of("issue", json!({"repo": "acme/web"}), &cfg()), "alpha");
    }

    #[test]
    fn a_repository_moved_to_another_project_takes_its_items_along() {
        let moved = cfg_of(&[
            with(alpha(), json!({"repos": ["acme/api"]})),
            with(beta(), json!({"repos": ["acme/billing", "acme/web"]})),
        ]);
        assert_eq!(of("pr", json!({"repo": "acme/web"}), &moved), "beta");
    }

    #[test]
    fn slack_conversations_follow_the_server_they_were_read_from() {
        assert_eq!(of("slack", json!({"slack_server": "plugin_slack"}), &cfg()), "beta");
        assert_eq!(of("slack", json!({"slack_server": "claude_ai_Slack"}), &cfg()), "alpha");
    }

    #[test]
    fn a_task_stays_in_the_project_it_was_created_in() {
        assert_eq!(
            of("task", json!({"project": "beta", "repo": "acme/api"}), &cfg()),
            "beta"
        );
    }

    #[test]
    fn a_task_from_before_projects_follows_its_repository() {
        assert_eq!(of("task", json!({"repo": "acme/billing"}), &cfg()), "beta");
    }

    #[test]
    fn what_matches_no_project_belongs_to_the_first_one() {
        for (kind, meta) in [
            ("slack", json!({})),                    // read before projects: no server recorded
            ("task", json!({})),                     // no project, no repository
            ("pr", json!({"repo": "acme/gone"})),    // its repository left every project
            ("task", json!({"project": "removed"})), // its project was removed
            ("slack", json!({"slack_server": "old_server"})),
        ] {
            assert_eq!(of(kind, meta.clone(), &cfg()), "alpha", "{kind} {meta}");
        }
    }

    #[test]
    fn a_slack_item_sends_through_its_own_server_or_its_projects() {
        let cfg = cfg();
        assert_eq!(
            slack_server_of(&json!({"slack_server": "plugin_slack"}), &cfg),
            Some("plugin_slack")
        );
        assert_eq!(slack_server_of(&json!({}), &cfg), Some("claude_ai_Slack"));
    }

    // CardsTest

    fn cards() -> Vec<Value> {
        vec![
            json!({"id": 1, "kind": "pr", "meta": {"repo": "acme/web"}}),
            json!({"id": 2, "kind": "slack", "meta": {"slack_server": "plugin_slack", "messages": ["long"]}}),
            json!({"id": 3, "kind": "task", "meta": {"project": "beta"}}),
        ]
    }

    fn ids(shown: &[Value]) -> Vec<i64> {
        shown.iter().map(|c| c["id"].as_i64().unwrap()).collect()
    }

    #[test]
    fn every_card_says_its_project_and_leaves_its_details_out() {
        let shown = cards_in(&cards(), &cfg(), None);
        let seen: Vec<(i64, &str, &str)> = shown
            .iter()
            .map(|c| {
                (
                    c["id"].as_i64().unwrap(),
                    c["project"].as_str().unwrap(),
                    c["project_name"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(seen, [(1, "alpha", "Alpha"), (2, "beta", "Beta"), (3, "beta", "Beta")]);
        assert!(!shown.iter().any(|c| c.get("meta").is_some()));
    }

    #[test]
    fn a_card_carries_its_tasks_pull_request() {
        let mut cards = cards();
        cards[0]["meta"]["pr"] = json!({"number": 12, "url": "https://x", "line": "PR #12"});
        let shown = cards_in(&cards, &cfg(), None);
        assert_eq!(shown[0]["pr"]["line"], "PR #12");
        assert!(shown[1].get("pr").is_none());
    }

    #[test]
    fn a_waiting_tasks_card_says_what_it_waits_for() {
        let cards = [
            json!({"id": 1, "kind": "task", "status": "ready", "meta": {"project": "alpha", "waiting_for": "asks to run tests"}}),
            json!({"id": 2, "kind": "task", "status": "done", "meta": {"project": "alpha", "waiting_for": "old"}}),
        ];
        let shown = cards_in(&cards, &cfg(), None);
        assert_eq!(shown[0]["waiting_for"], "asks to run tests");
        assert!(shown[1].get("waiting_for").is_none());
    }

    #[test]
    fn a_tasks_card_says_where_it_works_and_on_which_branch() {
        let checkout = json!({"path": "/w/item-1/repo", "branch": "bahia/task-1"});
        let cards = [
            json!({"id": 1, "kind": "task", "status": "ready", "meta": {"project": "alpha", "checkout": checkout}}),
            json!({"id": 2, "kind": "task", "status": "ready", "meta": {"project": "alpha"}}),
        ];
        let shown = cards_in(&cards, &cfg(), None);
        assert_eq!(shown[0]["checkout"], checkout);
        assert!(shown[1].get("checkout").is_none());
    }

    #[test]
    fn a_card_says_its_worktree_was_kept() {
        let cards = [
            json!({"id": 1, "kind": "task", "status": "done", "meta": {"project": "alpha", "worktree_kept": true}}),
            json!({"id": 2, "kind": "task", "status": "done", "meta": {"project": "alpha", "worktree_kept": false}}),
        ];
        let shown = cards_in(&cards, &cfg(), None);
        assert_eq!(shown[0]["worktree_kept"], true);
        assert!(shown[1].get("worktree_kept").is_none());
    }

    fn pr_states(cards: &[Value]) -> Vec<Option<String>> {
        cards_in(cards, &cfg(), None)
            .iter()
            .map(|c| c.get("pr_state").map(|s| s.as_str().unwrap().into()))
            .collect()
    }

    #[test]
    fn a_pull_requests_card_on_the_board_says_whether_it_is_in_review_merged_or_closed() {
        let cards = [
            json!({"id": 1, "kind": "pr", "status": "ready", "meta": {"repo": "acme/web"}}),
            json!({"id": 2, "kind": "pr", "status": "held", "meta": {"repo": "acme/web", "ended": "merged"}}),
            json!({"id": 3, "kind": "pr", "status": "analyzing", "meta": {"repo": "acme/web", "ended": "closed"}}),
            json!({"id": 4, "kind": "pr", "status": "merged", "meta": {"repo": "acme/web", "ended": "merged"}}),
            json!({"id": 5, "kind": "issue", "status": "ready", "meta": {"repo": "acme/web"}}),
        ];
        let open = |s: &str| Some(s.to_string());
        assert_eq!(
            pr_states(&cards),
            [open("open"), open("merged"), open("closed"), open("merged"), None]
        );
    }

    #[test]
    fn a_finished_pull_requests_card_says_how_it_ended_when_the_desk_knows() {
        let cards = [
            json!({"id": 1, "kind": "pr", "status": "done", "meta": {"repo": "acme/web", "ended": "closed"}}),
            json!({"id": 2, "kind": "pr", "status": "merged", "meta": {"repo": "acme/web"}}), // its status says it
            json!({"id": 3, "kind": "pr", "status": "discarded", "meta": {"repo": "acme/web"}}),
        ];
        assert_eq!(pr_states(&cards), [Some("closed".to_string()), None, None]);
    }

    #[test]
    fn a_project_keeps_only_its_cards() {
        assert_eq!(ids(&cards_in(&cards(), &cfg(), Some("beta"))), [2, 3]);
        assert_eq!(ids(&cards_in(&cards(), &cfg(), Some("alpha"))), [1]);
    }

    #[test]
    fn a_projects_local_repositories_are_its_folders_or_none() {
        assert_eq!(
            local_repos(&with(alpha(), json!({"local_repos": ["/code/tool", "/code/lib"]}))),
            ["/code/tool", "/code/lib"]
        );
        assert!(local_repos(&alpha()).is_empty());
    }

    #[test]
    fn projects_are_found_by_id() {
        let cfg = cfg();
        assert_eq!(by_id(&cfg, "beta").unwrap()["name"], "Beta");
        assert!(by_id(&cfg, "gamma").is_none());
    }

    #[test]
    fn closed_projects_are_hidden_from_all_view_but_kept_when_named() {
        let mut closed = cfg();
        closed["projects"][1]["closed"] = json!(true);
        assert_eq!(ids(&cards_in(&cards(), &closed, None)), [1]);
        assert_eq!(ids(&cards_in(&cards(), &closed, Some("beta"))), [2, 3]);
        let events = [
            json!({"id": 1, "item_kind": "task", "meta": {"project": "alpha"}}),
            json!({"id": 2, "item_kind": "task", "meta": {"project": "beta"}}),
        ];
        assert_eq!(ids(&feed_in(&events, &closed, None)), [1]);
        assert_eq!(ids(&feed_in(&events, &closed, Some("beta"))), [2]);
    }

    #[test]
    fn a_card_keeps_its_keys_in_order_and_adds_its_project_after_them() {
        // `{**card without meta, "project": ..., "project_name": ..., ...}`: the order Python's dict gives.
        let card = json!({"id": 7, "kind": "task", "status": "analyzing", "title": "t",
                          "meta": {"project": "beta", "activity": "Running tests", "pr": {"number": 3}}});
        let shown = cards_in(&[card], &cfg(), None);
        let keys: Vec<&str> = shown[0].as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "id",
                "kind",
                "status",
                "title",
                "project",
                "project_name",
                "pr",
                "activity"
            ]
        );
        let event = json!({"id": 1, "item_kind": "task", "kind": "turn", "meta": {}, "summary": "s"});
        let shown = feed_in(&[event], &cfg(), None);
        let keys: Vec<&str> = shown[0].as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["id", "kind", "summary", "project", "project_name"]);
    }
}
