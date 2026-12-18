//! Deterministic text input caret blinking state machine.
//!
//! Phase progression is driven solely by the embedder-supplied `animation_time: f64` passed to
//! [`BaseDocument::resolve`]. No wall-clock (`Instant::now`) reads occur inside `blitz-dom`, so
//! repeated resolves at the same timestamp are idempotent and snapshot / WPT runs at `t = 0.0`
//! deterministically paint a visible caret.

use std::time::Duration;

use blitz_traits::node_id::NodeId;

use crate::{BaseDocument, events::DragMode};

/// Default half-period between caret visibility toggles (530ms, matching Windows
/// `GetCaretBlinkTime` and `parley_code_editor::DEFAULT_CARET_BLINK`).
pub const DEFAULT_CARET_BLINK_INTERVAL: Duration = Duration::from_millis(530);

/// Per-document caret blinking state.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CaretBlinkState {
    /// Half-period between visibility toggles (`None` = steady visible caret).
    pub(crate) interval: Option<Duration>,
    /// Embedder `animation_time` (seconds) at which the current blink cycle began.
    /// `None` until the first [`BaseDocument::resolve`] after focus gain or reset.
    pub(crate) anchor_time: Option<f64>,
    /// Current caret visibility phase.
    pub(crate) visible: bool,
}

impl Default for CaretBlinkState {
    fn default() -> Self {
        Self {
            interval: Some(DEFAULT_CARET_BLINK_INTERVAL),
            anchor_time: None,
            visible: true,
        }
    }
}

/// Number of completed half-periods since `anchor`.
///
/// A sub-nanosecond bias absorbs IEEE 754 drift when `now = anchor + k * interval`
/// (for example `10.53 - 10.0 = 0.5299999999999994`), so a timer wakeup scheduled for
/// `next_at` advances cleanly to `step + 1` instead of landing with `remaining == 0`.
#[inline]
fn blink_step(elapsed: f64, interval: f64) -> u64 {
    let eps = (interval * 1e-9).min(1e-9);
    ((elapsed + eps) / interval).floor() as u64
}

impl BaseDocument {
    /// Configure the caret blink half-period.
    ///
    /// Passing `None` or `Some(Duration::ZERO)` disables blinking so the caret remains steadily
    /// visible whenever eligible. Propagates to embedded sub-documents.
    pub fn set_caret_blink_interval(&mut self, interval: Option<Duration>) {
        let normalized = interval.filter(|d| !d.is_zero());

        for &node_id in &self.sub_document_nodes {
            if let Some(mut sub_doc) = self
                .nodes
                .get_mut(node_id)
                .and_then(|node| node.subdoc_mut())
                .map(|doc| doc.inner_mut())
            {
                sub_doc.set_caret_blink_interval(normalized);
            }
        }

        if self.caret_blink.interval != normalized {
            self.caret_blink.interval = normalized;
            self.reset_caret_blink();
            if self.has_focused_text_input() {
                self.shell_provider.request_redraw();
            }
        }
    }

    /// Update whether the host window currently has OS focus.
    ///
    /// Losing window focus hides the text input caret and stops blink wakeups without blurring
    /// the DOM's `activeElement` (`focus_node_id` is preserved). Regaining window focus resets
    /// the blink cycle to visible. Propagates to embedded sub-documents.
    pub fn set_window_focused(&mut self, focused: bool) {
        self.set_window_focused_at(focused, self.frame_time());
    }

    /// Whether the focused text input's caret should currently be painted.
    pub fn is_caret_visible(&self) -> bool {
        self.caret_blink_target().is_some() && self.caret_blink.visible
    }

    /// Duration until the next scheduled wakeup (such as a caret blink toggle), combining this
    /// document and all embedded sub-documents via the earliest deadline.
    ///
    /// Returns `None` when no wakeup is needed (unfocused, window blurred, non-collapsed range
    /// selection, steady-hold during IME composition or drag selection, or blinking disabled).
    pub fn needs_wakeup_in(&self, animation_time: f64) -> Option<Duration> {
        let mut earliest = self.own_caret_wakeup_in(animation_time);

        for &node_id in &self.sub_document_nodes {
            if let Some(sub_doc) = self
                .nodes
                .get(node_id)
                .and_then(|node| node.subdoc())
                .map(|doc| doc.inner())
                && let Some(sub_wait) = sub_doc.needs_wakeup_in(animation_time)
            {
                earliest = Some(match earliest {
                    Some(cur) => cur.min(sub_wait),
                    None => sub_wait,
                });
            }
        }

        earliest
    }

