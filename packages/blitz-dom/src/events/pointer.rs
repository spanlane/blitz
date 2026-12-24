use blitz_traits::node_id::NodeId;
use std::collections::VecDeque;
use std::time::Duration;
use stylo_taffy::CopyStyleGetters;

use blitz_traits::{
    events::{
        BlitzInputEvent, BlitzPointerEvent, DomEventData, EventDispatchSource, MouseEventButton,
        MouseEventButtons, PointerKind, UiEventData,
    },
    navigation::{NavigationOptions, NavigationTarget},
    time::Timestamp,
};
use markup5ever::local_name;
use style::values::computed::{Overflow, TouchAction};
use style_dom::ElementState;
use taffy::AbsoluteAxis;

use crate::{
    BaseDocument, FocusSource,
    node::{ElementData, ScrollbarRef, SpecialElementData},
    scrolling::{FlingState, ScrollAnimationState, ScrollOverflow, ScrollTarget},
};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PanState {
    pub(crate) target: NodeId,
    pub(crate) last_x: f32,
    pub(crate) last_y: f32,
    /// Whether horizontal panning is permitted by the `touch-action` property.
    pub(crate) allow_x: bool,
    /// Whether vertical panning is permitted by the `touch-action` property.
    pub(crate) allow_y: bool,
    pub(crate) samples: VecDeque<PanSample>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PanSample {
    pub(crate) time: Timestamp,
    pub(crate) dx: f32,
    pub(crate) dy: f32,
}

/// Only pointer movement within this long before a touch is released contributes to the
/// velocity of the resulting fling.
const FLING_SAMPLE_WINDOW: Duration = Duration::from_millis(100);

/// Two clicks within this long of each other (and close enough together) count as a
/// double click.
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ScrollbarDragState {
    /// The thumb being dragged
    pub(crate) scrollbar: ScrollbarRef,
    /// Last pointer position along the drag axis, in page coordinates
    pub(crate) last_pos: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DragMode {
    /// We are not currently dragging
    None,
    /// Waiting for selectstart's default action.
    PendingSelection { x: f32, y: f32 },
    /// We are currently dragging a selection (probably mouse)
    Selecting,
    /// Selectstart was canceled; this drag cannot select until release.
    SelectionCancelled,
    /// We are currently panning the document with a drag (probably touch)
    Panning(PanState),
    /// We are currently dragging a scrollbar thumb
    ScrollbarDrag(ScrollbarDragState),
}

impl DragMode {
    pub(crate) fn take(&mut self) -> DragMode {
        std::mem::replace(self, DragMode::None)
    }
}

impl PanState {
    fn update(&mut self, time: Timestamp, screen_x: f32, screen_y: f32) -> (f64, f64) {
        // Constrain panning to the axes permitted by the `touch-action` property. Positions are
        // still tracked on both axes so that deltas remain correct after a disallowed movement.
        let dx = if self.allow_x {
            (screen_x - self.last_x) as f64
        } else {
            0.0
        };
        let dy = if self.allow_y {
            (screen_y - self.last_y) as f64
        } else {
            0.0
        };
        self.last_x = screen_x;
        self.last_y = screen_y;

        self.samples.push_back(PanSample {
            time,
            // TODO: account for scroll delta not applied due to clamping
            dx: dx as f32,
            dy: dy as f32,
        });

        // Remove samples older than the fling window
        let is_stale = |sample: &PanSample| (time - sample.time) > FLING_SAMPLE_WINDOW;
        if self.samples.len() > 50 && is_stale(self.samples.front().unwrap()) {
            let idx = self.samples.partition_point(is_stale);
            // FIXME: use truncate_front once stable
            for _ in 0..idx {
                self.samples.pop_front();
            }
        }

        (dx, dy)
    }

    fn generate_fling(&self, time: Timestamp) -> Option<FlingState> {
        // Generate "fling"
        if let Some(last_sample) = self.samples.back()
            && time >= last_sample.time
            && (time - last_sample.time) < FLING_SAMPLE_WINDOW
        {
            let idx = self
                .samples
                .partition_point(|sample| (time - sample.time) > FLING_SAMPLE_WINDOW);

            // Compute pan_time (in ms). Will always be <= the fling window as we ignore
            // samples older than that.
            let pan_start_time = self.samples[idx].time;
            let pan_time = (time - pan_start_time).as_secs_f64() * 1000.0;

            // Avoid division by 0
            if pan_time > 0.0 {
                let (pan_x, pan_y) = self
                    .samples
                    .iter()
                    .skip(idx)
                    .fold((0.0, 0.0), |(dx, dy), sample| {
                        (dx + sample.dx as f64, dy + sample.dy as f64)
                    });

                let x_velocity = if pan_x.abs() > pan_y.abs() {
                    pan_x / pan_time
                } else {
                    0.0
                };

                let y_velocity = if pan_y.abs() > pan_x.abs() {
                    pan_y / pan_time
                } else {
                    0.0
                };

                return Some(FlingState {
                    target: self.target,
                    last_seen_time: time,
                    x_velocity: x_velocity * 2.0,
                    y_velocity: y_velocity * 2.0,
                });
            }
        }

        None
    }
}

/// Compute which axes a touch pan gesture starting on `node_id` is allowed to scroll, according to
/// the `touch-action` property.
///
/// Per the Pointer Events spec the effective behaviour is the intersection of the `touch-action`
/// values of the target and its ancestors up to and including the nearest ancestor that implements
/// the pan (the nearest scroll container which can actually scroll on that axis), so the walk stops
/// per-axis at that scroller: `touch-action` values on elements *above* it do not restrict pans it
/// handles. `touch-action: none` blocks panning entirely, `pan-x`/`pan-y` restrict it to a single
/// axis, and `auto` / `manipulation` permit both.
fn touch_action_pan_axes(doc: &BaseDocument, node_id: NodeId) -> (bool, bool) {
    let pan_x_flags = TouchAction::AUTO | TouchAction::MANIPULATION | TouchAction::PAN_X;
    let pan_y_flags = TouchAction::AUTO | TouchAction::MANIPULATION | TouchAction::PAN_Y;

    let mut allow_x = true;
    let mut allow_y = true;
    // Whether the nearest scroller for the axis has been reached (its own `touch-action` counts,
    // but its ancestors' do not).
    let mut done_x = false;
    let mut done_y = false;
    let mut current = Some(node_id);
    while let Some(id) = current {
        let node = &doc.nodes[id];
        if let Some(style) = node.primary_styles() {
            let touch_action = style.clone_touch_action();
            if !done_x {
                allow_x &= touch_action.intersects(pan_x_flags);
            }
            if !done_y {
                allow_y &= touch_action.intersects(pan_y_flags);
            }

            let scrolls_x = matches!(style.clone_overflow_x(), Overflow::Scroll | Overflow::Auto)
                && node.scroll_width() > node.client_width();
            let scrolls_y = matches!(style.clone_overflow_y(), Overflow::Scroll | Overflow::Auto)
                && node.scroll_height() > node.client_height();
            done_x |= scrolls_x;
            done_y |= scrolls_y;

            if (done_x || !allow_x) && (done_y || !allow_y) {
                break;
            }
        }
        current = node.parent;
    }

    (allow_x, allow_y)
}

impl BaseDocument {
    /// Pre-dispatch handling for overlay scrollbar thumb drags. Runs before DOM
    /// event dispatch so content listeners calling `prevent_default()` cannot
    /// block scrollbar dragging, and scrollbar interactions never deliver
    /// `pointerdown`/`click` events to underlying content.
    pub(crate) fn handle_scrollbar_ui_event(
        &mut self,
        event: &UiEventData,
        timestamp: Timestamp,
    ) -> bool {
        match event {
            UiEventData::PointerDown(ev) => {
                if matches!(self.drag_mode, DragMode::ScrollbarDrag(_)) {
                    if ev.button != MouseEventButton::Main || !ev.is_primary {
                        return true;
                    }
                    if let DragMode::ScrollbarDrag(state) = self.drag_mode.take() {
                        self.show_scrollbars(state.scrollbar.node_id);
                        self.hovered_scrollbar = None;
                        self.shell_provider.request_redraw();
                    }
                }

                if ev.button != MouseEventButton::Main
                    || !ev.is_primary
                    || self.pointer_capture_target(ev.id).is_some()
                {
                    return false;
                }

                let (x, y) = (ev.client_x(), ev.client_y());
                let (_, Some(hit)) = self.hit_with_scrollbar(x, y) else {
                    return false;
                };
                if !hit.on_thumb || self.scrollbar_opacity(hit.scrollbar.node_id) <= 0.0 {
                    return false;
                }

                if ev.is_mouse() {
                    self.last_mouse_move = None;
                }
                self.scroll_animation = ScrollAnimationState::None;
                self.mousedown_node_id = None;
                self.last_client_pointer_position = Some(taffy::Point { x, y });
                self.hovered_scrollbar = Some(hit.scrollbar);
                self.drag_mode = DragMode::ScrollbarDrag(ScrollbarDragState {
                    scrollbar: hit.scrollbar,
                    last_pos: match hit.scrollbar.axis {
                        AbsoluteAxis::Horizontal => ev.page_x(),
                        AbsoluteAxis::Vertical => ev.page_y(),
                    },
                });
                self.show_scrollbars(hit.scrollbar.node_id);
                self.shell_provider.request_redraw();
                true
            }
            UiEventData::PointerMove(ev) => {
                let DragMode::ScrollbarDrag(state) = self.drag_mode else {
                    return false;
                };
                if !ev.is_primary {
                    return true;
                }

                let ScrollbarRef { node_id, axis } = state.scrollbar;
                let node_alive = self
                    .nodes
                    .get(node_id)
                    .is_some_and(|node| node.flags.is_in_document());
                if !node_alive {
                    self.drag_mode = DragMode::None;
                    self.hovered_scrollbar = None;
                    self.shell_provider.request_redraw();
                    return false;
                }

                if ev.is_mouse() && !ev.buttons.contains(MouseEventButtons::Primary) {
                    self.drag_mode = DragMode::None;
                    self.show_scrollbars(node_id);
                    self.hovered_scrollbar = None;
                    self.shell_provider.request_redraw();
                    return false;
                }

                let (x, y) = (ev.client_x(), ev.client_y());
                self.last_client_pointer_position = Some(taffy::Point { x, y });
                self.wheel_gesture.on_pointer_move(x, y);

                let pos = match axis {
                    AbsoluteAxis::Horizontal => ev.page_x(),
                    AbsoluteAxis::Vertical => ev.page_y(),
                };
                let delta_px = (pos - state.last_pos) as f64;
                if let DragMode::ScrollbarDrag(active) = &mut self.drag_mode {
                    active.last_pos = pos;
                }

                // Thumb px -> content px. scroll_target_by uses wheel-delta semantics
                // (positive delta decreases the offset), so negate.
                let ratio = self.nodes[node_id].scrollbar_drag_ratio(axis);
                let (dx, dy) = match axis {
                    AbsoluteAxis::Horizontal => (-delta_px * ratio, 0.0),
                    AbsoluteAxis::Vertical => (0.0, -delta_px * ratio),
                };
                if self.scroll_target_by(
                    ScrollTarget::Node(node_id),
                    dx,
                    dy,
                    ScrollOverflow::Clamp,
                    timestamp,
                ) {
                    self.shell_provider.request_redraw();
                }
                true
            }
            UiEventData::PointerUp(ev) => {
                if !matches!(self.drag_mode, DragMode::ScrollbarDrag(_)) {
                    return false;
                }
                if ev.button != MouseEventButton::Main || !ev.is_primary {
                    return true;
                }
                let DragMode::ScrollbarDrag(state) = self.drag_mode.take() else {
                    unreachable!();
                };
                if ev.is_mouse() {
                    self.last_mouse_move = None;
                }
                self.mousedown_node_id = None;
                self.show_scrollbars(state.scrollbar.node_id);
                if ev.is_finger() {
                    self.hovered_scrollbar = None;
                } else {
                    let prev_hover = self.hover_state();
                    self.set_hover_to(ev.client_x(), ev.client_y());
                    if self.hover_state() != prev_hover {
                        self.update_cursor();
                    }
                }
                self.shell_provider.request_redraw();
                true
            }
            UiEventData::PointerCancel(ev) => {
                if !matches!(self.drag_mode, DragMode::ScrollbarDrag(_)) {
                    return false;
                }
                if !ev.is_primary {
                    return true;
                }
                let DragMode::ScrollbarDrag(state) = self.drag_mode.take() else {
                    unreachable!();
                };
                if ev.is_mouse() {
                    self.last_mouse_move = None;
                }
                self.mousedown_node_id = None;
                self.hovered_scrollbar = None;
                self.show_scrollbars(state.scrollbar.node_id);
                self.shell_provider.request_redraw();
                true
            }
            UiEventData::PointerLeave(_) => matches!(self.drag_mode, DragMode::ScrollbarDrag(_)),
            _ => false,
        }
    }
}

pub(crate) fn handle_pointermove(
    doc: &mut BaseDocument,
    target: NodeId,
    event: &BlitzPointerEvent,
    timestamp: Timestamp,
) -> bool {
    let (x, y) = (event.client_x(), event.client_y());
    let buttons = event.buttons;

    doc.wheel_gesture
        .on_pointer_move(event.client_x(), event.client_y());
    let mut changed = doc.set_pointer_hover_to(event.id, x, y);

    // Check if we've moved enough to be considered a selection drag (2px threshold).
    // A captured pointer is being dragged by the application, so it doesn't select text.
    if buttons != MouseEventButtons::None
        && doc.drag_mode == DragMode::None
        && doc.pointer_capture_target(event.id).is_none()
    {
        let dx = event.page_x() - doc.mousedown_position.x;
        let dy = event.page_y() - doc.mousedown_position.y;
        if dx.abs() > 2.0 || dy.abs() > 2.0 {
            match event.id.kind() {
                PointerKind::Mouse | PointerKind::Pen => {
                    let selection_target = doc.mousedown_node_id.filter(|&id| {
                        doc.nodes.get(id).is_some_and(|node| {
                            !node.element_data().is_some_and(|el| {
                                matches!(el.special_data, SpecialElementData::TextInput(_))
                            }) && node.is_user_selectable()
                        })
                    });
                    if let Some(target) = selection_target {
                        doc.drag_mode = DragMode::PendingSelection { x, y };
                        doc.queue_ua_event_front(target, DomEventData::SelectStart, timestamp);
                    }
                }
                PointerKind::Finger => {
                    let (allow_x, allow_y) = touch_action_pan_axes(doc, target);
                    // If `touch-action` forbids panning on both axes (e.g. `touch-action: none`)
                    // there is nothing to scroll, so don't enter the panning drag mode.
                    if allow_x || allow_y {
                        doc.drag_mode = DragMode::Panning(PanState {
                            target,
                            last_x: event.screen_x(),
                            last_y: event.screen_y(),
                            allow_x,
                            allow_y,
                            samples: VecDeque::with_capacity(200),
                        });
                    }
                }
            }
        }
    }

    if let DragMode::Panning(state) = &mut doc.drag_mode {
        let target = state.target;
        let (dx, dy) = state.update(timestamp, event.screen_x(), event.screen_y());

        let has_changed = doc.scroll_chain_by(Some(target), dx, dy, timestamp);
        return has_changed;
    }

    let Some(hit) = doc.hit(x, y) else {
        return changed;
    };

    if changed {
        doc.queue_ua_event(
            hit.node_id,
            DomEventData::MouseEnter(event.clone()),
            timestamp,
        );
    }

    // `target` is the event's canonicalized target (never a layout-generated
    // node), while the hit may be an anonymous block (e.g. bare text wrapped
    // in an anonymous box). Compare against the hit's canonical DOM ancestor
    // so selection drags keep working over anonymous blocks.
    if doc.nearest_non_anonymous_ancestor(hit.node_id) != Some(target) {
        return changed;
    }

    let node = &mut doc.nodes[target];
    let Some(el) = node.data.downcast_element_mut() else {
        // Handle text selection extension for non-element nodes
        if buttons != MouseEventButtons::None
            && doc.drag_mode == DragMode::Selecting
            && doc.extend_text_selection_to_point(x, y)
        {
            changed = true;
        }
        return changed;
    };

    let disabled = el.attr(local_name!("disabled")).is_some();
    if disabled {
        return changed;
    }

    let final_layout = el.layout_data().final_layout;
    if let SpecialElementData::TextInput(ref mut text_input_data) = el.special_data {
        if buttons == MouseEventButtons::None {
            return changed;
        }

        let content_box_offset = taffy::Point {
            x: final_layout.padding.left + final_layout.border.left,
            y: final_layout.padding.top
                + final_layout.border.top
                + text_input_data.vertical_centering_offset(final_layout.content_box_height()),
        };

        let scroll_offset = text_input_data.scroll_offset;
        let (scroll_x, scroll_y) = if text_input_data.is_multiline {
            (0.0, scroll_offset)
        } else {
            (scroll_offset, 0.0)
        };

        let previous_selection = text_input_data.selection_endpoints();
        text_input_data.extend_selection_to_point(
            &mut doc.font_ctx.lock().unwrap(),
            &mut doc.layout_ctx,
            taffy::Point {
                x: hit.x - content_box_offset.x + scroll_x,
                y: hit.y - content_box_offset.y + scroll_y,
            },
        );
        let (selection_changed, selection) =
            text_input_data.selection_change_events(previous_selection, true);
        if let Some(selection) = selection {
            doc.queue_ua_event(target, DomEventData::Select(selection), timestamp);
        }
        if selection_changed {
            doc.queue_selectionchange(target, timestamp);
        }

        if doc.focus_node_id == Some(target) {
            doc.reset_caret_blink();
        }

        changed = true;
    } else if (event.is_mouse() || event.is_pen())
        && buttons != MouseEventButtons::None
        && doc.drag_mode == DragMode::Selecting
        && doc.extend_text_selection_to_point(x, y)
    {
        changed = true;
    }

    changed
}

/// Record that the pointer has pressed, for counting clicks and detecting drags, and stop
/// a scroll that is under way. Runs for every `pointerdown`, including one whose default
/// action was prevented.
pub(crate) fn record_pointerdown(
    doc: &mut BaseDocument,
    event: &BlitzPointerEvent,
    timestamp: Timestamp,
) {
    let (x, y) = (event.page_x(), event.page_y());
    // Compute click count using the previous mousedown position (before updating)
    // This handles both double-click detection and text input word/line selection
    // TODO: For text inputs, only increment click count if click maps to the same/similar caret position
    doc.click_count = if doc
        .last_mousedown_time
        .is_some_and(|last| timestamp >= last && (timestamp - last) < MULTI_CLICK_INTERVAL)
        && (doc.mousedown_position.x - x).abs() <= 2.0
        && (doc.mousedown_position.y - y).abs() <= 2.0
    {
        doc.click_count + 1
    } else {
        1
    };

    // Update mousedown tracking for next click and selection drag detection
    doc.last_mousedown_time = Some(timestamp);
    doc.mousedown_position = taffy::Point { x, y };
    doc.drag_mode = DragMode::None;
    doc.scroll_animation = ScrollAnimationState::None;
}

/// The default action of a `pointerdown`, which [`record_pointerdown`] has recorded.
pub(crate) fn handle_pointerdown(
    doc: &mut BaseDocument,
    target: NodeId,
    event: &BlitzPointerEvent,
    timestamp: Timestamp,
) {
    let (x, y) = (event.client_x(), event.client_y());
    let (button, mods) = (event.button, event.mods);

    // A finger only moves focus once it is lifted without panning (see `handle_pointerup`)
    let moves_focus = button == MouseEventButton::Main && !event.is_finger();

    let Some(hit) = doc.hit(x, y) else {
        // Clear text selection when clicking outside any element
        doc.clear_text_selection();
        if moves_focus {
            doc.clear_focus_at(timestamp);
        }
        return;
    };

    // Use hit.node_id for determining the actual clicked element.
    // This may differ from `target` for anonymous blocks (which are layout children
    // but not DOM children), so we use the hit result for text selection.
    let actual_target = hit.node_id;

    // Check what kind of element we're dealing with and extract needed info
    enum ClickTarget {
        TextInput {
            content_box_offset: taffy::Point<f32>,
            /// Scroll offset of the input along each axis, in CSS pixels.
            scroll: taffy::Point<f32>,
        },
        Disabled,
        SelectableText,
    }

    let click_target = if doc.is_form_control_disabled(actual_target) {
        ClickTarget::Disabled
    } else {
        let node = &doc.nodes[actual_target];
        match node.data.downcast_element() {
            Some(el) => {
                if let SpecialElementData::TextInput(ref text_input_data) = el.special_data {
                    let content_box_offset = taffy::Point {
                        x: node.final_layout().padding.left + node.final_layout().border.left,
                        y: node.final_layout().padding.top
                            + node.final_layout().border.top
                            + node.text_input_v_centering_offset() as f32,
                    };
                    let scroll_offset = text_input_data.scroll_offset;
                    let scroll = if text_input_data.is_multiline {
                        taffy::Point {
                            x: 0.0,
                            y: scroll_offset,
                        }
                    } else {
                        taffy::Point {
                            x: scroll_offset,
                            y: 0.0,
                        }
                    };
                    ClickTarget::TextInput {
                        content_box_offset,
                        scroll,
                    }
                } else {
                    ClickTarget::SelectableText
                }
            }
            None => ClickTarget::SelectableText,
        }
    };

    match click_target {
        ClickTarget::Disabled => (),
        ClickTarget::SelectableText => {
            // Handle text selection for non-input elements
            if let Some((inline_root_id, byte_offset)) = doc.find_text_position(x, y) {
                doc.set_text_selection(inline_root_id, byte_offset, inline_root_id, byte_offset);
                doc.shell_provider.request_redraw();
            } else {
                doc.clear_text_selection();
            }

            if moves_focus {
                update_focus_for_press(doc, target, timestamp);
            }
        }
        ClickTarget::TextInput {
            content_box_offset,
            scroll,
        } => {
            // Clear general text selection when focusing a text input
            doc.clear_text_selection();

            let point = taffy::Point {
                x: hit.x - content_box_offset.x + scroll.x,
                y: hit.y - content_box_offset.y + scroll.y,
            };

            // Now get mutable access to the text input
            let click_count = doc.click_count;
            let node = &mut doc.nodes[actual_target];
            let el = node.data.downcast_element_mut().unwrap();
            let (selection_changed, selection) =
                if let SpecialElementData::TextInput(ref mut text_input_data) = el.special_data {
                    let previous_selection = text_input_data.selection_endpoints();
                    text_input_data.click_at_point(
                        &mut doc.font_ctx.lock().unwrap(),
                        &mut doc.layout_ctx,
                        point,
                        click_count,
                        mods.shift(),
                    );
                    text_input_data.selection_change_events(previous_selection, true)
                } else {
                    (false, None)
                };

            if moves_focus {
                doc.set_focus_to_with_source_at(hit.node_id, FocusSource::Pointer, timestamp);
            }
            if doc.focus_node_id == Some(actual_target) {
                doc.reset_caret_blink();
                doc.shell_provider.request_redraw();
            }
            if let Some(selection) = selection {
                doc.queue_ua_event(actual_target, DomEventData::Select(selection), timestamp);
            }
            if selection_changed {
                doc.queue_selectionchange(actual_target, timestamp);
            }
        }
    }
}

/// Runs for every `pointerup`, including one whose default action was prevented: the drag
/// under way still ends and the click is still dispatched, as neither is `pointerup`'s
/// default action.
pub(crate) fn handle_pointerup(
    doc: &mut BaseDocument,
    target: NodeId,
    click_target: Option<NodeId>,
    event: &BlitzPointerEvent,
    default_prevented: bool,
    timestamp: Timestamp,
) {
    let down_target = doc.mousedown_node_id.take();

    if doc.devtools().highlight_hover {
        if let Some(mut node) = doc.get_node(target) {
            if event.button == MouseEventButton::Secondary {
                if let Some(parent_id) = node.layout_parent.get()
                    && let Some(parent_node) = doc.get_node(parent_id)
                {
                    node = parent_node;
                }
            }
            doc.debug_log_node(node.id);
        }
        doc.devtools_mut().highlight_hover = false;
        return;
    }

    // Reset Document's drag state to DragMode::None, storing the state
    // locally for use within this function
    let drag_mode = doc.drag_mode.take();
    if matches!(drag_mode, DragMode::Selecting) && doc.focus_node_id.is_some() {
        doc.reset_caret_blink();
    }

    // Don't dispatch click if we were doing a text selection drag or panning
    // the document with a touch. Nor for a prevented touch or pen: that may be a
    // prevented `touchend`, which does suppress the click.
    let do_click = !matches!(drag_mode, DragMode::Panning(_) | DragMode::ScrollbarDrag(_))
        && (!default_prevented || event.is_mouse());

    // Repaint so a dragged scrollbar thumb drops its active styling, and
    // restart its fade-out delay now that the drag no longer holds it shown
    if let DragMode::ScrollbarDrag(state) = &drag_mode {
        doc.show_scrollbars(state.scrollbar.node_id);
        doc.shell_provider.request_redraw();
    }

    if let DragMode::Panning(state) = &drag_mode
        && !default_prevented
        && let Some(fling) = state.generate_fling(timestamp)
    {
        doc.scroll_animation = ScrollAnimationState::Fling(fling);
        doc.shell_provider.request_redraw();
    }

    let up_target =
        click_target.filter(|&id| doc.nodes.get(id).is_some_and(|n| n.flags.is_in_document()));
    let lca_target = resolve_click_target(doc, down_target, up_target);

    if do_click {
        match event.button {
            MouseEventButton::Main => {
                if let Some(target) = lca_target {
                    if event.is_finger() {
                        update_focus_for_press(doc, target, timestamp);
                    }
                    doc.queue_ua_event(target, DomEventData::Click(event.clone()), timestamp);
                }
            }
            MouseEventButton::Secondary => {
                if let Some(target) = lca_target {
                    doc.queue_ua_event(target, DomEventData::AuxClick(event.clone()), timestamp);
                }
                if let Some(target) = up_target {
                    doc.queue_ua_event(target, DomEventData::ContextMenu(event.clone()), timestamp);
                }
            }
            MouseEventButton::Auxiliary | MouseEventButton::Fourth | MouseEventButton::Fifth => {
                if let Some(target) = lca_target {
                    doc.queue_ua_event(target, DomEventData::AuxClick(event.clone()), timestamp);
                }
            }
            MouseEventButton::None => {}
        }
    }
}

/// Resolve the W3C UI Events §5.3.2 `click` / `auxclick` target as the nearest
/// common inclusive ancestor of the `pointerdown` and `pointerup` targets.
fn resolve_click_target(
    doc: &BaseDocument,
    down_target: Option<NodeId>,
    up_target: Option<NodeId>,
) -> Option<NodeId> {
    let down_id =
        down_target.filter(|&id| doc.nodes.get(id).is_some_and(|n| n.flags.is_in_document()))?;
    let up_id =
        up_target.filter(|&id| doc.nodes.get(id).is_some_and(|n| n.flags.is_in_document()))?;
    if down_id == up_id {
        return Some(up_id);
    }

    let down_chain = doc.node_chain(down_id);
    let up_chain = doc.node_chain(up_id);
    down_chain
        .iter()
        .rev()
        .zip(up_chain.iter().rev())
        .take_while(|(a, b)| a == b)
        .map(|(&id, _)| id)
        .last()
}

/// Focus the nearest inclusive ancestor of `target` that is focusable (including
/// `tabindex="-1"` elements), or clear focus if there is none. A disabled element
/// ends the search without changing focus.
fn update_focus_for_press(doc: &mut BaseDocument, target: NodeId, timestamp: Timestamp) {
    let mut maybe_node_id = Some(target);
    while let Some(node_id) = maybe_node_id {
        if doc.is_form_control_disabled(node_id) {
            return;
        }
        let is_non_controlling_summary = doc.nodes[node_id].element_data().is_some_and(|el| {
            el.name.local == local_name!("summary")
                && el.attr_parsed::<i32>(local_name!("tabindex")).is_none()
        }) && !doc.is_controlling_summary(node_id);
        let node = &doc.nodes[node_id];
        if let Some(el) = node.element_data() {
            if !is_non_controlling_summary && el.is_click_focusable() {
                doc.set_focus_to_with_source_at(node_id, FocusSource::Pointer, timestamp);
                return;
            }
        }
        maybe_node_id = node.parent;
    }

    doc.clear_focus_at(timestamp);
}

pub(crate) fn handle_click(
    doc: &mut BaseDocument,
    target: NodeId,
    event: &BlitzPointerEvent,
    event_source: EventDispatchSource,
    timestamp: Timestamp,
) {
    let double_click_event = event.clone();
    let is_double_click = doc.click_count == 2;

    let mut maybe_node_id = Some(target);
    'matched: {
        while let Some(node_id) = maybe_node_id {
            if !doc.nodes[node_id].is_element() {
                maybe_node_id = doc.nodes[node_id].parent;
                continue;
            }

            if doc.is_form_control_disabled(node_id) {
                break 'matched;
            }

            let is_controlling_summary = doc.is_controlling_summary(node_id);

            let el = doc.nodes[node_id].data.downcast_element_mut().unwrap();

            if el.is_reset_button() {
                if let Some(form_owner) = doc.controls_to_form.get(&node_id).copied() {
                    doc.queue_reset_form(form_owner, timestamp);
                }
                break 'matched;
            }

            if let SpecialElementData::TextInput(_) = el.special_data {
                break 'matched;
            }

            match el.name.local {
                local_name!("select")
                    if matches!(el.special_data, SpecialElementData::Select(_)) =>
                {
                    if event_source == EventDispatchSource::Input {
                        if doc.open_select == Some(node_id) {
                            doc.close_select();
                        } else {
                            doc.set_focus_to_with_source_at(
                                node_id,
                                FocusSource::Pointer,
                                timestamp,
                            );
                            doc.open_select(node_id);
                        }
                    }
                    break 'matched;
                }
                local_name!("input") if el.is_checkbox_input() => {
                    let mut is_checked = false;
                    doc.snapshot_node_and(node_id, ElementState::CHECKED, |node| {
                        if let Some(el) = node.element_data_mut() {
                            is_checked = BaseDocument::toggle_checkbox(el);
                        }
                        node.mark_ancestors_dirty();
                    });
                    let value = is_checked.to_string();
                    queue_input_and_change(doc, node_id, value, timestamp);
                    if doc.focus_node_id != Some(node_id) {
                        doc.set_focus_to_with_source_at(node_id, FocusSource::Pointer, timestamp);
                    }
                    break 'matched;
                }
                local_name!("input") if el.is_radio_input() => {
                    let was_checked = el.checkbox_input_checked().unwrap_or(false);
                    if let Some(radio_set) = el.attr(local_name!("name")).map(str::to_string) {
                        BaseDocument::toggle_radio(doc, radio_set, node_id);
                    } else if el.checkbox_input_checked().is_some() {
                        doc.snapshot_node_and(node_id, ElementState::CHECKED, |node| {
                            if let Some(el) = node.element_data_mut() {
                                el.set_checkbox_input_checked(true);
                            }
                            node.mark_ancestors_dirty();
                        });
                    }

                    let is_checked = doc.nodes[node_id]
                        .element_data()
                        .and_then(|el| el.checkbox_input_checked())
                        .unwrap_or(false);
                    if !was_checked && is_checked {
                        let value = String::from("true");
                        queue_input_and_change(doc, node_id, value, timestamp);
                    }

                    if doc.focus_node_id != Some(node_id) {
                        doc.set_focus_to_with_source_at(node_id, FocusSource::Pointer, timestamp);
                    }

                    break 'matched;
                }
                // Activating the first <summary> of a <details> element toggles
                // the details' `open` attribute (expand/collapse).
                local_name!("summary") => {
                    if is_controlling_summary {
                        let parent_id = doc.nodes[node_id].parent.unwrap();
                        doc.toggle_details_open(parent_id);
                        if doc.focus_node_id != Some(node_id) {
                            doc.set_focus_to_with_source_at(
                                node_id,
                                FocusSource::Pointer,
                                timestamp,
                            );
                        }
                        break 'matched;
                    }
                }
                local_name!("label") => {
                    if let Some(target_node_id) =
                        doc.label_bound_input_element(node_id).map(|n| n.id)
                    {
                        let mut current = Some(target);
                        while let Some(id) = current
                            && id != node_id
                        {
                            if id == target_node_id
                                || doc.nodes[id]
                                    .element_data()
                                    .is_some_and(|el| el.is_interactive())
                            {
                                break 'matched;
                            }
                            current = doc.nodes[id].parent;
                        }

                        if !doc.is_form_control_disabled(target_node_id) {
                            if doc.click_count == 2 {
                                doc.click_count = 0;
                            }
                            let click = doc.nodes[target_node_id].synthetic_click_event(event.mods);
                            if doc.nodes[target_node_id]
                                .element_data()
                                .is_some_and(ElementData::is_click_focusable)
                            {
                                doc.set_focus_to_with_source_at(
                                    target_node_id,
                                    FocusSource::Pointer,
                                    timestamp,
                                );
                            }
                            doc.queue_ua_event(target_node_id, click, timestamp);
                        }
                        break 'matched;
                    }
                }
                local_name!("a") | local_name!("area") => {
                    if let Some(href) = el.attr(local_name!("href")).map(str::to_string) {
                        let target = el
                            .attr(local_name!("target"))
                            .map(NavigationTarget::from_attr)
                            .unwrap_or_default();
                        if let Some(url) = doc.url.resolve_relative(&href) {
                            // If the link only differs from the current document URL by its
                            // fragment (this includes links whose href is just `#fragment`),
                            // perform in-page fragment navigation (scrolling) instead of a
                            // full navigation.
                            if target == NavigationTarget::Self_
                                && url.fragment().is_some()
                                && doc.url.is_same_document(&url)
                            {
                                doc.scroll_to_fragment(url.fragment().unwrap_or_default());
                            } else {
                                doc.navigation_provider.navigate_to(
                                    NavigationOptions::new(url, None, doc.id()).with_target(target),
                                );
                            }
                        } else {
                            #[cfg(feature = "tracing")]
                            tracing::warn!("{href} is not parseable as a url. : {:?}", *doc.url);
                        }
                        break 'matched;
                    } else {
                        #[cfg(feature = "tracing")]
                        tracing::info!("Clicked link without href: {:?}", el.attrs());
                    }
                }
                local_name!("input") | local_name!("button") if el.is_submit_button() => {
                    if let Some(form_owner) = doc.controls_to_form.get(&node_id).copied() {
                        doc.queue_submit_form(form_owner, Some(node_id), timestamp);
                    }
                    break 'matched;
                }
                #[cfg(feature = "file-input")]
                local_name!("input") if el.is_file_input() => {
                    use crate::qual_name;
                    //TODO: Handle accept attribute https://developer.mozilla.org/en-US/docs/Web/HTML/Reference/Attributes/accept by passing an appropriate filter
                    let multiple = el.attr(local_name!("multiple")).is_some();
                    let files = doc.shell_provider.open_file_dialog(multiple, None);

                    if let Some(file) = files.first() {
                        el.attrs
                            .set(qual_name!("value", html), &file.to_string_lossy());
                    }
                    let text_content = match files.len() {
                        0 => crate::form::EMPTY_FILE_INPUT_LABEL.to_string(),
                        1 => files
                            .first()
                            .unwrap()
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string(),
                        x => format!("{x} Files Selected"),
                    };

                    if files.is_empty() {
                        el.special_data = SpecialElementData::None;
                    } else {
                        el.special_data = SpecialElementData::FileInput(files.into())
                    }
                    if let Some(&child_label_id) = doc.nodes[node_id].children.get(1)
                        && let Some(&child_text_id) = doc.nodes[child_label_id].children.first()
                        && let Some(text_data) = doc.nodes[child_text_id].text_data_mut()
                    {
                        text_data.content = text_content;
                    }
                    break 'matched;
                }
                local_name!("button") | local_name!("input") => {
                    break 'matched;
                }
                _ => {}
            }

            // No match. Recurse up to parent.
            maybe_node_id = doc.nodes[node_id].parent;
        }
    }

    // Dispatch double-click event if this is the second click in quick succession
    // (click_count was already computed in handle_mousedown)
    if is_double_click {
        doc.queue_ua_event(
            target,
            DomEventData::DoubleClick(double_click_event),
            timestamp,
        );
    }
}

/// Queue the `input` and `change` events that a checkbox or radio button generates when
/// its state is changed by a click.
fn queue_input_and_change(
    doc: &mut BaseDocument,
    node_id: NodeId,
    value: String,
    timestamp: Timestamp,
) {
    doc.queue_ua_event(
        node_id,
        DomEventData::Input(BlitzInputEvent {
            value: value.clone(),
        }),
        timestamp,
    );
    doc.queue_ua_event(
        node_id,
        DomEventData::Change(BlitzInputEvent { value }),
        timestamp,
    );
}

#[cfg(test)]
mod tests {
    use blitz_traits::{
        events::{
            BlitzPointerEvent, BlitzPointerId, MouseEventButton, MouseEventButtons, PointerCoords,
            UiEvent, UiEventData,
        },
        node_id::NodeId,
        shell::{ColorScheme, Viewport},
    };
    use keyboard_types::Modifiers;

    use crate::{
        Attribute, BaseDocument, DocumentConfig, EventDriver, NoopEventHandler, QualName, qual_name,
    };

    fn attr(name: QualName, value: &str) -> Attribute {
        Attribute {
            name,
            value: value.to_string(),
        }
    }

    fn mouse_event(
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

    fn click_node_center(doc: &mut BaseDocument, node_id: NodeId) {
        let rect = doc
            .get_client_bounding_rect(node_id)
            .expect("node must have a bounding rect");
        let x = (rect.x + rect.width / 2.0) as f32;
        let y = (rect.y + rect.height / 2.0) as f32;
        let mut driver = EventDriver::new(doc, NoopEventHandler);
        driver.handle_ui_event(UiEvent::untimed(UiEventData::PointerDown(mouse_event(
            x,
            y,
            MouseEventButton::Main,
            MouseEventButtons::Primary,
        ))));
        driver.handle_ui_event(UiEvent::untimed(UiEventData::PointerUp(mouse_event(
            x,
            y,
            MouseEventButton::Main,
            MouseEventButtons::None,
        ))));
    }

    #[test]
    fn label_click_focuses_negative_tabindex_control_but_not_disabled_control() {
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = doc.root_node().id;

        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name!("html", html), vec![]);
        let body = mutator.create_element(
            qual_name!("body", html),
            vec![attr(qual_name!("style"), "margin:0")],
        );
        let label_r2 = mutator.create_element(
            qual_name!("label", html),
            vec![
                attr(qual_name!("for"), "r2"),
                attr(qual_name!("style"), "display:block;width:100px;height:20px"),
            ],
        );
        let r2 = mutator.create_element(
            qual_name!("button", html),
            vec![
                attr(qual_name!("id"), "r2"),
                attr(qual_name!("type"), "button"),
                attr(qual_name!("role"), "radio"),
                attr(qual_name!("tabindex"), "-1"),
                attr(qual_name!("style"), "display:block;width:100px;height:20px"),
            ],
        );
        let label_r3 = mutator.create_element(
            qual_name!("label", html),
            vec![
                attr(qual_name!("for"), "r3"),
                attr(qual_name!("style"), "display:block;width:100px;height:20px"),
            ],
        );
        let r3 = mutator.create_element(
            qual_name!("button", html),
            vec![
                attr(qual_name!("id"), "r3"),
                attr(qual_name!("type"), "button"),
                attr(qual_name!("role"), "radio"),
                attr(qual_name!("tabindex"), "-1"),
                attr(qual_name!("disabled"), ""),
                attr(qual_name!("style"), "display:block;width:100px;height:20px"),
            ],
        );
        mutator.append_children(body, &[label_r2, r2, label_r3, r3]);
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        drop(mutator);

        doc.resolve_at_frame_time();

        // Clicking <label for="r2"> focuses the tabindex="-1" radio button #r2.
        click_node_center(&mut doc, label_r2);
        assert_eq!(doc.focus_node_id, Some(r2));

        // Direct click on disabled tabindex="-1" button #r3 leaves focus unchanged (does not focus #r3).
        click_node_center(&mut doc, r3);
        assert_eq!(doc.focus_node_id, Some(r2));
        assert_ne!(doc.focus_node_id, Some(r3));

        // Clicking <label for="r3"> targeting disabled #r3 does not focus #r3.
        click_node_center(&mut doc, label_r3);
        assert_ne!(doc.focus_node_id, Some(r3));

        // Direct click on enabled tabindex="-1" button #r2 focuses #r2.
        click_node_center(&mut doc, r2);
        assert_eq!(doc.focus_node_id, Some(r2));
    }

    #[test]
    fn portaled_overlay_mounted_on_pointerdown_dispatches_click_to_common_ancestor() {
        use crate::{Document, EventHandler};
        use blitz_traits::events::{DomEvent, DomEventData, EventState};

        struct Recorder {
            body_id: NodeId,
            trigger_id: NodeId,
            portal_item_id: Option<NodeId>,
            clicks: Vec<NodeId>,
            pointerups: Vec<NodeId>,
        }

        impl EventHandler for &mut Recorder {
            fn handle_event(
                &mut self,
                _chain: &[NodeId],
                event: &mut DomEvent,
                doc: &mut dyn Document,
                _event_state: &mut EventState,
            ) {
                match &event.data {
                    DomEventData::PointerDown(_) if event.target == self.trigger_id => {
                        let mut base = doc.inner_mut();
                        let mut mutator = base.mutate();
                        let portal = mutator.create_element(
                            qual_name!("div", html),
                            vec![attr(qual_name!("id"), "portal")],
                        );
                        let item = mutator.create_element(
                            qual_name!("div", html),
                            vec![
                                attr(qual_name!("id"), "select-item"),
                                attr(qual_name!("role"), "option"),
                                attr(
                                    qual_name!("style"),
                                    "position:fixed;left:0;top:0;width:120px;height:40px;z-index:50;",
                                ),
                            ],
                        );
                        mutator.append_children(portal, &[item]);
                        mutator.append_children(self.body_id, &[portal]);
                        drop(mutator);
                        base.resolve_at_frame_time();
                        self.portal_item_id = Some(item);
                    }
                    DomEventData::PointerUp(_) => self.pointerups.push(event.target),
                    DomEventData::Click(_) => self.clicks.push(event.target),
                    _ => {}
                }
            }
        }

        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name!("html", html), vec![]);
        let body = mutator.create_element(
            qual_name!("body", html),
            vec![attr(
                qual_name!("style"),
                "margin:0;width:400px;height:300px;",
            )],
        );
        let wrapper = mutator.create_element(
            qual_name!("div", html),
            vec![attr(qual_name!("id"), "trigger-wrapper")],
        );
        let trigger = mutator.create_element(
            qual_name!("button", html),
            vec![
                attr(qual_name!("id"), "select-trigger"),
                attr(
                    qual_name!("style"),
                    "display:block;width:120px;height:40px;",
                ),
            ],
        );
        mutator.append_children(wrapper, &[trigger]);
        mutator.append_children(body, &[wrapper]);
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        drop(mutator);
        doc.resolve_at_frame_time();

        let mut recorder = Recorder {
            body_id: body,
            trigger_id: trigger,
            portal_item_id: None,
            clicks: Vec::new(),
            pointerups: Vec::new(),
        };
        {
            let mut driver = EventDriver::new(&mut doc, &mut recorder);
            driver.handle_ui_event(UiEvent::untimed(UiEventData::PointerDown(mouse_event(
                20.0,
                20.0,
                MouseEventButton::Main,
                MouseEventButtons::Primary,
            ))));
            driver.handle_ui_event(UiEvent::untimed(UiEventData::PointerUp(mouse_event(
                20.0,
                20.0,
                MouseEventButton::Main,
                MouseEventButtons::None,
            ))));
        }

        let item_id = recorder
            .portal_item_id
            .expect("pointerdown on trigger must mount portaled item");
        assert_eq!(
            recorder.pointerups,
            vec![item_id],
            "pointerup must hit the portaled SelectItem covering the pointer"
        );
        assert_eq!(
            recorder.clicks,
            vec![body],
            "click must dispatch to nearest common inclusive ancestor (<body>), not portaled SelectItem"
        );
        assert_eq!(doc.get_mousedown_node_id(), None);
    }

    #[test]
    fn click_target_resolves_shared_element_ancestor_and_ignores_unpaired_pointerup() {
        use crate::{Document, EventHandler};
        use blitz_traits::events::{DomEvent, DomEventData, EventState};

        #[derive(Default)]
        struct ClickRecorder(Vec<NodeId>);
        impl EventHandler for &mut ClickRecorder {
            fn handle_event(
                &mut self,
                _chain: &[NodeId],
                event: &mut DomEvent,
                _doc: &mut dyn Document,
                _event_state: &mut EventState,
            ) {
                if matches!(event.data, DomEventData::Click(_)) {
                    self.0.push(event.target);
                }
            }
        }

        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name!("html", html), vec![]);
        let body = mutator.create_element(
            qual_name!("body", html),
            vec![attr(qual_name!("style"), "margin:0;")],
        );
        let button = mutator.create_element(
            qual_name!("button", html),
            vec![
                attr(qual_name!("id"), "btn"),
                attr(
                    qual_name!("style"),
                    "display:flex;width:120px;height:40px;padding:0;border:0;",
                ),
            ],
        );
        let left = mutator.create_element(
            qual_name!("span", html),
            vec![attr(
                qual_name!("style"),
                "display:block;width:60px;height:40px;",
            )],
        );
        let right = mutator.create_element(
            qual_name!("span", html),
            vec![attr(
                qual_name!("style"),
                "display:block;width:60px;height:40px;",
            )],
        );
        mutator.append_children(button, &[left, right]);
        mutator.append_children(body, &[button]);
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        drop(mutator);
        doc.resolve_at_frame_time();

        let mut clicks = ClickRecorder::default();
        // Unpaired pointerup without prior pointerdown must not emit click.
        {
            let mut driver = EventDriver::new(&mut doc, &mut clicks);
            driver.handle_ui_event(UiEvent::untimed(UiEventData::PointerUp(mouse_event(
                10.0,
                10.0,
                MouseEventButton::Main,
                MouseEventButtons::None,
            ))));
        }
        assert!(clicks.0.is_empty());

        // Press on left child, release on right sibling -> click dispatches to shared parent <button>.
        {
            let mut driver = EventDriver::new(&mut doc, &mut clicks);
            driver.handle_ui_event(UiEvent::untimed(UiEventData::PointerDown(mouse_event(
                15.0,
                20.0,
                MouseEventButton::Main,
                MouseEventButtons::Primary,
            ))));
            driver.handle_ui_event(UiEvent::untimed(UiEventData::PointerUp(mouse_event(
                90.0,
                20.0,
                MouseEventButton::Main,
                MouseEventButtons::None,
            ))));
        }
        assert_eq!(clicks.0, vec![button]);

        // PointerCancel clears mousedown state so a trailing PointerUp emits no click.
        clicks.0.clear();
        {
            let mut driver = EventDriver::new(&mut doc, &mut clicks);
            driver.handle_ui_event(UiEvent::untimed(UiEventData::PointerDown(mouse_event(
                15.0,
                20.0,
                MouseEventButton::Main,
                MouseEventButtons::Primary,
            ))));
            driver.handle_ui_event(UiEvent::untimed(UiEventData::PointerCancel(mouse_event(
                15.0,
                20.0,
                MouseEventButton::Main,
                MouseEventButtons::None,
            ))));
            driver.handle_ui_event(UiEvent::untimed(UiEventData::PointerUp(mouse_event(
                15.0,
                20.0,
                MouseEventButton::Main,
                MouseEventButtons::None,
            ))));
        }
        assert!(clicks.0.is_empty());
    }
}
