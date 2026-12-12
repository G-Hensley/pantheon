//! Observations, not inferred task transitions. Silence cannot distinguish a
//! thinking model, an approval prompt, or a worker that forgot to report back.
use crate::mcp::Task;
use serde::Serialize;

pub(crate) const QUIET_WARNING_MS: u64 = 5 * 60 * 1000;

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct TaskActivity {
    pub task_id: String,
    pub actor: String,
    pub state: String,
    pub quiet_ms: Option<u64>,
    pub waiting_on: Option<String>,
}

/// The quiet warning `wait_for_tasks` last returned early for.
#[derive(Clone, Debug)]
pub(crate) struct Notice {
    actor: String,
    at_ms: u64,
}

impl Notice {
    pub(crate) fn of(observation: &TaskActivity, now_ms: u64) -> Self {
        Self {
            actor: observation.actor.clone(),
            at_ms: now_ms,
        }
    }

    /// Whether `observation` is the quiet period already reported. A new actor
    /// is news, and so is a quiet period that began after the notice: the actor
    /// was active in between and has gone quiet again. Other attention states
    /// are never covered: they need the conductor to act, so they repeat.
    pub(crate) fn covers(&self, observation: &TaskActivity, now_ms: u64) -> bool {
        observation.state == "quiet"
            && self.actor == observation.actor
            && observation
                .quiet_ms
                .is_some_and(|quiet| now_ms.saturating_sub(quiet) <= self.at_ms)
    }
}

pub(crate) fn actor(task: &Task) -> &str {
    if task.status == "in_review" {
        &task.reviewer
    } else {
        &task.target
    }
}

pub(crate) fn observe(
    task: &Task,
    output_age_ms: Option<u64>,
    mcp_age_ms: Option<u64>,
    now_ms: u64,
) -> TaskActivity {
    let mut observation = TaskActivity {
        task_id: task.id.clone(),
        actor: actor(task).into(),
        state: task.status.clone(),
        quiet_ms: None,
        waiting_on: None,
    };
    if !task.recovery_reason.is_empty() {
        observation.state = "interrupted".into();
    } else if task.status == "blocked" {
        observation.state = "waiting_on_conductor".into();
        observation.waiting_on = Some(task.from.clone());
    } else if task.status == "queued" {
        // Queued work has not started. Its age is not an inactivity signal.
    } else if task.status == "in_review" && task.reviewer_gone {
        observation.state = "reviewer_unavailable".into();
    } else if task.mode == "headless" && task.status != "in_review" && task.status != "rework" {
        // The interactive pane's output does not describe its headless child.
        observation.state = "headless".into();
    } else if matches!(
        task.status.as_str(),
        "pending" | "overdue" | "rework" | "in_review"
    ) {
        // A recent MCP call is observed activity, not proof of progress. No
        // output clock means we cannot establish a period of silence.
        observation.quiet_ms = output_age_ms.map(|output| {
            output
                .min(mcp_age_ms.unwrap_or(output))
                .min(now_ms.saturating_sub(task.ts_ms))
        });
        if observation
            .quiet_ms
            .is_some_and(|age| age >= QUIET_WARNING_MS)
        {
            observation.state = "quiet".into();
        }
    }
    observation
}

