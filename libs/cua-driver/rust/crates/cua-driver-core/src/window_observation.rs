// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The operator controls the window observation deadline. A result can
//! contain only effects verified before it was sealed. The next authorized
//! action can mention a later structural event without crediting either
//! input. See cua-driver/models/desktop_state.tla.

use crate::desktop_state::{desktop, DesktopState, Dispatch, Event};
use crate::post_action_wait::{self, PostActionWait};
use crate::step_pacing::{self, StepPacing, BATCH_PACING_ENV};
use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Nested executors retain a continuous observer regardless of step index.
pub async fn with_observer<F: Future>(future: F) -> F::Output {
    let mut dispatch = Dispatch::current();
    dispatch.observer = true;
    dispatch.scope(future).await
}

impl Dispatch {
    pub(crate) fn pacing(&self, env: Option<&str>) -> StepPacing {
        let role = if self.observer {
            StepPacing::Batched
        } else {
            self.step.unwrap_or_default()
        };
        step_pacing::resolve(role, env)
    }

    /// Parse the existing per-call option only on platforms and tools
    /// that advertise it. An observer never changes the wire arguments.
    pub(crate) fn action_wait(
        self,
        tool: &str,
        args: &serde_json::Value,
    ) -> Result<PostActionWait, (String, serde_json::Value)> {
        if !post_action_wait::accepts(tool) {
            return Ok(PostActionWait::Report);
        }
        let requested = post_action_wait::from_args(tool, args)?;
        Ok(self.wait_for(
            tool,
            requested,
            std::env::var(BATCH_PACING_ENV).ok().as_deref(),
        ))
    }

    /// Only tools with a detachable report can return immediately. In
    /// particular, X11 must still collect synchronous delivery evidence.
    fn wait_for(&self, tool: &str, requested: PostActionWait, env: Option<&str>) -> PostActionWait {
        if !post_action_wait::accepts(tool) {
            PostActionWait::Report
        } else if self.observer && self.pacing(env) == StepPacing::Batched {
            PostActionWait::None
        } else if requested == PostActionWait::Later
            && (step_pacing::is_full(env) || crate::input_pacing::fixed_waits())
        {
            // The operator asked for every wait the driver can make.
            PostActionWait::Report
        } else {
            requested
        }
    }

    /// Resolve the synchronous report budget before leaving the dispatch
    /// task. A shorter report cannot shorten a native focus guard.
    pub fn report_budget(&self, timeout: Duration, direct: Duration) -> Duration {
        self.resolve(
            timeout,
            direct,
            std::env::var(BATCH_PACING_ENV).ok().as_deref(),
        )
    }

    fn resolve(&self, timeout: Duration, direct: Duration, env: Option<&str>) -> Duration {
        match self.wait {
            PostActionWait::Later | PostActionWait::None => Duration::ZERO,
            PostActionWait::Report => self.pacing(env).report_window(direct).min(timeout),
        }
    }
}

/// The windows a caller knows about: those on screen before its last action
/// and those reported to it since. Ids alone; titles are read when a report is
/// made.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeenWindows {
    /// The process the caller acted on. Filled in by the registry.
    pub pid: u32,
    pub ids: HashSet<u32>,
    /// The Space shown then. Another one shows windows that are not new.
    pub space: Option<u64>,
    /// Until when a window of another process counts too.
    pub until: Option<Instant>,
    /// When the app has had time to react to the input. The action returned
    /// without waiting for this, so a call that comes sooner does.
    pub settled_at: Option<Instant>,
    /// The app was seen to have taken the input. The next action can follow
    /// at once; a read still shows what the app makes of it.
    pub taken: bool,
}

/// How much longer than an action a read waits. An app has handled the input
/// before it has drawn the result: on a busy machine a web page's screenshot
/// taken sooner still shows the old picture.
const DRAW_TIME: Duration = Duration::from_millis(55);

/// Processes and callers whose last action is remembered at a time.
const REMEMBERED_ACTIONS: usize = 16;

