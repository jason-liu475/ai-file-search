use std::future::pending;
use std::time::Duration;

use ai_file_search_indexer::RefreshSummary;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until};

use super::{now_unix_seconds, summary_result};

const MAX_ERROR_BYTES: usize = 512;

pub(super) struct Scheduler {
    timer: Option<Timer>,
    last_attempt: Option<Attempt>,
    last_success: Option<u64>,
}

struct Timer {
    period: Duration,
    next_due: Instant,
}

impl Timer {
    fn reset(&mut self) {
        self.next_due = Instant::now() + self.period;
    }
}

struct Attempt {
    completed_at: u64,
    result: Result<(usize, RefreshSummary), String>,
}

impl Scheduler {
    pub(super) fn new(seconds: Option<u64>) -> Self {
        Self {
            timer: seconds.map(|seconds| {
                let period = Duration::from_secs(seconds);
                Timer {
                    period,
                    next_due: Instant::now() + period,
                }
            }),
            last_attempt: None,
            last_success: None,
        }
    }

    // Cancellation by a ready connection must not consume or move the deadline.
    pub(super) async fn wait_due(&self) {
        let Some(timer) = &self.timer else {
            return pending().await;
        };
        if Instant::now() >= timer.next_due {
            return;
        }
        sleep_until(timer.next_due).await;
    }

    pub(super) fn manual_success(&mut self) {
        if let Some(timer) = &mut self.timer {
            timer.reset();
        }
    }

    pub(super) fn record(&mut self, result: Result<(usize, RefreshSummary), String>) {
        let Some(timer) = &mut self.timer else {
            return;
        };
        timer.reset();
        let completed_at = now_unix_seconds();
        if result.is_ok() {
            self.last_success = Some(completed_at);
        }
        self.last_attempt = Some(Attempt {
            completed_at,
            result: result.map_err(|message| safe_category(&message)),
        });
    }

    pub(super) fn status(&self) -> Value {
        let Some(timer) = &self.timer else {
            return json!({"enabled": false});
        };
        let attempt = self.last_attempt.as_ref();
        let (outcome, summary, error) = match attempt.map(|a| &a.result) {
            None => ("never", None, None),
            Some(Err(error)) => ("failed", None, Some(error)),
            Some(Ok((count, summary))) => {
                let outcome = if summary.has_changes() {
                    "updated"
                } else {
                    "unchanged"
                };
                (outcome, Some(summary_result(*count, summary)), None)
            }
        };
        json!({
            "enabled": true,
            "auto_refresh_seconds": timer.period.as_secs(),
            "outcome": outcome,
            "last_attempt_unix_seconds": attempt.map(|a| a.completed_at),
            "last_success_unix_seconds": self.last_success,
            "summary": summary,
            "error": error,
        })
    }
}

fn safe_category(message: &str) -> String {
    // Only retain a bounded copy of a category, never a raw path or IO diagnostic.
    let category = &message[..message.floor_char_boundary(MAX_ERROR_BYTES)];
    if category.trim().is_empty()
        || !category
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
    {
        return "automatic refresh failed".to_owned();
    }
    category.to_owned()
}

#[cfg(test)]
mod tests {
    use std::future::ready;
    use std::time::Duration;

    use ai_file_search_indexer::RefreshSummary;
    use serde_json::json;
    use tokio::time::{Instant, advance, timeout};

    use super::{MAX_ERROR_BYTES, Scheduler, now_unix_seconds, summary_result};

    const PERIOD: Duration = Duration::from_secs(30);
    const SECOND: Duration = Duration::from_secs(1);

    async fn due_before_ready_request(scheduler: &Scheduler) -> bool {
        tokio::select! {
            biased;
            () = scheduler.wait_due() => true,
            () = ready(()) => false,
        }
    }

    async fn assert_full_delay(scheduler: &Scheduler) {
        assert!(!due_before_ready_request(scheduler).await);
        advance(PERIOD.checked_sub(SECOND).unwrap()).await;
        assert!(!due_before_ready_request(scheduler).await);
        advance(SECOND).await;
        assert!(due_before_ready_request(scheduler).await);
    }

