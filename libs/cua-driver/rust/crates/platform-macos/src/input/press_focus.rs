// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keys that follow a click into a text field wait for that field's focus.
//!
//! A posted click returns before the app has handled it. Keys sent before the
//! click has moved the focus lose their first letters or go to the field that
//! was focused before, and how long the move takes depends on how busy the app
//! is. So the point of the last click is kept, and the keyboard tools ask the
//! field under it whether it has the focus yet.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use core_foundation::base::{CFRelease, CFTypeRef};

use crate::ax::bindings::{copy_bool_attr, copy_string_attr, element_at_screen_position};

/// A click older than this has been handled or never will be.
const RECENT: Duration = Duration::from_secs(2);
/// How long the field gets. One that never takes the focus (read-only in its
/// own way) costs this once per click.
const FOCUS_WAIT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq)]
struct Press {
    window_id: u32,
    point: (f64, f64),
    at: Instant,
}

/// The last click per process that no key has followed yet.
static PRESSES: Mutex<Option<HashMap<i32, Press>>> = Mutex::new(None);

/// Remember a click just posted to `pid`.
pub(crate) fn note(pid: i32, window_id: u32, point: (f64, f64)) {
    let at = Instant::now();
    let press = Press {
        window_id,
        point,
        at,
    };
    let mut presses = PRESSES.lock().unwrap_or_else(|e| e.into_inner());
    let presses = presses.get_or_insert_with(HashMap::new);
    presses.retain(|_, old| at.duration_since(old.at) < RECENT);
    presses.insert(pid, press);
}

/// The click that keys for `window_id` follow, once.
fn take(pid: i32, window_id: u32, now: Instant) -> Option<Press> {
    let mut presses = PRESSES.lock().unwrap_or_else(|e| e.into_inner());
    presses
        .as_mut()?
        .remove(&pid)
        .filter(|press| press.window_id == window_id && now.duration_since(press.at) < RECENT)
}

/// Wait until the text field that the last click on `window_id` hit has the
/// focus. Returns at once when there was no such click or it hit no field.
pub(crate) fn await_field(pid: i32, window_id: u32) {
    if cua_driver_core::input_pacing::fixed_waits() {
        return;
    }
    if let Some(press) = take(pid, window_id, Instant::now()) {
        cua_driver_core::input_pacing::poll_within(FOCUS_WAIT, || {
            // No field there: nothing to wait for.
            field_has_focus(pid, press).unwrap_or(true)
        });
    }
}

/// Whether the enabled text field under the click has the focus; `None` when
/// none is there. The hit-test also makes a web page bring its tree up to date.
fn field_has_focus(pid: i32, press: Press) -> Option<bool> {
    unsafe {
        let element = element_at_screen_position(pid, press.point.0, press.point.1)?;
        let is_field = copy_string_attr(element, "AXRole")
            .is_some_and(|role| crate::tools::click::is_text_entry_role(&role))
            && copy_bool_attr(element, "AXEnabled") != Some(false)
            && crate::ax::exact_target::element_window_id(element)
                .is_some_and(|window| window.is(press.window_id));
        let focused = is_field.then(|| copy_bool_attr(element, "AXFocused") == Some(true));
        CFRelease(element as CFTypeRef);
        focused
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_is_waited_for_once_and_only_in_its_own_window() {
        let now = Instant::now;
        // Pids no process has, so parallel tests cannot meet.
        note(-71, 5, (1.0, 2.0));
        assert_eq!(take(-72, 5, now()), None);
        assert_eq!(take(-71, 5, now()).map(|p| p.point), Some((1.0, 2.0)));
        assert_eq!(take(-71, 5, now()), None);
        note(-71, 5, (1.0, 2.0));
        assert_eq!(take(-71, 6, now()), None);
        note(-71, 5, (1.0, 2.0));
        assert_eq!(take(-71, 5, now() + RECENT), None);
    }
}
