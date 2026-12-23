// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The text field a web page has focused, asked of the page itself.
//!
//! WebKit in a background window names no `AXFocusedUIElement`, so typed text
//! could not be read back there. That matters beyond the report: WebKit queues
//! keys and clicks separately, and a click sent while keys are still queued
//! overtakes them, so the rest of the text goes to whatever that click
//! focused. The page answers a search for its text fields, each with its own
//! `AXFocused`, in one round trip.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use core_foundation::base::{CFRelease, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;

use super::bindings::{
    ax_get_window_id, copy_ax_windows, copy_bool_attr, copy_children_limited,
    copy_parameterized_elements, copy_string_attr, focused_element_of_pid,
    AXUIElementCreateApplication, AXUIElementRef, AXUIElementSetMessagingTimeout,
};
use super::snapshot::RetainedElement;

/// Most nodes read on the way from the window to its page.
const MAX_NODES: usize = 160;
const MAX_CHILDREN: usize = 40;
const READ_BUDGET: Duration = Duration::from_millis(150);
const MESSAGING_TIMEOUT_SECONDS: f32 = 0.25;
/// What to look for: text fields first, then anything that takes the focus
/// (an editable element that is not a form field).
const SEARCHES: [(&str, i32); 2] = [
    ("AXTextFieldSearchKey", 50),
    ("AXKeyboardFocusableSearchKey", 200),
];

/// The focused text field of a page.
pub(crate) struct PageField {
    element: RetainedElement,
    pub(crate) secure: bool,
}

impl PageField {
    /// The field focused in the page of `window_id`. `None` when the app does
    /// name a focused element (that one is authoritative), the window shows no
    /// web page, or the page has no field focused.
    pub(crate) fn focused(pid: i32, window_id: u32) -> Option<Self> {
        unsafe {
            if let Some(element) = focused_element_of_pid(pid) {
                CFRelease(element as CFTypeRef);
                return None;
            }
            let page = page_of_window(pid, window_id)?;
            let page = page.as_ptr() as AXUIElementRef;
            let element = SEARCHES
                .iter()
                .find_map(|(key, limit)| focused_match(page, key, *limit))?;
            let secure = copy_string_attr(element.as_ptr() as AXUIElementRef, "AXSubrole")
                .as_deref()
                == Some("AXSecureTextField");
            Some(Self { element, secure })
        }
    }

    pub(crate) fn value(&self) -> Option<String> {
        unsafe { copy_string_attr(self.element.as_ptr() as AXUIElementRef, "AXValue") }
    }
}

/// Take ownership of `element`, bounded by the messaging timeout.
unsafe fn adopt(element: AXUIElementRef) -> RetainedElement {
    let owned = RetainedElement::retain(element as usize);
    CFRelease(element as CFTypeRef);
    let _ = AXUIElementSetMessagingTimeout(element, MESSAGING_TIMEOUT_SECONDS);
    owned
}

/// The web area nearest to the root of `window_id`, breadth first.
unsafe fn page_of_window(pid: i32, window_id: u32) -> Option<RetainedElement> {
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return None;
    }
    let app = adopt(app);
    let mut queue: VecDeque<RetainedElement> = VecDeque::new();
    for window in copy_ax_windows(app.as_ptr() as AXUIElementRef) {
        let window = adopt(window);
        if queue.is_empty()
            && ax_get_window_id(window.as_ptr() as AXUIElementRef) == Some(window_id)
        {
            queue.push_back(window);
        }
    }
    let until = Instant::now() + READ_BUDGET;
    for _ in 0..MAX_NODES {
        let node = queue.pop_front()?;
        let element = node.as_ptr() as AXUIElementRef;
        if copy_string_attr(element, "AXRole").as_deref() == Some("AXWebArea") {
            return Some(node);
        }
        if Instant::now() >= until {
            return None;
        }
        for child in copy_children_limited(element, MAX_CHILDREN) {
            queue.push_back(adopt(child));
        }
    }
    None
}

/// The one element that reports the focus among the page's matches for `key`.
unsafe fn focused_match(page: AXUIElementRef, key: &str, limit: i32) -> Option<RetainedElement> {
    let text = |s: &str| CFString::new(s);
    let query: [(CFString, CFType); 4] = [
        (text("AXDirection"), text("AXDirectionNext").as_CFType()),
        (text("AXResultsLimit"), CFNumber::from(limit).as_CFType()),
        (text("AXSearchKey"), text(key).as_CFType()),
        (text("AXVisibleOnly"), CFBoolean::false_value().as_CFType()),
    ];
    let query = CFDictionary::from_CFType_pairs(&query);
    let until = Instant::now() + READ_BUDGET;
    let mut focused = None;
    for element in
        copy_parameterized_elements(page, "AXUIElementsForSearchPredicate", query.as_CFTypeRef())
    {
        let element = adopt(element);
        if focused.is_none()
            && Instant::now() < until
            && copy_bool_attr(element.as_ptr() as AXUIElementRef, "AXFocused") == Some(true)
        {
            focused = Some(element);
        }
    }
    focused
}