    /// Reset the blink cycle so the caret is immediately visible and re-anchors on the next
    /// [`Self::resolve`] call.
    pub(crate) fn reset_caret_blink(&mut self) {
        self.caret_blink.anchor_time = None;
        self.caret_blink.visible = true;
    }

    /// Advance the caret blink phase for an animation-clocked resolve pass.
    pub(crate) fn resolve_caret_blink(&mut self, now: f64) {
        let Some(node_id) = self.caret_blink_target() else {
            self.caret_blink.anchor_time = None;
            self.caret_blink.visible = true;
            return;
        };

        let interval = self
            .caret_blink
            .interval
            .map(|d| d.as_secs_f64())
            .filter(|&secs| secs.is_finite() && secs > 0.0);

        if self.caret_blink_steady_hold(node_id) || interval.is_none() {
            self.caret_blink.anchor_time = now.is_finite().then_some(now);
            self.caret_blink.visible = true;
            return;
        }

        let Some(interval) = interval else {
            return;
        };
        if !now.is_finite() {
            self.caret_blink.visible = true;
            return;
        }

        let anchor = *self.caret_blink.anchor_time.get_or_insert(now);
        let elapsed = (now - anchor).max(0.0);
        let step = blink_step(elapsed, interval);
        self.caret_blink.visible = step.is_multiple_of(2);
    }

    fn caret_blink_target(&self) -> Option<NodeId> {
        if !self.window_focused {
            return None;
        }
        let node_id = self.focus_node_id?;
        if !self.is_node_displayed(node_id) || self.is_form_control_disabled(node_id) {
            return None;
        }
        let input_data = self.nodes.get(node_id)?.element_data()?.text_input_data()?;
        (input_data.editor.is_cursor_visible() && input_data.editor.selection_is_collapsed())
            .then_some(node_id)
    }

    fn caret_blink_steady_hold(&self, node_id: NodeId) -> bool {
        if matches!(self.drag_mode, DragMode::Selecting) {
            return true;
        }
        self.nodes
            .get(node_id)
            .and_then(|node| node.element_data())
            .and_then(|el| el.text_input_data())
            .is_some_and(|input_data| input_data.editor.is_composing())
    }

    pub(crate) fn has_focused_text_input(&self) -> bool {
        self.focus_node_id.is_some_and(|node_id| {
            self.nodes
                .get(node_id)
                .and_then(|node| node.element_data())
                .is_some_and(|el| el.text_input_data().is_some())
        })
    }

