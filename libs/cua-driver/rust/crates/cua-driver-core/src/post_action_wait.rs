// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whether an action's result waits for its post-action window-change report.
//!
//! A macOS action returns once its input is delivered. The windows that were
//! on screen before it are kept, and the same caller's next action or
//! `get_window_state` for that process names the ones that appeared since. A
//! read, or an action on the same process, that follows the input at once
//! waits for the app to react first. The platform's suppression lease still
//! lasts up to the host deadline.
//!
//! The optional per-call [`POST_ACTION_WAIT_ARG`] changes this: `"window"`
//! awaits a window or frontmost-app change and reports it in the same result;
//! `"none"` also skips watching whether a web page or menu reacted. Every
//! result that did not wait says so.
//!
//! The dispatch boundary reads the argument and runs the tool inside [`scope`];
//! adapters read [`current`]. Only macOS implements the skip: the Linux X11
//! foreground transaction uses its window watch as delivery evidence, and the
//! Windows adapter does not watch for window changes after an action. On those
//! platforms the argument is not advertised, and the closed action schemas
//! refuse it as an unknown argument.

use crate::desktop_state::Dispatch;
use std::future::Future;

use serde_json::{json, Value};

/// The per-call argument name.
pub const POST_ACTION_WAIT_ARG: &str = "post_action_wait";

/// Tools that can wait for the post-action window-change report, and therefore
/// accept [`POST_ACTION_WAIT_ARG`].
pub const POST_ACTION_WAIT_TOOLS: &[&str] = &[
    "click",
    "double_click",
    "right_click",
    "drag",
    "scroll",
    "type_text",
    "press_key",
    "hotkey",
    "set_value",
];

/// Whether this platform's adapter can return without the report.
pub const SKIP_SUPPORTED: bool = cfg!(target_os = "macos");

/// The caller's choice for the action being dispatched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PostActionWait {
    /// Wait for the window-change report. Also what every tool and platform
    /// without the argument does.
    #[default]
    Report,
    /// Return without waiting for a window; the caller's next call reports it.
    /// The default of the tools in [`POST_ACTION_WAIT_TOOLS`].
    Later,
    /// As [`Self::Later`], and do not watch the page or menu either.
    None,
}

/// Run `future` with `wait` as the choice of every action it dispatches.
pub async fn scope<F: Future>(wait: PostActionWait, future: F) -> F::Output {
    let mut context = Dispatch::current();
    context.wait = wait;
    context.scope(future).await
}

/// The choice for the action being dispatched; [`PostActionWait::Report`]
/// outside a [`scope`].
pub fn current() -> PostActionWait {
    Dispatch::current().wait
}

/// Whether `tool` accepts [`POST_ACTION_WAIT_ARG`] on this platform. Only
/// macOS implements the skip; elsewhere the argument is not advertised, so the
/// closed action schemas refuse it as an unknown argument.
pub fn accepts(tool: &str) -> bool {
    SKIP_SUPPORTED && POST_ACTION_WAIT_TOOLS.contains(&tool)
}

/// The JSON schema of [`POST_ACTION_WAIT_ARG`].
pub fn schema() -> Value {
    json!({
        "type": "string",
        "enum": ["default", "window", "none"],
        "description": "By default the result does not wait for a window the action opens: the \
                        same caller's next action or get_window_state for that process names it. \
                        \"window\" waits up to 0.1 s and reports it in this result. \"none\" also \
                        skips watching whether a web page or menu reacts."
    })
}

/// Read the caller's choice from a `tool` call's arguments. `Err` carries the
/// message and structured content of the `invalid_arguments` refusal.
pub fn from_args(tool: &str, args: &Value) -> Result<PostActionWait, (String, Value)> {
    match args.get(POST_ACTION_WAIT_ARG) {
        None => Ok(PostActionWait::Later),
        Some(Value::String(s)) if s == "default" => Ok(PostActionWait::Later),
        Some(Value::String(s)) if s == "window" => Ok(PostActionWait::Report),
        Some(Value::String(s)) if s == "none" => Ok(PostActionWait::None),
        Some(other) => {
            let detail = format!(
                "post_action_wait must be \"default\", \"window\" or \"none\", got {other}"
            );
            Err((
                format!("{tool}: {detail}"),
                json!({ "code": "invalid_arguments", "tool": tool, "detail": detail }),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_window_waits_for_the_report() {
        for (args, expected) in [
            (json!({}), PostActionWait::Later),
            (
                json!({"post_action_wait": "default"}),
                PostActionWait::Later,
            ),
            (
                json!({"post_action_wait": "window"}),
                PostActionWait::Report,
            ),
            (json!({"post_action_wait": "none"}), PostActionWait::None),
        ] {
            assert_eq!(from_args("click", &args).unwrap(), expected, "{args}");
        }
    }

    #[test]
    fn other_values_are_invalid() {
        for value in [json!(null), json!("off"), json!(0), json!(true)] {
            let (_, structured) =
                from_args("click", &json!({"post_action_wait": value})).unwrap_err();
            assert_eq!(structured["code"], "invalid_arguments", "{value}");
        }
    }

    #[tokio::test]
    async fn the_choice_is_scoped_to_the_call() {
        assert_eq!(current(), PostActionWait::Report);
        scope(PostActionWait::None, async {
            assert_eq!(current(), PostActionWait::None);
        })
        .await;
        assert_eq!(current(), PostActionWait::Report);
    }
}