pub(crate) fn describe(observation: &TaskActivity) -> String {
    match observation.state.as_str() {
        "quiet" => format!(
            "task {} on {}: no observed activity for {}s; task still open, reason unknown",
            observation.task_id,
            observation.actor,
            observation.quiet_ms.unwrap_or(0) / 1000
        ),
        "waiting_on_conductor" => format!(
            "task {} on {}: waiting for an answer from {}",
            observation.task_id,
            observation.actor,
            observation.waiting_on.as_deref().unwrap_or("its conductor")
        ),
        "reviewer_unavailable" => format!(
            "task {}: reviewer {} unavailable; reassign review",
            observation.task_id, observation.actor
        ),
        "interrupted" => format!(
            "task {}: assignment interrupted; explicit reassignment required",
            observation.task_id
        ),
        _ => format!("task {}: {}", observation.task_id, observation.state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(status: &str) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": "task-1", "from": "conductor", "target": "worker",
            "task": "Check the parser", "status": status, "result": "",
            "ts_ms": 100, "reviewer": "reviewer"
        }))
        .unwrap()
    }

    #[test]
    fn quiet_requires_the_threshold_and_both_activity_sources() {
        let t = task("pending");
        let now = QUIET_WARNING_MS + 100;
        assert_ne!(
            observe(&t, Some(QUIET_WARNING_MS - 1), None, now).state,
            "quiet"
        );
        assert_eq!(
            observe(&t, Some(QUIET_WARNING_MS), None, now).state,
            "quiet"
        );
        assert_eq!(
            observe(&t, Some(QUIET_WARNING_MS), Some(10), now).quiet_ms,
            Some(10)
        );
        assert_ne!(
            observe(&t, Some(QUIET_WARNING_MS), Some(10), now).state,
            "quiet"
        );
        assert_eq!(
            observe(&t, None, Some(QUIET_WARNING_MS), now).quiet_ms,
            None
        );
        assert_eq!(t.status, "pending");
    }

    #[test]
    fn new_dispatch_and_clock_rollback_cannot_look_quiet() {
        let t = task("pending");
        assert_eq!(observe(&t, Some(900_000), None, 101).quiet_ms, Some(1));
        assert_eq!(observe(&t, Some(900_000), None, 99).quiet_ms, Some(0));
    }

    #[test]
    fn review_activity_belongs_to_reviewer_and_questions_to_conductor() {
        let review = observe(&task("in_review"), Some(100), None, 1000);
        assert_eq!(review.actor, "reviewer");
        let blocked = observe(&task("blocked"), Some(900_000), None, 900_100);
        assert_eq!(blocked.state, "waiting_on_conductor");
        assert_eq!(blocked.waiting_on.as_deref(), Some("conductor"));
        assert!(describe(&blocked).contains("answer from conductor"));
        assert_eq!(blocked.quiet_ms, None);
    }

    #[test]
    fn quiet_description_reports_seconds_and_preserves_uncertainty() {
        let t = task("pending");
        let quiet_ms = QUIET_WARNING_MS + 5999;
        let observation = observe(&t, Some(quiet_ms), None, t.ts_ms + quiet_ms);
        assert_eq!(
            describe(&observation),
            "task task-1 on worker: no observed activity for 305s; task still open, reason unknown"
        );
        // Unknown output observations retain the task status instead of
        // inventing a quiet duration.
        assert_eq!(
            describe(&observe(&t, None, None, t.ts_ms + quiet_ms)),
            "task task-1: pending"
        );
    }

    #[test]
    fn a_notice_covers_only_the_episode_it_reported() {
        let t = task("pending");
        let now = 10 * QUIET_WARNING_MS;
        let quiet = observe(&t, Some(QUIET_WARNING_MS), None, now);
        let notice = Notice::of(&quiet, now);
        // The same silence, observed later, has only grown.
        let later = now + 60_000;
        let grown = observe(&t, Some(QUIET_WARNING_MS + 60_000), None, later);
        assert!(notice.covers(&grown, later));
        // Activity after the notice, then another full quiet period.
        let again = now + 2 * QUIET_WARNING_MS;
        let renewed = observe(&t, Some(QUIET_WARNING_MS), None, again);
        assert!(!notice.covers(&renewed, again));
        let mut moved = t.clone();
        moved.target = "other".into();
        assert!(!notice.covers(&observe(&moved, Some(QUIET_WARNING_MS), None, now), now));
    }

    #[test]
    fn unavailable_reviewer_requires_reassignment_even_with_recent_activity() {
        let mut t = task("in_review");
        t.reviewer_gone = true;
        assert!(t.recovery_reason.is_empty());
        let observation = observe(&t, Some(0), Some(0), 900_100);
        assert_eq!(observation.state, "reviewer_unavailable");
        assert_eq!(observation.actor, "reviewer");
        assert_eq!(observation.quiet_ms, None);
        assert_eq!(
            describe(&observation),
            "task task-1: reviewer reviewer unavailable; reassign review"
        );
        assert_eq!(t.status, "in_review");
    }

    #[test]
    fn queued_interrupted_and_headless_work_do_not_borrow_pane_silence() {
        let mut t = task("queued");
        assert_eq!(observe(&t, Some(900_000), None, 900_100).quiet_ms, None);
        t.status = "in_review".into();
        t.recovery_reason = "App restarted".into();
        assert_eq!(
            observe(&t, Some(900_000), None, 900_100).state,
            "interrupted"
        );
        assert_eq!(
            describe(&observe(&t, Some(900_000), None, 900_100)),
            "task task-1: assignment interrupted; explicit reassignment required"
        );
        t.recovery_reason.clear();
        t.status = "pending".into();
        t.mode = "headless".into();
        assert_eq!(observe(&t, Some(900_000), None, 900_100).state, "headless");
        for (status, actor) in [("rework", "worker"), ("in_review", "reviewer")] {
            t.status = status.into();
            let observation = observe(&t, Some(900_000), None, 900_100);
            assert_eq!(observation.state, "quiet");
            assert_eq!(observation.actor, actor);
            assert_eq!(observation.quiet_ms, Some(900_000));
        }
    }
}