/// The last action of each caller on each process, oldest first. One per
/// registry. No detached readers, captured window titles or lease references.
#[derive(Default)]
pub(crate) struct ActionCursor(Mutex<VecDeque<Previous>>);

struct Previous {
    owner: Option<String>,
    pid: u32,
    epoch: u64,
    until: Instant,
    seen: Option<Arc<SeenWindows>>,
}

impl ActionCursor {
    pub(crate) async fn observe(
        &self,
        owner: Option<&str>,
        pid: Option<u64>,
        action: impl Future<Output = crate::protocol::ToolResult>,
    ) -> crate::protocol::ToolResult {
        let timeout = window_change_timeout();
        self.record(desktop(), owner, pid, timeout, action).await
    }

    /// Run a read of `pid` that can name the windows which appeared since the
    /// caller's last action there. What the read did not report stays due.
    pub(crate) async fn observe_read(
        &self,
        owner: Option<&str>,
        pid: Option<u64>,
        read: impl Future<Output = crate::protocol::ToolResult>,
    ) -> crate::protocol::ToolResult {
        self.record_read(desktop(), owner, pid, read).await
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, VecDeque<Previous>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn take(&self, owner: Option<&str>, pid: u32) -> Option<Previous> {
        let mut entries = self.entries();
        let at = entries.iter().position(|p| p.is(owner, pid))?;
        entries.remove(at)
    }

    fn put(&self, previous: Previous) {
        let mut entries = self.entries();
        entries.retain(|p| !p.is(previous.owner.as_deref(), previous.pid));
        if entries.len() == REMEMBERED_ACTIONS {
            entries.pop_front();
        }
        entries.push_back(previous);
    }

    /// Hold a read that follows the same caller's action too closely to show
    /// its effect.
    pub(crate) async fn settle_for_read(&self, owner: Option<&str>, pid: Option<u64>) {
        self.settle(pid, DRAW_TIME, |p, _| p.owner.as_deref() == owner)
            .await;
    }

    /// Hold an action that would reach the process before it has handled the
    /// last one, whoever sent that: a key typed before a click has moved the
    /// focus goes to the wrong field.
    pub(crate) async fn settle_for_action(&self, pid: Option<u64>) {
        self.settle(pid, Duration::ZERO, |_, seen| !seen.taken)
            .await;
    }

    /// A call without a process follows the actions on all of them.
    async fn settle(
        &self,
        pid: Option<u64>,
        extra: Duration,
        holds: impl Fn(&Previous, &SeenWindows) -> bool,
    ) {
        let settled_at = self
            .entries()
            .iter()
            .filter(|p| pid.is_none_or(|pid| pid == u64::from(p.pid)))
            .filter_map(|p| Some((p, p.seen.as_ref()?)))
            .filter(|(p, seen)| holds(p, seen))
            .filter_map(|(_, seen)| Some(seen.settled_at? + extra))
            .max();
        if let Some(at) = settled_at.filter(|at| *at > Instant::now()) {
            tokio::time::sleep_until(at.into()).await;
        }
    }

    async fn record_read(
        &self,
        state: &DesktopState,
        owner: Option<&str>,
        pid: Option<u64>,
        read: impl Future<Output = crate::protocol::ToolResult>,
    ) -> crate::protocol::ToolResult {
        let pid = pid.and_then(|p| u32::try_from(p).ok()).unwrap_or_default();
        let seen = self
            .entries()
            .iter()
            .find(|p| p.is(owner, pid))
            .and_then(|p| p.seen.clone());
        let Some(seen) = seen else {
            return read.await;
        };
        let leaves = Arc::new(Mutex::new(None));
        let mut dispatch = Dispatch::current();
        dispatch.seen = Some(seen.clone());
        dispatch.leaves = Some(leaves.clone());
        let result = dispatch.scope(read).await;
        let left = leaves.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(left) = left.filter(|_| result.is_error != Some(true)) {
            // An action that ran meanwhile has its own windows.
            if let Some(previous) = self.entries().iter_mut().find(|p| {
                p.is(owner, pid) && p.seen.as_ref().is_some_and(|s| Arc::ptr_eq(s, &seen))
            }) {
                previous.seen = Some(Arc::new(SeenWindows { pid, ..left }));
                previous.epoch = state.snapshot().epoch;
            }
        }
        result
    }

    async fn record(
        &self,
        state: &DesktopState,
        owner: Option<&str>,
        pid: Option<u64>,
        timeout: Duration,
        action: impl Future<Output = crate::protocol::ToolResult>,
    ) -> crate::protocol::ToolResult {
        let pid = pid.and_then(|p| u32::try_from(p).ok()).unwrap_or_default();
        let previous = self.take(owner, pid);
        let earlier = previous
            .as_ref()
            .filter(|p| Instant::now() <= p.until + Duration::from_secs(10))
            .and_then(|p| state.change_since(p.epoch, p.until, pid));
        let leaves = Arc::new(Mutex::new(None));
        let mut dispatch = Dispatch::current();
        dispatch.previous_open = match earlier {
            Some(Event::Open(w) | Event::Modal(w)) if w.id != 0 => Some(w),
            _ => None,
        };
        dispatch.seen = previous.as_ref().and_then(|p| p.seen.clone());
        dispatch.leaves = Some(leaves.clone());
        let mut result = dispatch.scope(action).await;
        if pid == 0 || timeout.is_zero() {
            return result;
        }
        let left = leaves.lock().unwrap_or_else(|p| p.into_inner()).take();
        let left = left.map(|left| Arc::new(SeenWindows { pid, ..left }));
        let remember = |seen| Previous {
            owner: owner.map(str::to_owned),
            pid,
            epoch: state.snapshot().epoch,
            until: Instant::now() + timeout,
            seen,
        };
        if result.is_error == Some(true) {
            // An error names no windows, so what was due before it still is.
            // It can follow input that was sent, which has to settle too.
            let due = match (previous, left) {
                (Some(mut due), Some(left)) => {
                    due.seen = Some(due.seen.map_or(left.clone(), |seen| {
                        Arc::new(SeenWindows {
                            settled_at: left.settled_at,
                            taken: left.taken,
                            ..SeenWindows::clone(&seen)
                        })
                    }));
                    Some(due)
                }
                (previous, left) => previous.or_else(|| left.map(|l| remember(Some(l)))),
            };
            if let Some(due) = due {
                self.put(due);
            }
            return result;
        }
        // An adapter that compared the windows itself has named the new ones.
        let compared = left.is_some() && previous.as_ref().is_some_and(|p| p.seen.is_some());
        let earlier =
            earlier.filter(|e| !(compared && matches!(e, Event::Open(_) | Event::Modal(_))));
        // An action that did not look at the windows leaves the older ones due.
        self.put(remember(left.or(previous.and_then(|p| p.seen))));
        if result
            .structured_content
            .as_ref()
            .is_some_and(|s| s.get("earlier_new_windows").is_some())
        {
            return result;
        }
        if let (Some(event), Some(crate::protocol::Content::Text { text, .. })) =
            (earlier, result.content.first_mut())
        {
            let (what, w) = match event {
                Event::Open(w) => ("opened", w),
                Event::Close(w) => ("closed", w),
                Event::Modal(w) => ("opened a dialog", w),
                Event::Menu(w, _) => ("opened a menu", w),
                _ => return result,
            };
            // A closed window often no longer has an id to give.
            let which = if w.id == 0 {
                "a window".to_owned()
            } else {
                format!("window {}", w.id)
            };
            let end = text.find('\n').unwrap_or(text.len());
            text.insert_str(
                end,
                &format!(" Window change after the previous action: {which} {what}."),
            );
        }
        result
    }
}

impl Previous {
    fn is(&self, owner: Option<&str>, pid: u32) -> bool {
        self.pid == pid && self.owner.as_deref() == owner
    }
}

/// Post-action observation deadline, in milliseconds.
pub const WINDOW_CHANGE_TIMEOUT_ENV: &str = "CUA_DRIVER_WINDOW_CHANGE_TIMEOUT_MS";

/// Kept in the embedded environment allowlist for existing hosts. Native
/// notifications replaced timed reads, so this value has no effect.
pub const WINDOW_CHANGE_POLL_ENV: &str = "CUA_DRIVER_WINDOW_CHANGE_POLL_MS";

pub const DEFAULT_WINDOW_CHANGE_TIMEOUT: Duration =
    Duration::from_millis(if cfg!(target_os = "macos") { 1000 } else { 800 });
pub const MAX_WINDOW_CHANGE_TIMEOUT: Duration = Duration::from_secs(10);

/// Host bound for late attribution and the synchronous report. Zero
/// disables both. It does not disable ownership or input safety checks.
pub fn window_change_timeout() -> Duration {
    timeout_from(std::env::var(WINDOW_CHANGE_TIMEOUT_ENV).ok().as_deref())
}

pub fn timeout_from(raw: Option<&str>) -> Duration {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_WINDOW_CHANGE_TIMEOUT)
        .min(MAX_WINDOW_CHANGE_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_keeps_adapter_defaults() {
        assert_eq!(timeout_from(None), DEFAULT_WINDOW_CHANGE_TIMEOUT);
    }

    #[test]
    fn valid_values_are_honored() {
        assert_eq!(timeout_from(Some("200")), Duration::from_millis(200));
        assert_eq!(timeout_from(Some(" 300\t")), Duration::from_millis(300));
    }

    #[test]
    fn zero_timeout_skips_observation() {
        assert_eq!(timeout_from(Some("0")), Duration::ZERO);
    }

    #[test]
    fn invalid_values_fall_back_to_defaults() {
        for raw in [
            "",
            "  ",
            "abc",
            "-1",
            "1.5",
            "100ms",
            "18446744073709551616",
        ] {
            assert_eq!(
                timeout_from(Some(raw)),
                DEFAULT_WINDOW_CHANGE_TIMEOUT,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn too_large_values_are_clamped() {
        assert_eq!(timeout_from(Some("600000")), MAX_WINDOW_CHANGE_TIMEOUT);
        assert_eq!(
            timeout_from(Some(&u64::MAX.to_string())),
            MAX_WINDOW_CHANGE_TIMEOUT
        );
    }

    #[test]
    fn only_live_actions_with_a_detachable_report_can_skip_the_wait() {
        let mut context = Dispatch::default();
        context.observer = true;
        let expected = if cfg!(target_os = "macos") {
            PostActionWait::None
        } else {
            PostActionWait::Report
        };
        assert_eq!(
            context.wait_for("click", PostActionWait::Later, None),
            expected
        );
        assert_eq!(
            context.wait_for("click", PostActionWait::Later, Some(" FULL ")),
            PostActionWait::Report
        );
        context.observer = false;
        for (requested, env, expected) in [
            (PostActionWait::Later, None, PostActionWait::Later),
            (PostActionWait::Report, None, PostActionWait::Report),
            (PostActionWait::Later, Some("full"), PostActionWait::Report),
            (PostActionWait::None, Some("full"), PostActionWait::None),
        ] {
            let expected = if cfg!(target_os = "macos") {
                expected
            } else {
                PostActionWait::Report
            };
            assert_eq!(context.wait_for("click", requested, env), expected);
        }
        for tool in ["expect", "move_cursor"] {
            assert_eq!(
                context.wait_for(tool, PostActionWait::Later, None),
                PostActionWait::Report
            );
        }
    }

    #[test]
    fn host_bounds_apply_to_the_whole_watch_and_cap_every_report() {
        for timeout in [0, 35, 600, 800, 2000] {
            let timeout = timeout_from(Some(&timeout.to_string()));
            for direct in [timeout, Duration::from_millis(300)] {
                for step in [None, Some(StepPacing::Single), Some(StepPacing::Batched)] {
                    for observer in [false, true] {
                        let mut context = Dispatch::default();
                        context.step = step;
                        context.observer = observer;
                        let normal = direct.min(timeout);
                        let short = observer || step == Some(StepPacing::Batched);
                        let plan = context.resolve(timeout, direct, None);
                        assert_eq!(
                            plan,
                            if short {
                                normal.min(step_pacing::BATCH_REPORT_WINDOW)
                            } else {
                                normal
                            }
                        );
                        assert_eq!(context.resolve(timeout, direct, Some(" Full ")), normal);
                        for wait in [PostActionWait::Later, PostActionWait::None] {
                            let mut skipped = context.clone();
                            skipped.wait = wait;
                            assert_eq!(
                                skipped.resolve(timeout, direct, Some("full")),
                                Duration::ZERO
                            );
                        }
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn a_late_change_is_scoped_read_once_and_never_delivery_evidence() {
        use crate::protocol::{Content, ToolResult};
        let state = DesktopState::default();
        let reports = ActionCursor::default();
        let window = crate::desktop_state::Window { id: 9, pid: 7 };
        let second = Duration::from_secs(1);
        for (owner, pid, expected) in [
            ("caller", Some(7), true),
            ("other", Some(7), false),
            ("caller", Some(8), false),
            ("caller", None, false),
        ] {
            reports
                .record(&state, Some("caller"), Some(7), second, async {
                    ToolResult::text("sent")
                })
                .await;
            state.publish(Event::Paint(9));
            state.publish(Event::Open(window));
            let result = reports
                .record(&state, Some(owner), pid, second, async {
                    ToolResult::text("sent\nmore")
                        .with_structured(serde_json::json!({"effect":"unverifiable"}))
                })
                .await;
            assert_eq!(result.structured_content.unwrap()["effect"], "unverifiable");
            let Content::Text { text, .. } = &result.content[0] else {
                panic!("missing receipt")
            };
            assert_eq!(text.lines().next().unwrap().contains("window 9"), expected);
            let next = reports
                .record(&state, Some(owner), pid, second, async {
                    ToolResult::text("next")
                })
                .await;
            assert!(matches!(&next.content[0], Content::Text {text, ..} if text == "next"));
        }
        for (pid, timeout) in [(None, second), (Some(7), Duration::ZERO)] {
            reports
                .record(&state, Some("caller"), pid, timeout, async {
                    ToolResult::text("sent")
                })
                .await;
            state.publish(Event::Open(window));
            let next = reports
                .record(&state, Some("caller"), pid, second, async {
                    ToolResult::text("next")
                })
                .await;
            assert!(matches!(&next.content[0], Content::Text {text, ..} if text == "next"));
        }
    }

    /// The windows an action leaves are due on the caller's next action or
    /// read of that process, whatever other callers and processes do meanwhile.
    #[tokio::test]
    async fn seen_windows_stay_due_until_the_same_caller_is_told() {
        use crate::protocol::ToolResult;
        let state = DesktopState::default();
        let cursor = ActionCursor::default();
        let second = Duration::from_secs(1);
        let seen = |ids: &[u32]| SeenWindows {
            ids: ids.iter().copied().collect(),
            ..Default::default()
        };
        let act = |owner, pid, leaves: Option<SeenWindows>, ok: bool| {
            let (state, cursor) = (&state, &cursor);
            async move {
                let mut due = None;
                cursor
                    .record(state, Some(owner), Some(pid), second, async {
                        due = Dispatch::current().seen_windows();
                        if let Some(leaves) = leaves {
                            Dispatch::current().leave_seen_windows(leaves);
                        }
                        if ok {
                            ToolResult::text("sent")
                        } else {
                            ToolResult::error("refused")
                        }
                    })
                    .await;
                due.map(|due| (due.pid, due.ids.clone()))
            }
        };
        let read = |owner, leaves: Option<SeenWindows>| {
            let (state, cursor) = (&state, &cursor);
            async move {
                let mut due = None;
                cursor
                    .record_read(state, Some(owner), Some(7), async {
                        due = Dispatch::current().seen_windows();
                        if let Some(leaves) = leaves {
                            Dispatch::current().leave_seen_windows(leaves);
                        }
                        ToolResult::text("read")
                    })
                    .await;
                due.map(|due| due.ids.clone())
            }
        };
        let ids = |ids: &[u32]| Some(ids.iter().copied().collect::<HashSet<u32>>());

        assert_eq!(act("a", 7, Some(seen(&[1])), true).await, None);
        // Another caller and another process neither see nor drop it.
        assert_eq!(act("b", 7, Some(seen(&[1, 2])), true).await, None);
        assert_eq!(act("a", 8, Some(seen(&[3])), true).await, None);
        // A read that finds nothing new leaves it due; one that does updates it.
        assert_eq!(read("a", None).await, ids(&[1]));
        assert_eq!(read("a", Some(seen(&[1, 4]))).await, ids(&[1]));
        assert_eq!(read("a", None).await, ids(&[1, 4]));
        assert_eq!(read("b", None).await, ids(&[1, 2]));
        // An error told the caller nothing, and an action that did not look
        // at the windows has nothing newer to leave.
        let due = Some((7, HashSet::from([1, 4])));
        assert_eq!(act("a", 7, Some(seen(&[9])), false).await, due);
        assert_eq!(act("a", 7, None, true).await, due);
        assert_eq!(act("a", 7, Some(seen(&[5])), true).await, due);
        assert_eq!(read("a", None).await, ids(&[5]));
        // The adapter names windows it compared; the event does not repeat them.
        for (leaves, repeated) in [(Some(seen(&[5, 6])), false), (None, true)] {
            state.publish(Event::Open(crate::desktop_state::Window { id: 6, pid: 7 }));
            let result = cursor
                .record(&state, Some("a"), Some(7), second, async {
                    if let Some(leaves) = leaves {
                        Dispatch::current().leave_seen_windows(leaves);
                    }
                    ToolResult::text("sent")
                })
                .await;
            let crate::protocol::Content::Text { text, .. } = &result.content[0] else {
                panic!("missing receipt")
            };
            assert_eq!(text.contains("window 6 opened"), repeated);
        }
        // A read of that process, or of all of them, lets the input settle.
        let settled_at = Instant::now() + Duration::from_millis(60);
        let unsettled = SeenWindows {
            settled_at: Some(settled_at),
            ..seen(&[5])
        };
        act("a", 7, Some(unsettled.clone()), true).await;
        for (owner, pid) in [("a", Some(8)), ("b", Some(7)), ("b", None)] {
            cursor.settle_for_read(Some(owner), pid).await;
            assert!(Instant::now() < settled_at, "{owner} {pid:?}");
        }
        cursor.settle_for_read(Some("a"), None).await;
        assert!(Instant::now() >= settled_at + DRAW_TIME);
        // An action waits for the process, whoever acted on it, unless the
        // process was seen to take that input.
        for (taken, pid, waits) in [
            (false, Some(8), false),
            (true, Some(7), false),
            (false, Some(7), true),
            (false, None, true),
        ] {
            let settled_at = Instant::now() + Duration::from_millis(60);
            let left = SeenWindows {
                settled_at: Some(settled_at),
                taken,
                ..seen(&[5])
            };
            act("a", 7, Some(left), true).await;
            cursor.settle_for_action(pid).await;
            assert_eq!(Instant::now() >= settled_at, waits, "{taken} {pid:?}");
        }
        // So does one after an action that failed with its input sent.
        let settled_at = Instant::now() + Duration::from_millis(60);
        let unsettled = SeenWindows {
            settled_at: Some(settled_at),
            ..seen(&[5, 6])
        };
        act("a", 7, Some(unsettled), false).await;
        cursor.settle_for_read(Some("a"), Some(7)).await;
        assert!(Instant::now() >= settled_at);
        assert_eq!(read("a", None).await, ids(&[5]));
        // Only the most recent actions are kept.
        for pid in 100..100 + REMEMBERED_ACTIONS as u64 {
            act("c", pid, Some(seen(&[1])), true).await;
        }
        assert_eq!(cursor.entries().len(), REMEMBERED_ACTIONS);
        assert_eq!(read("a", None).await, None);
    }
}