    fn own_caret_wakeup_in(&self, animation_time: f64) -> Option<Duration> {
        let node_id = self.caret_blink_target()?;
        if self.caret_blink_steady_hold(node_id) {
            return None;
        }

        let interval_dur = self.caret_blink.interval?;
        let interval = interval_dur.as_secs_f64();
        if !interval.is_finite() || interval <= 0.0 {
            return None;
        }

        let Some(anchor) = self.caret_blink.anchor_time else {
            return Some(interval_dur);
        };
        if !animation_time.is_finite() {
            return Some(interval_dur);
        }

        let elapsed = (animation_time - anchor).max(0.0);
        let next_step = blink_step(elapsed, interval).saturating_add(1);
        let next_at = anchor + (next_step as f64) * interval;
        let remaining = (next_at - animation_time).max(0.0);
        if remaining.is_finite() {
            Some(Duration::from_secs_f64(remaining))
        } else {
            Some(interval_dur)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use blitz_traits::events::{
        BlitzImeEvent, BlitzKeyEvent, BlitzPointerEvent, BlitzPointerId, KeyState,
        MouseEventButton, MouseEventButtons, PointerCoords, UiEvent,
    };
    use blitz_traits::node_id::NodeId;
    use blitz_traits::shell::{ColorScheme, ShellProvider, Viewport};
    use keyboard_types::{Code, Key, Location, Modifiers, NamedKey};
    use markup5ever::{LocalName, QualName, ns};

    use crate::events::DragMode;
    use crate::util::ACTION_MOD;
    use crate::{
        Attribute, BaseDocument, DEFAULT_CARET_BLINK_INTERVAL, DocumentConfig, EventDriver,
        NoopEventHandler, PlainDocument,
    };

    macro_rules! qual_name {
        ($local:literal, html) => {
            QualName::new(None, ns!(html), LocalName::from($local))
        };
        ($local:literal) => {
            QualName::new(None, ns!(), LocalName::from($local))
        };
    }

    fn attr(name: QualName, value: &str) -> Attribute {
        Attribute {
            name,
            value: value.to_string(),
        }
    }

    struct CountingShellProvider {
        redraws: Arc<AtomicUsize>,
    }

    impl ShellProvider for CountingShellProvider {
        fn request_redraw(&self) {
            self.redraws.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn make_text_control_doc(
        tag: &str,
        initial_value: &str,
    ) -> (BaseDocument, NodeId, Arc<AtomicUsize>) {
        let redraws = Arc::new(AtomicUsize::new(0));
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            shell_provider: Some(Arc::new(CountingShellProvider {
                redraws: redraws.clone(),
            })),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name!("html", html), vec![]);
        let body = mutator.create_element(qual_name!("body", html), vec![]);
        let control = match tag {
            "input" => mutator.create_element(
                qual_name!("input", html),
                vec![
                    attr(qual_name!("type"), "text"),
                    attr(qual_name!("value"), initial_value),
                    attr(qual_name!("style"), "width: 200px; height: 30px;"),
                ],
            ),
            "textarea" => mutator.create_element(
                qual_name!("textarea", html),
                vec![
                    attr(qual_name!("value"), initial_value),
                    attr(qual_name!("style"), "width: 200px; height: 80px;"),
                ],
            ),
            other => panic!("unexpected tag {other}"),
        };
        mutator.append_children(body, &[control]);
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        drop(mutator);
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(0.0),
        ));
        (doc, control, redraws)
    }

    fn keydown(key: Key, modifiers: Modifiers, text: Option<&str>) -> BlitzKeyEvent {
        BlitzKeyEvent {
            key,
            code: Code::Unidentified,
            modifiers,
            location: Location::Standard,
            is_auto_repeating: false,
            is_composing: false,
            state: KeyState::Pressed,
            text: text.map(Into::into),
        }
    }

    fn pointer_event(
        x: f32,
        y: f32,
        button: MouseEventButton,
        buttons: MouseEventButtons,
    ) -> BlitzPointerEvent {
        BlitzPointerEvent {
            id: BlitzPointerId::MOUSE,
            is_primary: true,
            coords: PointerCoords {
                page_x: x,
                page_y: y,
                screen_x: x,
                screen_y: y,
                client_x: x,
                client_y: y,
            },
            button,
            buttons,
            mods: Modifiers::empty(),
            details: Default::default(),
            element: Default::default(),
            active_pointers: Default::default(),
        }
    }

    fn move_left_event() -> UiEvent {
        #[cfg(target_os = "macos")]
        {
            UiEvent::untimed(blitz_traits::events::UiEventData::AppleStandardKeybinding(
                "moveLeft:".into(),
            ))
        }
        #[cfg(not(target_os = "macos"))]
        {
            UiEvent::untimed(blitz_traits::events::UiEventData::KeyDown(keydown(
                Key::Named(NamedKey::ArrowLeft),
                Modifiers::empty(),
                None,
            )))
        }
    }

    fn move_right_event() -> UiEvent {
        #[cfg(target_os = "macos")]
        {
            UiEvent::untimed(blitz_traits::events::UiEventData::AppleStandardKeybinding(
                "moveRight:".into(),
            ))
        }
        #[cfg(not(target_os = "macos"))]
        {
            UiEvent::untimed(blitz_traits::events::UiEventData::KeyDown(keydown(
                Key::Named(NamedKey::ArrowRight),
                Modifiers::empty(),
                None,
            )))
        }
    }

    fn select_left_event() -> UiEvent {
        #[cfg(target_os = "macos")]
        {
            UiEvent::untimed(blitz_traits::events::UiEventData::AppleStandardKeybinding(
                "moveLeftAndModifySelection:".into(),
            ))
        }
        #[cfg(not(target_os = "macos"))]
        {
            UiEvent::untimed(blitz_traits::events::UiEventData::KeyDown(keydown(
                Key::Named(NamedKey::ArrowLeft),
                Modifiers::SHIFT,
                None,
            )))
        }
    }

    fn assert_duration_near(actual: Option<Duration>, expected: Duration) {
        let actual = actual.expect("expected Some(Duration)");
        let diff = actual.abs_diff(expected);
        assert!(
            diff <= Duration::from_micros(1),
            "duration mismatch: actual={actual:?}, expected={expected:?}, diff={diff:?}"
        );
    }

    #[test]
    fn caret_blink_phase_toggle_and_wakeup_for_input_and_textarea() {
        for tag in ["input", "textarea"] {
            let (mut doc, control, _) = make_text_control_doc(tag, "hello");
            assert!(
                !doc.is_caret_visible(),
                "{tag}: unfocused should hide caret"
            );
            assert_eq!(doc.needs_wakeup_in(0.0), None);

            assert!(doc.set_focus_to(control));
            assert!(doc.is_caret_visible());
            assert_eq!(doc.needs_wakeup_in(0.0), Some(DEFAULT_CARET_BLINK_INTERVAL));

            doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
                std::time::Duration::from_secs_f64(0.0),
            ));
            assert!(doc.is_caret_visible(), "{tag}: visible at t=0.0");
            assert_duration_near(doc.needs_wakeup_in(0.0), Duration::from_millis(530));
            assert_duration_near(doc.needs_wakeup_in(0.30), Duration::from_millis(230));

            doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
                std::time::Duration::from_secs_f64(0.53),
            ));
            assert!(!doc.is_caret_visible(), "{tag}: hidden at t=0.53");
            assert_duration_near(doc.needs_wakeup_in(0.53), Duration::from_millis(530));
            assert_duration_near(doc.needs_wakeup_in(0.80), Duration::from_millis(260));

            doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
                std::time::Duration::from_secs_f64(1.06),
            ));
            assert!(doc.is_caret_visible(), "{tag}: visible again at t=1.06");
            assert_duration_near(doc.needs_wakeup_in(1.06), Duration::from_millis(530));

            // Non-zero anchor with IEEE 754 representation boundary (`10.53 - 10.0`).
            doc.reset_caret_blink();
            doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
                std::time::Duration::from_secs_f64(10.0),
            ));
            assert!(doc.is_caret_visible(), "{tag}: visible at anchor t=10.0");
            doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
                std::time::Duration::from_secs_f64(10.53),
            ));
            assert!(
                !doc.is_caret_visible(),
                "{tag}: must toggle at t=10.53 without float drift"
            );
            assert_duration_near(doc.needs_wakeup_in(10.53), Duration::from_millis(530));
        }
    }

    #[test]
    fn caret_blink_double_resolve_is_idempotent() {
        let (mut doc, input, _) = make_text_control_doc("input", "hello");
        assert!(doc.set_focus_to(input));

        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(0.0),
        ));
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(0.0),
        ));
        assert!(doc.is_caret_visible());

        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(0.53),
        ));
        assert!(!doc.is_caret_visible());
        // Simulates DioxusNativeApplication double-resolve or resolve_and_settle at same t.
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(0.53),
        ));
        assert!(
            !doc.is_caret_visible(),
            "repeated resolve(0.53) must not double-toggle caret back on"
        );
    }

    #[test]
    fn caret_blink_measurement_resolve_does_not_latch_or_advance_phase() {
        let (mut doc, input, _) = make_text_control_doc("input", "hello");
        assert!(doc.set_focus_to(input));

        // Measurement pass before any animation-clocked resolve must not latch anchor_time.
        doc.resolve_at_frame_time();
        assert_eq!(doc.caret_blink.anchor_time, None);
        assert!(doc.is_caret_visible());

        // First real resolve latches anchor at t=1.0.
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(1.0),
        ));
        assert_eq!(doc.caret_blink.anchor_time, Some(1.0));
        assert!(doc.is_caret_visible());

        // Blinks off at t=1.53.
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(1.53),
        ));
        assert!(!doc.is_caret_visible());

        // Subsequent measurement pass must not disturb phase or anchor.
        doc.resolve_at_frame_time();
        assert_eq!(doc.caret_blink.anchor_time, Some(1.0));
        assert!(!doc.is_caret_visible());
    }

    #[test]
    fn caret_blink_resets_to_visible_on_edit_move_paste_click_and_value_update() {
        let (mut doc, input, _) = make_text_control_doc("input", "hello");
        assert!(doc.set_focus_to(input));

        let blink_off = |doc: &mut BaseDocument, base: f64| {
            doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
                std::time::Duration::from_secs_f64(base),
            ));
            assert!(doc.is_caret_visible());
            doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
                std::time::Duration::from_secs_f64(base + 0.53),
            ));
            assert!(!doc.is_caret_visible());
        };

        // 1. Typing a character resets to visible and re-anchors on next resolve.
        blink_off(&mut doc, 0.0);
        {
            let mut driver = EventDriver::new(&mut doc, NoopEventHandler);
            driver.handle_ui_event(UiEvent::untimed(
                blitz_traits::events::UiEventData::KeyDown(keydown(
                    Key::Character("!".into()),
                    Modifiers::empty(),
                    Some("!"),
                )),
            ));
        }
        assert!(doc.is_caret_visible());
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(2.0),
        ));
        assert!(doc.is_caret_visible());
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(2.53),
        ));
        assert!(!doc.is_caret_visible());

        // 2. Pressing ArrowLeft (platform move-left) and Action+ArrowLeft reset to visible.
        {
            let mut driver = EventDriver::new(&mut doc, NoopEventHandler);
            driver.handle_ui_event(move_left_event());
        }
        assert!(doc.is_caret_visible());

        blink_off(&mut doc, 3.0);
        {
            let mut driver = EventDriver::new(&mut doc, NoopEventHandler);
            driver.handle_ui_event(UiEvent::untimed(
                blitz_traits::events::UiEventData::KeyDown(keydown(
                    Key::Named(NamedKey::ArrowLeft),
                    ACTION_MOD,
                    None,
                )),
            ));
        }
        assert!(doc.is_caret_visible());

        // 3. Pasting resets to visible.
        blink_off(&mut doc, 4.0);
        {
            let mut driver = EventDriver::new(&mut doc, NoopEventHandler);
            driver.handle_ui_event(UiEvent::untimed(blitz_traits::events::UiEventData::Paste(
                "xy".into(),
            )));
        }
        assert!(doc.is_caret_visible());

        // 4. Clicking inside the focused input resets to visible.
        blink_off(&mut doc, 6.0);
        let pos = doc.nodes[input].absolute_position(0.0, 0.0);
        let layout = *doc.nodes[input].final_layout();
        let click_x = pos.x + layout.size.width * 0.5;
        let click_y = pos.y + layout.size.height * 0.5;
        {
            let mut driver = EventDriver::new(&mut doc, NoopEventHandler);
            driver.handle_ui_event(UiEvent::untimed(
                blitz_traits::events::UiEventData::PointerMove(pointer_event(
                    click_x,
                    click_y,
                    MouseEventButton::Main,
                    MouseEventButtons::None,
                )),
            ));
            driver.handle_ui_event(UiEvent::untimed(
                blitz_traits::events::UiEventData::PointerDown(pointer_event(
                    click_x,
                    click_y,
                    MouseEventButton::Main,
                    MouseEventButtons::Primary,
                )),
            ));
        }
        assert!(doc.is_caret_visible());

        // 5. Programmatic `set_text_input_value` resets to visible.
        blink_off(&mut doc, 8.0);
        assert!(doc.set_text_input_value(input, "updated"));
        assert!(doc.is_caret_visible());

        // 6. Programmatic `with_text_input` resets to visible.
        blink_off(&mut doc, 10.0);
        doc.with_text_input(input, |mut driver| {
            driver.move_to_text_start();
        });
        assert!(doc.is_caret_visible());

        // 7. `DocumentMutator::set_attribute("value", ...)` and `clear_attribute("value")` reset.
        blink_off(&mut doc, 12.0);
        {
            let mut mutator = doc.mutate();
            mutator.set_attribute(input, qual_name!("value"), "mutated");
        }
        assert!(doc.is_caret_visible());

        blink_off(&mut doc, 14.0);
        {
            let mut mutator = doc.mutate();
            mutator.clear_attribute(input, qual_name!("value"));
        }
        assert!(doc.is_caret_visible());
    }

    #[test]
    fn caret_blink_hidden_during_non_collapsed_selection_and_restored_on_collapse() {
        let (mut doc, input, _) = make_text_control_doc("input", "hello world");
        assert!(doc.set_focus_to(input));
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(0.0),
        ));
        assert!(doc.is_caret_visible());
        assert!(doc.needs_wakeup_in(0.0).is_some());

        // SelectAll hides caret and stops blink wakeup.
        {
            let mut driver = EventDriver::new(&mut doc, NoopEventHandler);
            driver.handle_ui_event(UiEvent::untimed(
                blitz_traits::events::UiEventData::KeyDown(keydown(
                    Key::Character("a".into()),
                    ACTION_MOD,
                    None,
                )),
            ));
        }
        assert!(!doc.is_caret_visible());
        assert_eq!(doc.needs_wakeup_in(0.0), None);
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(0.53),
        ));
        assert!(!doc.is_caret_visible());
        assert_eq!(doc.needs_wakeup_in(0.53), None);

        // Collapsing selection via ArrowRight immediately restores visible caret & timer.
        {
            let mut driver = EventDriver::new(&mut doc, NoopEventHandler);
            driver.handle_ui_event(move_right_event());
        }
        assert!(doc.is_caret_visible());
        assert_eq!(
            doc.needs_wakeup_in(0.53),
            Some(DEFAULT_CARET_BLINK_INTERVAL)
        );

        // Shift+ArrowLeft creates a non-collapsed selection -> hides caret again.
        {
            let mut driver = EventDriver::new(&mut doc, NoopEventHandler);
            driver.handle_ui_event(select_left_event());
        }
        assert!(!doc.is_caret_visible());
        assert_eq!(doc.needs_wakeup_in(0.53), None);
    }

    #[test]
    fn caret_blink_window_focus_gating_preserves_active_element() {
        let (mut doc, input, redraws) = make_text_control_doc("input", "hello");
        assert!(doc.set_focus_to(input));
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(0.0),
        ));
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(0.53),
        ));
        assert!(!doc.is_caret_visible());

        let redraws_before = redraws.load(Ordering::SeqCst);
        doc.set_window_focused(false);
        assert_eq!(
            doc.get_focussed_node_id(),
            Some(input),
            "window blur must preserve DOM activeElement"
        );
        assert!(!doc.is_caret_visible());
        assert_eq!(doc.needs_wakeup_in(0.53), None);
        assert!(redraws.load(Ordering::SeqCst) > redraws_before);

        // Resolving while blurred keeps caret hidden and wakeup cleared.
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(1.06),
        ));
        assert!(!doc.is_caret_visible());
        assert_eq!(doc.needs_wakeup_in(1.06), None);

        // Regaining window focus immediately restores visible caret and resets phase.
        let redraws_before = redraws.load(Ordering::SeqCst);
        doc.set_window_focused(true);
        assert_eq!(doc.get_focussed_node_id(), Some(input));
        assert!(doc.is_caret_visible());
        assert_eq!(
            doc.needs_wakeup_in(1.06),
            Some(DEFAULT_CARET_BLINK_INTERVAL)
        );
        assert!(redraws.load(Ordering::SeqCst) > redraws_before);

        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(2.0),
        ));
        assert!(doc.is_caret_visible());
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(2.53),
        ));
        assert!(!doc.is_caret_visible());
    }

    #[test]
    fn caret_blink_ime_preedit_and_drag_selecting_steady_hold() {
        let (mut doc, input, _) = make_text_control_doc("input", "hello");
        assert!(doc.set_focus_to(input));
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(0.0),
        ));
        assert!(doc.is_caret_visible());

        // IME preedit with collapsed caret holds caret steadily visible without wakeups.
        {
            let mut driver = EventDriver::new(&mut doc, NoopEventHandler);
            driver.handle_ui_event(UiEvent::untimed(blitz_traits::events::UiEventData::Ime(
                BlitzImeEvent::Preedit("ab".into(), Some((2, 2))),
            )));
        }
        assert!(doc.is_caret_visible());
        assert_eq!(doc.needs_wakeup_in(0.0), None);
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(0.53),
        ));
        assert!(doc.is_caret_visible());
        assert_eq!(doc.needs_wakeup_in(0.53), None);
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(1.06),
        ));
        assert!(doc.is_caret_visible());
        assert_eq!(doc.needs_wakeup_in(1.06), None);

        // Committing IME composition resumes normal blinking from a fresh visible phase.
        {
            let mut driver = EventDriver::new(&mut doc, NoopEventHandler);
            driver.handle_ui_event(UiEvent::untimed(blitz_traits::events::UiEventData::Ime(
                BlitzImeEvent::Commit("ab".into()),
            )));
        }
        assert!(doc.is_caret_visible());
        assert_eq!(
            doc.needs_wakeup_in(1.06),
            Some(DEFAULT_CARET_BLINK_INTERVAL)
        );
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(2.0),
        ));
        assert!(doc.is_caret_visible());
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(2.53),
        ));
        assert!(!doc.is_caret_visible());

        // Active pointer selection drag with collapsed caret holds steady.
        doc.drag_mode = DragMode::Selecting;
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(3.0),
        ));
        assert!(doc.is_caret_visible());
        assert_eq!(doc.needs_wakeup_in(3.0), None);
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(3.53),
        ));
        assert!(doc.is_caret_visible());
        assert_eq!(doc.needs_wakeup_in(3.53), None);
    }

    #[test]
    fn caret_blink_snapshot_determinism_steady_mode_and_is_animating_false() {
        let (mut doc, input, _) = make_text_control_doc("input", "hello");
        assert!(doc.set_focus_to(input));

        // Deterministic visible caret at t=0.0, and `is_animating()` stays false across states.
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(0.0),
        ));
        assert!(doc.is_caret_visible());
        assert!(!doc.is_animating());

        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(0.53),
        ));
        assert!(!doc.is_caret_visible());
        assert!(!doc.is_animating());

        // `None` disables blinking -> steady visible caret, no wakeup, `is_animating() == false`.
        doc.set_caret_blink_interval(None);
        assert!(doc.is_caret_visible());
        assert_eq!(doc.needs_wakeup_in(0.53), None);
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(1.06),
        ));
        assert!(doc.is_caret_visible());
        assert_eq!(doc.needs_wakeup_in(1.06), None);
        assert!(!doc.is_animating());

        // `Some(Duration::ZERO)` also disables blinking.
        doc.set_caret_blink_interval(Some(DEFAULT_CARET_BLINK_INTERVAL));
        doc.set_caret_blink_interval(Some(Duration::ZERO));
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(2.0),
        ));
        doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
            std::time::Duration::from_secs_f64(2.53),
        ));
        assert!(doc.is_caret_visible());
        assert_eq!(doc.needs_wakeup_in(2.53), None);
        assert!(!doc.is_animating());
    }

    #[test]
    fn caret_blink_subdocument_wakeup_and_setting_propagation() {
        let (mut parent, _, _) = make_text_control_doc("input", "outer");
        let (mut child, child_input, _) = make_text_control_doc("input", "inner");

        // Attach child as a sub-document of an <iframe> element in parent.
        let body_id = parent
            .find_element_by_tag_name(&LocalName::from("body"))
            .unwrap()
            .id;
        let iframe_id = {
            let mut mutator = parent.mutate();
            let iframe = mutator.create_element(
                qual_name!("iframe", html),
                vec![attr(qual_name!("style"), "width: 300px; height: 200px;")],
            );
            mutator.append_children(body_id, &[iframe]);
            iframe
        };

        assert!(child.set_focus_to(child_input));
        child.resolve_at_time_origin();
        parent.set_sub_document(iframe_id, Box::new(PlainDocument(child)));

        // Parent has no focused input, but its sub-document needs a wakeup in 230ms at t=0.30.
        assert_duration_near(parent.needs_wakeup_in(0.30), Duration::from_millis(230));

        // Window blur propagates into the sub-document.
        parent.set_window_focused(false);
        assert_eq!(parent.needs_wakeup_in(0.30), None);
        assert!(
            !parent.nodes[iframe_id]
                .subdoc()
                .unwrap()
                .inner()
                .is_caret_visible()
        );

        // Window focus regain propagates back into the sub-document.
        parent.set_window_focused(true);
        assert!(
            parent.nodes[iframe_id]
                .subdoc()
                .unwrap()
                .inner()
                .is_caret_visible()
        );
        assert_eq!(
            parent.needs_wakeup_in(0.30),
            Some(DEFAULT_CARET_BLINK_INTERVAL)
        );

        // Disabling blink interval propagates into the sub-document.
        parent.set_caret_blink_interval(None);
        assert_eq!(parent.needs_wakeup_in(0.30), None);
        assert!(
            parent.nodes[iframe_id]
                .subdoc()
                .unwrap()
                .inner()
                .is_caret_visible()
        );
    }
}