    #[tokio::test(start_paused = true)]
    async fn disabled_stays_pending_and_has_no_history() {
        let mut scheduler = Scheduler::new(None);
        assert!(timeout(PERIOD * 100, scheduler.wait_due()).await.is_err());
        scheduler.manual_success();
        scheduler.record(Err("scan failed".into()));
        advance(PERIOD).await;
        assert!(!due_before_ready_request(&scheduler).await);
        assert_eq!(scheduler.status(), json!({"enabled": false}));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_first_attempt_waits_one_period_from_readiness() {
        let start = Instant::now();
        let scheduler = Scheduler::new(Some(PERIOD.as_secs()));
        timeout(PERIOD + SECOND, scheduler.wait_due())
            .await
            .unwrap();
        assert!(start.elapsed() >= PERIOD);
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_ready_requests_cannot_starve_a_due_attempt() {
        let scheduler = Scheduler::new(Some(PERIOD.as_secs()));
        for _ in 0..PERIOD.as_secs() {
            assert!(!due_before_ready_request(&scheduler).await);
            assert_eq!(scheduler.status()["outcome"], "never");
            advance(SECOND).await;
        }
        assert!(due_before_ready_request(&scheduler).await);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_success_and_failure_both_delay_from_completion() {
        let mut scheduler = Scheduler::new(Some(PERIOD.as_secs()));
        advance(PERIOD).await;
        assert!(due_before_ready_request(&scheduler).await);
        advance(PERIOD * 3 + SECOND).await;
        scheduler.record(Ok((0, RefreshSummary::default())));
        assert_full_delay(&scheduler).await;

        advance(PERIOD * 2 + SECOND).await;
        scheduler.record(Err("scan failed".into()));
        assert_full_delay(&scheduler).await;
    }

    #[tokio::test(start_paused = true)]
    async fn resume_after_suspension_has_one_attempt_and_no_backlog() {
        let mut scheduler = Scheduler::new(Some(PERIOD.as_secs()));
        advance(PERIOD * 1000 + SECOND).await;
        assert!(due_before_ready_request(&scheduler).await);
        scheduler.record(Ok((0, RefreshSummary::default())));
        assert_full_delay(&scheduler).await;
    }

    #[tokio::test(start_paused = true)]
    async fn manual_success_only_moves_the_deadline_even_when_overdue() {
        let mut scheduler = Scheduler::new(Some(PERIOD.as_secs()));
        scheduler.record(Err("index open failed".into()));
        let before = scheduler.status();
        advance(PERIOD + SECOND).await;
        scheduler.manual_success();
        assert_eq!(scheduler.status(), before);
        assert_full_delay(&scheduler).await;
    }

    #[tokio::test(start_paused = true)]
    async fn status_tracks_only_the_latest_attempt_and_last_success() {
        let mut scheduler = Scheduler::new(Some(PERIOD.as_secs()));
        let initial = json!({
            "enabled": true,
            "auto_refresh_seconds": 30,
            "outcome": "never",
            "last_attempt_unix_seconds": null,
            "last_success_unix_seconds": null,
            "summary": null,
            "error": null,
        });
        assert_eq!(scheduler.status(), initial);
        scheduler.record(Err("scan failed".into()));
        let first_failure = scheduler.status();
        assert!(first_failure["last_attempt_unix_seconds"].is_u64());
        assert!(first_failure["last_success_unix_seconds"].is_null());

        let changed = RefreshSummary {
            removed: 1,
            unchanged: 2,
            ..RefreshSummary::default()
        };
        let before = now_unix_seconds();
        scheduler.record(Ok((2, changed.clone())));
        let updated = scheduler.status();
        let success = updated["last_success_unix_seconds"].as_u64().unwrap();
        assert!((before..=now_unix_seconds()).contains(&success));
        assert_eq!(updated["last_attempt_unix_seconds"], success);
        assert_eq!(updated["outcome"], "updated");
        assert_eq!(updated["summary"], summary_result(2, &changed));
        assert!(updated["error"].is_null());

        scheduler.record(Err("index save failed".into()));
        let failed = scheduler.status();
        assert_eq!(failed["outcome"], "failed");
        assert_eq!(failed["last_success_unix_seconds"], success);
        assert!(failed["summary"].is_null());
        assert_eq!(failed["error"], "index save failed");

        let unchanged = RefreshSummary {
            unchanged: 2,
            ..RefreshSummary::default()
        };
        scheduler.record(Ok((2, unchanged.clone())));
        let recovered = scheduler.status();
        assert_eq!(recovered["outcome"], "unchanged");
        assert_eq!(recovered["summary"], summary_result(2, &unchanged));
        assert_eq!(
            recovered["last_success_unix_seconds"],
            recovered["last_attempt_unix_seconds"]
        );
        assert!(recovered["error"].is_null());
        assert_eq!(Scheduler::new(Some(PERIOD.as_secs())).status(), initial);
    }

    #[test]
    fn errors_reject_paths_and_controls_and_bound_utf8_bytes() {
        let mut scheduler = Scheduler::new(Some(PERIOD.as_secs()));
        for message in [
            r"C:\private\index",
            r"\\host\share\secret",
            "scan failed: /home/private/index",
            "../secret",
            "scan\nfailed\r",
            "save\u{0}failed",
        ] {
            scheduler.record(Err(message.into()));
            assert_eq!(scheduler.status()["error"], "automatic refresh failed");
        }
        let prefix = "x".repeat(MAX_ERROR_BYTES - 1);
        scheduler.record(Err(format!("{prefix}\u{e9}")));
        assert_eq!(scheduler.status()["error"], prefix);
    }
}
